//! Attempt-bound writer for synthetic turns only. No config, descriptor,
//! reopened database or retry command can grant admission.
use super::*;
mod compaction;
#[cfg(any(test, feature = "tui-path-fixture"))]
pub(in crate::session) mod paths;
#[cfg(feature = "tui-path-fixture")]
pub use paths::PathFixture;
mod pinned;
#[cfg(test)]
use crate::session::{
    TurnRequestId,
    conversation::staging::{AcceptedInput, stage_descriptor},
};
use crate::{
    extension::projection::ContextSource,
    runtime::{CallPreparation, RuntimeMessage, RuntimeRecord, TurnCancel},
    session::{
        TURN_ATTEMPTS_STORE, TurnAttemptStatus,
        conversation::{
            CallId, CallInput, CallMessageBinding, FactId, Fidelity, RepresentationId, staging::*,
        },
        history::HistoryBody,
    },
};
use anyhow::{Context, ensure};
use eidetica::{Transaction, store::Table};
use futures::{TryFutureExt, future::BoxFuture};
#[cfg(all(feature = "tui-inference-fixture", unix))]
pub use pinned::InferenceFixture;
use std::collections::{BTreeMap, HashMap};

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg(test)]
pub(in crate::session) enum FailCommit {
    Response,
    Completion,
}

struct FixedLineage {
    frontier: Snapshot,
    source: Snapshot,
    require_current: bool,
}

pub(in crate::session) struct FixtureRecorder {
    pub(super) session: Arc<Mutex<Session>>,
    pub(super) attempt: TurnAttempt,
    pub(super) identity: TurnCallIdentity,
    state: Mutex<FencedTurn>,
    admitted: AtomicBool,
    compaction: bool,
    pub(super) path: Option<PathExecution>,
}

impl FixtureRecorder {
    fn new(
        session: Arc<Mutex<Session>>,
        attempt: TurnAttempt,
        identity: TurnCallIdentity,
        state: FencedTurn,
    ) -> Self {
        Self {
            session,
            attempt,
            identity,
            admitted: AtomicBool::new(false),
            compaction: state.compaction.is_some(),
            state: Mutex::new(state),
            path: None,
        }
    }
}

struct FencedTurn {
    legacy: Option<FixedLineage>,
    pinned: Option<pinned::PinnedTurn>,
    compaction: Option<Box<compaction::State>>,
    cancel: Option<TurnCancel>,
    input: RepresentationId,
    next_model: u64,
    pending: Option<usage::CallObservation>,
    responses: HashMap<u64, FactId>,
    // Slot ownership comes from the host's baseline indices and the recorder's
    // own native exchange IDs. Comparing values below only checks the binding.
    additions: BTreeMap<usize, FactId>,
    tools: Vec<FactId>,
    exchanges: HashMap<u64, Vec<RepresentationId>>,
    terminal: Option<FactId>,
    #[cfg(test)]
    fail: Option<FailCommit>,
    #[cfg(any(test, feature = "tui-path-fixture"))]
    path_permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

#[cfg(test)]
impl Session {
    pub(in crate::session) async fn start_fenced_turn(
        session: Arc<Mutex<Self>>,
        branch: String,
        agent: String,
        entry: SessionEntry,
        cancel: TurnCancel,
        fail: Option<FailCommit>,
    ) -> anyhow::Result<FixtureRecorder> {
        Self::fenced_fixture(session, branch, agent, entry, Some(cancel), fail, false).await
    }

    pub(in crate::session) async fn start_compacting_fixture(
        session: Arc<Mutex<Self>>,
        branch: String,
        agent: String,
        entry: SessionEntry,
    ) -> anyhow::Result<FixtureRecorder> {
        Self::fenced_fixture(session, branch, agent, entry, None, None, true).await
    }

    async fn fenced_fixture(
        session: Arc<Mutex<Self>>,
        branch: String,
        agent: String,
        entry: SessionEntry,
        cancel: Option<TurnCancel>,
        fail: Option<FailCommit>,
        compaction: bool,
    ) -> anyhow::Result<FixtureRecorder> {
        let mut session_guard = session.lock().await;
        session_guard.refresh_writer().await?;
        let db = session_guard.database();
        let boundary = Snapshot::from([db.root_id().clone()]);
        let read = Session::history(db).await?;
        ensure_fixture_message(&branch, &agent, &entry)?;
        let active = if read.snapshot() == &boundary && read.entries().await?.is_empty() {
            let txn = db.new_transaction_at(&boundary).await?;
            stage_descriptor(&txn, db, &boundary, compaction).await?;
            Snapshot::from([txn.commit().await?])
        } else if compaction {
            let at = read.snapshot().clone();
            let txn = db.new_transaction_at(&at).await?;
            let staged = Staging::at(db, &at, &txn, &branch).await?;
            ensure!(staged.supports_compaction(), "not a compaction fixture");
            let attempts = txn
                .get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
                .await?;
            ensure!(
                attempts
                    .search(|attempt| attempt.status != TurnAttemptStatus::Completed)
                    .await?
                    .is_empty(),
                "fixture cannot replay an interrupted attempt"
            );
            ensure!(
                !staged.has_branch(&branch),
                "fixture branch already accepted"
            );
            at
        } else {
            anyhow::bail!("fixture requires a fresh session");
        };
        let (frontier, input, attempt) = accept_fixture_input(db, &active, &branch, entry).await?;
        drop(session_guard);
        let mut recorder = Self::fenced_recorder(
            session,
            (frontier, input, attempt),
            branch,
            agent,
            compaction,
            cancel,
        );
        recorder.state.get_mut().fail = fail;
        Ok(recorder)
    }

    /// Start a fenced turn at an explicit accepted frontier of a compaction-
    /// capable fixture session, so a second lineage can diverge from the first
    /// and produce independent replies on one reopened store.
    pub(in crate::session) async fn start_fenced_turn_at(
        session: Arc<Mutex<Self>>,
        branch: String,
        agent: String,
        entry: SessionEntry,
        at: Snapshot,
    ) -> anyhow::Result<(FixtureRecorder, Snapshot)> {
        let mut session_guard = session.lock().await;
        session_guard.refresh_writer().await?;
        let db = session_guard.database();
        ensure_fixture_message(&branch, &agent, &entry)?;
        let txn = db.new_transaction_at(&at).await?;
        let staged = Staging::at(db, &at, &txn, &branch).await?;
        ensure!(
            staged.supports_compaction(),
            "another accepted attempt requires the compaction descriptor"
        );
        let attempts = txn
            .get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
            .await?;
        ensure!(
            attempts
                .search(|attempt| attempt.status != TurnAttemptStatus::Completed)
                .await?
                .is_empty(),
            "fixture cannot replay an interrupted attempt"
        );
        ensure!(
            !staged.has_branch(&branch),
            "fixture branch already accepted"
        );
        drop(txn);
        let (frontier, input, attempt) = accept_fixture_input(db, &at, &branch, entry).await?;
        drop(session_guard);
        Ok((
            Self::fenced_recorder(
                session,
                (frontier.clone(), input, attempt),
                branch,
                agent,
                true,
                None,
            ),
            frontier,
        ))
    }
}

#[cfg(any(test, feature = "tui-path-fixture"))]
impl Session {
    fn fenced_recorder(
        session: Arc<Mutex<Self>>,
        accepted: (Snapshot, RepresentationId, TurnAttempt),
        branch: String,
        agent: String,
        compaction: bool,
        cancel: Option<TurnCancel>,
    ) -> FixtureRecorder {
        let (frontier, input, attempt) = accepted;
        let identity = TurnCallIdentity {
            agent,
            requested_model: String::new(),
            execution_id: Some(branch),
        };
        let state = FencedTurn {
            legacy: Some(FixedLineage {
                source: frontier.clone(),
                frontier,
                require_current: false,
            }),
            pinned: None,
            compaction: compaction.then(Box::default),
            cancel,
            input,
            next_model: 0,
            pending: None,
            responses: Default::default(),
            additions: Default::default(),
            tools: Vec::new(),
            exchanges: Default::default(),
            terminal: None,
            #[cfg(test)]
            fail: None,
            path_permit: None,
        };
        FixtureRecorder::new(session, attempt, identity, state)
    }
}

#[cfg(any(test, feature = "tui-path-fixture"))]
fn ensure_fixture_message(branch: &str, agent: &str, entry: &SessionEntry) -> anyhow::Result<()> {
    ensure!(
        !branch.is_empty()
            && !agent.is_empty()
            && entry.entry_type == EntryType::Message
            && !entry.sender.is_empty()
            && !entry.content.is_empty()
            && entry.metadata.is_none()
            && entry.routing.is_none(),
        "fixture requires an unaddressed local message"
    );
    Ok(())
}

#[cfg(test)]
pub(super) async fn accept_fixture_input(
    db: &Database,
    active: &Snapshot,
    branch: &str,
    entry: SessionEntry,
) -> anyhow::Result<(Snapshot, RepresentationId, TurnAttempt)> {
    let txn = db.new_transaction_at(active).await?;
    let staged = Staging::at(db, active, &txn, branch).await?;
    let input = staged
        .append(vec![(
            Payload::Input {
                sender: entry.sender,
                text: entry.content,
            },
            View::Message(MessageRole::User),
        )])
        .await?;
    let accepted = AcceptedInput {
        fact: input.fact_id(0),
        branch: branch.into(),
        attempt: uuid::Uuid::new_v4().to_string(),
        pin: None,
        one_call: None,
    };
    let attempt = TurnAttempt {
        attempt_id: accepted.attempt.clone(),
        request_id: TurnRequestId::parse(accepted.request()),
        started_at: entry.timestamp,
        generation: 1,
        status: TurnAttemptStatus::Started,
        completed_at: None,
    };
    let input = accepted.representation();
    stage_observation(&txn, Observation::InputAccepted { input: accepted }).await?;
    stage_attempt(&txn, &attempt).await?;
    let frontier = Snapshot::from([txn.commit().await?]);
    Ok((frontier, input, attempt))
}

async fn stage_attempt(txn: &Transaction, attempt: &TurnAttempt) -> anyhow::Result<()> {
    txn.get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
        .await?
        .set(&attempt.attempt_id, attempt.clone())
        .await?;
    Ok(())
}

impl FixtureRecorder {
    #[cfg(all(test, unix))]
    pub(in crate::session::turn_recorder) async fn refuse_fixture_response(&self) {
        self.state.lock().await.fail = Some(FailCommit::Response);
    }

    async fn staging<'a>(
        &'a self,
        db: &Database,
        at: &Snapshot,
        txn: &'a Transaction,
        branch: &'a str,
        _pinned: bool,
    ) -> anyhow::Result<Staging<'a>> {
        match &self.path {
            Some(path) => Box::pin(Staging::on_path(db, at, txn, branch, &path.id)).await,
            #[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
            None if _pinned => Box::pin(Staging::at_pinned(db, at, txn, branch)).await,
            None => Ok(Box::pin(Staging::at(db, at, txn, branch)).await?),
        }
    }

    async fn write_session(&self) -> anyhow::Result<tokio::sync::MutexGuard<'_, Session>> {
        write_session(&self.session)
            .await
            .map_err(anyhow::Error::msg)
    }

    pub(super) async fn require_fenced_active(&self) -> anyhow::Result<()> {
        let session = self.write_session().await?;
        self.state
            .lock()
            .await
            .require_active(&session, &self.attempt)
            .await
    }

    pub(super) fn call_id(&self, model_sequence: u64) -> CallId {
        CallId {
            request: self.attempt.request_id.as_str().into(),
            branch: self
                .identity
                .execution_id
                .clone()
                .expect("fenced recorder has a branch"),
            model_sequence,
        }
    }

    async fn fenced_prepare(&self, call: CallPreparation<'_>) -> anyhow::Result<()> {
        let session = self.write_session().await?;
        let db = session.database();
        let mut state = self.state.lock().await;
        let sequence = call.observation.model_sequence;
        use crate::config::ModelApi;

        #[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
        let fixture_api = state
            .pinned
            .as_ref()
            .and_then(|pin| pin.applied.as_ref())
            .map(|(used, _)| used.api())
            .transpose()?;
        let api = call
            .api
            .filter(|api| {
                #[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
                if *api == ModelApi::Responses && fixture_api == Some(*api) {
                    return true;
                }
                *api == ModelApi::ChatCompletions
            })
            .context("fenced turn only accepts the Chat Completions serializer")?;
        let expected = state.next_model;
        #[cfg(all(test, unix))]
        let retry = state.pinned.as_mut().and_then(|pin| pin.retry.take());
        #[cfg(all(test, unix))]
        let expected = if retry.is_some() {
            ensure!(
                expected == 1 && fixture_api == Some(ModelApi::ChatCompletions),
                "invalid retry preparation"
            );
            0
        } else {
            expected
        };
        ensure!(
            call.max_retries == 0
                && sequence == expected
                && state.pending.is_none()
                && state.terminal.is_none(),
            "fenced call cannot retry, overtake or extend a terminal response"
        );
        let sources = call
            .sources
            .context("fenced turn requires signed sources after context selection")?;
        ensure!(
            sources.len() == call.messages.len(),
            "missing model input sources"
        );
        let id = self.call_id(sequence);
        let exec = if let Some(pinned) = &mut state.pinned {
            pinned
                .model
                .take()
                .context("model request has no fresh accepted context")?
        } else {
            pinned::Execution {
                at: state.frontier().clone(),
                txn: state.transaction(db).await?,
            }
        };
        let txn = &exec.txn;
        let staged = self
            .staging(db, &exec.at, txn, &id.branch, state.pinned.is_some())
            .await?;
        #[cfg(all(test, unix))]
        if let Some(receipt) = retry {
            staged.check_retry(db, &id, &self.attempt.attempt_id, &receipt)?;
        }
        #[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
        {
            let applied = state.pinned.as_ref().and_then(|p| p.applied.as_ref());
            ensure!(
                staged.requires_call_settings() == applied.is_some(),
                "wrong fixture settings descriptor"
            );
            if let Some((used, serialized_tools)) = applied {
                ensure!(
                    fixture_api == Some(api)
                        && call.tools == serialized_tools.as_slice()
                        && call.cache == &used.cache
                        && call.observation.requested_model == used.requested_model
                        && call.observation.request_budget_tokens
                            == Some(used.context_ceiling - used.output_reserve),
                    "fixture preparation differs from serialized request"
                );
            }
        }
        // Check each slot against the rendering this Agent actually received.
        let groups = match &state.pinned {
            Some(pin) => staged.context_for(&pin.agent.id().to_string())?,
            None => staged.context()?,
        }
        .groups;
        let rendered: BTreeMap<_, _> = groups
            .into_iter()
            .filter_map(|group| match group.body {
                HistoryBody::Recorded { messages, .. } => Some(messages),
                HistoryBody::Entry(_) => None,
            })
            .flatten()
            .map(|(msg, id)| (id, msg))
            .collect();
        let mut representations = Vec::new();
        let mut offsets = HashMap::new();
        let mut messages = Vec::new();
        let mut additions = Vec::new();
        let mut new_slots = Vec::new();
        let mut new_values = Vec::new();
        let mut addition_slot = 0;
        for (index, (source, message)) in sources.iter().zip(call.messages).enumerate() {
            let representation = match source {
                ContextSource::ConversationRepresentation { id } => id,
                ContextSource::CurrentAttempt { model_sequence } => {
                    let offset = offsets.entry(*model_sequence).or_insert(0usize);
                    let id = state
                        .exchanges
                        .get(model_sequence)
                        .and_then(|ids| ids.get(*offset))
                        .context("model slot has no native exchange member")?;
                    *offset += 1;
                    id
                }
                ContextSource::Instructions | ContextSource::TurnInjection => {
                    if state.pinned.is_some() && *source == ContextSource::Instructions {
                        ensure!(
                            index == 0 && matches!(message, RuntimeMessage::System(_)),
                            "invalid pinned instruction slot"
                        );
                        messages.push(Some(CallMessageBinding::PinnedInstructions));
                        continue;
                    }
                    let value = serde_json::to_value(match (source, message) {
                        (ContextSource::Instructions, RuntimeMessage::System(text)) => {
                            AcceptedValue::Instruction(text.clone())
                        }
                        (ContextSource::TurnInjection, RuntimeMessage::System(text)) => {
                            AcceptedValue::BeforeAgent(text.clone())
                        }
                        _ => anyhow::bail!("unsupported synthetic hook or instruction value"),
                    })?;
                    let slot = addition_slot;
                    addition_slot += 1;
                    if let Some(id) = state.additions.get(&slot) {
                        ensure!(
                            staged.payload(id)? == &(Payload::ControlObservation { value }),
                            "accepted addition changed between calls"
                        );
                        additions.push(id.clone());
                        messages.push(Some(CallMessageBinding::AcceptedAddition(id.clone())));
                    } else {
                        ensure!(sequence == 0, "new addition after first call");
                        new_slots.push((slot, index));
                        new_values.push((Payload::ControlObservation { value }, View::AuditOnly));
                        messages.push(None);
                    }
                    continue;
                }
                _ => anyhow::bail!("unsupported model-facing source on fenced turn"),
            };
            ensure!(
                rendered.get(representation) == Some(message),
                "model slot differs from its signed representation"
            );
            representations.push(representation.clone());
            messages.push(Some(CallMessageBinding::Representation(
                representation.clone(),
            )));
        }
        ensure!(
            representations.contains(&state.input),
            "model request omits its accepted input"
        );
        let original_tools = call.tools.iter().map(|tool| Payload::ControlObservation {
            value: serde_json::json!(AcceptedValue::Tool(tool.clone())),
        });
        if sequence == 0 {
            new_values.extend(original_tools.map(|payload| (payload, View::AuditOnly)));
        } else {
            ensure!(
                state.tools.len() == call.tools.len(),
                "tool declarations changed between calls"
            );
            for (id, payload) in state.tools.iter().zip(original_tools) {
                ensure!(
                    staged.payload(id)? == &payload,
                    "accepted tool declaration changed"
                );
            }
        }
        if !new_values.is_empty() {
            let op = staged.append(new_values).await?;
            for (i, (slot, index)) in new_slots.into_iter().enumerate() {
                let id = op.fact_id(i.try_into()?);
                state.additions.insert(slot, id.clone());
                additions.push(id.clone());
                messages[index] = Some(CallMessageBinding::AcceptedAddition(id));
            }
            state.tools = (0..call.tools.len())
                .map(|i| {
                    op.outputs[op.outputs.len() - call.tools.len() + i]
                        .fact
                        .clone()
                })
                .collect();
        }
        additions.extend(state.tools.iter().cloned());
        let input = CallInput {
            call: id.clone(),
            attempt: self.attempt.attempt_id.clone(),
            observed: staged.observed.clone(),
            representations,
            renderer_version: 1,
            context_version: 1,
            requested_model: call.observation.requested_model.clone(),
            api: api.as_str().into(),
            effective_nonsecret_settings: [("cache".into(), serde_json::to_value(call.cache)?)]
                .into(),
            sources: Vec::new(),
            accepted_additions: additions,
            messages: messages
                .into_iter()
                .collect::<Option<_>>()
                .context("missing prepared slot")?,
            tools: state.tools.clone(),
            fidelity: Fidelity::Approximate,
            reasons: vec!["Accepted inputs and declarations, not serializer byte evidence".into()],
        };
        staged.validate_preparation(&input)?;
        if let Some(compaction) = &mut state.compaction {
            compaction.prepared = Some(input.clone());
        }
        if state.pinned.is_some() {
            state.require_active(&session, &self.attempt).await?;
            let pinned = state.pinned.as_mut().expect("pinned turn");
            pinned.model = Some(exec);
            pinned.selection = Some(input);
        } else {
            staged
                .observe(Observation::Prepared {
                    input: Box::new(input),
                })
                .await?;
            Box::pin(state.commit(&session, &self.attempt, exec.txn)).await?;
            let intent = state.transaction(db).await?;
            Staging::observe_in(
                &intent,
                self.path.as_ref().map(|path| path.id.store.as_str()),
                Observation::DispatchIntent {
                    call: id,
                    attempt: self.attempt.attempt_id.clone(),
                },
            )
            .await?;
            Box::pin(state.commit(&session, &self.attempt, intent)).await?;
        }
        state.next_model = sequence + 1;
        state.pending = Some(call.observation);
        Ok(())
    }

    async fn fenced_observe(&self, call: usage::CallObservation) -> anyhow::Result<()> {
        let mut state = self.state.lock().await;
        ensure!(
            call.responded
                && state
                    .pending
                    .as_ref()
                    .is_some_and(
                        |prior| prior.model_sequence == call.model_sequence && !prior.responded
                    ),
            "unmatched fenced model return"
        );
        // Stage accounting with the native response through record(), never as
        // an independently committed telemetry row.
        state.pending = Some(call);
        Ok(())
    }

    async fn fenced_record(&self, message: RuntimeRecord) -> anyhow::Result<()> {
        if matches!(message, RuntimeRecord::Cancelled)
            && let Some(cancel) = &self.state.lock().await.cancel
        {
            ensure!(cancel.is_cancelled(), "unmatched fenced stop");
            return Ok(());
        }
        let session = self.write_session().await?;
        let db = session.database();
        let mut state = self.state.lock().await;
        let exec = if let Some(pinned) = &mut state.pinned {
            match &message {
                RuntimeRecord::ModelResponse { .. } => pinned
                    .model
                    .take()
                    .context("model response has no execution transaction")?,
                RuntimeRecord::ToolResult {
                    model_sequence,
                    call_index,
                    ..
                } => {
                    match pinned.tool.take() {
                        Some((sequence, index, exec))
                            if sequence == *model_sequence && index == *call_index =>
                        {
                            exec
                        }
                        Some(_) => {
                            anyhow::bail!("tool outcome does not match its execution transaction")
                        }
                        // Approval refusal, unknown tool, and other no-invoke
                        // outcomes have no effect whose cut needs retaining.
                        None => pinned::Execution::current(db).await?,
                    }
                }
                _ => anyhow::bail!("unsupported pinned runtime observation"),
            }
        } else {
            pinned::Execution {
                at: state.frontier().clone(),
                txn: state.transaction(db).await?,
            }
        };
        let txn = exec.txn;
        let branch = self
            .identity
            .execution_id
            .as_deref()
            .context("missing fenced branch")?;
        let staged = self
            .staging(db, &exec.at, &txn, branch, state.pinned.is_some())
            .await?;
        match message {
            RuntimeRecord::ModelResponse {
                model_sequence,
                content,
                tool_calls,
                provider_extra,
                metadata,
                terminal,
            } => {
                if let Some(path) = &self.path {
                    ensure!(
                        tool_calls
                            .iter()
                            .all(|call| Some(&call.name) == path.tool.as_ref()),
                        "tool call is not admitted on this path"
                    );
                }
                let call = self.call_id(model_sequence);
                let observed = state
                    .pending
                    .take()
                    .filter(|obs| {
                        obs.responded
                            && obs.model_sequence == model_sequence
                            && obs.metadata == metadata
                    })
                    .context("response lacks its returned call observation")?;
                let native = NativeResponse {
                    call: call.clone(),
                    attempt: self.attempt.attempt_id.clone(),
                    content,
                    tool_calls,
                    provider_extra: provider_extra.into_iter().collect(),
                    metadata,
                };
                let accounting = Box::new(Accounting {
                    agent: self.identity.agent.clone(),
                    timestamp: observed.timestamp,
                    request_budget_tokens: observed.request_budget_tokens,
                    input_tokens: observed.input_tokens,
                    output_tokens: observed
                        .output_tokens
                        .context("missing output accounting")?,
                    prices: observed.prices,
                });
                let op = match &mut state.pinned {
                    #[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
                    Some(pin) if pin.applied.is_some() => {
                        let (used, _) = pin.applied.take().unwrap();
                        let input = pin.selection.take().context("missing prepared input")?;
                        ensure!(
                            input.call == call && observed.requested_model == used.requested_model,
                            "returned call differs from prepared request"
                        );
                        Box::pin(staged.stage_model_v2(
                            db,
                            &used,
                            native,
                            input.messages,
                            input.tools,
                            *accounting,
                        ))
                        .await?
                    }
                    pinned => {
                        let op = staged
                            .append(vec![(
                                Payload::NativeModelResponse { response: native },
                                View::NativeExchange,
                            )])
                            .await?;
                        let response = op.fact_id(0);
                        let observation = if let Some(pinned) = pinned {
                            let mut input = pinned
                                .selection
                                .take()
                                .context("missing model input selection")?;
                            Observation::ModelExecuted {
                                result: Box::new(ModelExecution {
                                    response: response.clone(),
                                    requested_model: input.requested_model,
                                    cache: input
                                        .effective_nonsecret_settings
                                        .remove("cache")
                                        .context("missing model cache options")?,
                                    messages: input.messages,
                                    tools: input.tools,
                                    accounting,
                                }),
                            }
                        } else {
                            Observation::Outcome {
                                call,
                                attempt: self.attempt.attempt_id.clone(),
                                status: CallStatus::Responded,
                                response: Some(response.clone()),
                                accounting: Some(accounting),
                            }
                        };
                        staged.observe(observation).await?;
                        op
                    }
                };
                let response = op.fact_id(0);
                #[cfg(test)]
                ensure!(
                    state.fail != Some(FailCommit::Response),
                    "injected refusal after staging response and accounting"
                );
                let entry = Box::pin(state.commit(&session, &self.attempt, txn)).await?;
                state.responses.insert(model_sequence, response.clone());
                state
                    .exchanges
                    .insert(model_sequence, vec![op.representation_id(0)]);
                if terminal {
                    state.terminal = Some(response);
                    if let Some(pinned) = &mut state.pinned {
                        pinned.terminal = Some(entry);
                    }
                }
            }
            RuntimeRecord::ToolResult {
                model_sequence,
                call_index,
                call_id,
                name,
                output,
                outcome,
            } => {
                let response = state
                    .responses
                    .get(&model_sequence)
                    .context("tool result without native response")?;
                let Payload::NativeModelResponse { response: native } = staged.payload(response)?
                else {
                    anyhow::bail!("tool result without native call");
                };
                let call = native
                    .tool_calls
                    .get(call_index)
                    .filter(|call| call.id == call_id && call.name == name)
                    .context("tool result has wrong occurrence")?;
                let execution = ToolExecutionId {
                    call: ToolCallId {
                        response: response.clone(),
                        index: call_index.try_into()?,
                    },
                    attempt: self.attempt.attempt_id.clone(),
                    ordinal: 0,
                };
                let op = staged
                    .append(vec![(
                        Payload::ToolOutcome {
                            execution,
                            executed_arguments: call.arguments.clone(),
                            content: output,
                            outcome,
                        },
                        View::ToolResult,
                    )])
                    .await?;
                Box::pin(state.commit(&session, &self.attempt, txn)).await?;
                state
                    .exchanges
                    .get_mut(&model_sequence)
                    .context("missing response representation")?
                    .push(op.representation_id(0));
            }
            _ => anyhow::bail!("unsupported runtime observation on fenced turn"),
        }
        Ok(())
    }

    pub(super) async fn complete(
        &self,
        session: &mut Session,
        final_entry: Option<SessionEntry>,
        outbound: Option<SessionEntry>,
    ) -> anyhow::Result<()> {
        let final_entry = final_entry
            .filter(|entry| {
                entry.entry_type == EntryType::Message
                    && entry.routing.is_none()
                    && entry.sender == self.identity.agent
            })
            .context("fenced turn requires a local final message")?;
        ensure!(outbound.is_none(), "fenced turn cannot settle an outbox");
        session.refresh_writer().await?;
        let db = session.database();
        let mut state = self.state.lock().await;
        let sender = if state.pinned.is_some() {
            ensure!(
                !final_entry.sender.trim().is_empty(),
                "pinned completion requires a nonblank sender"
            );
            Some(final_entry.sender)
        } else {
            None // Keep the original unpinned receipt shape.
        };
        let response = state
            .terminal
            .take()
            .context("no unsettled terminal response")?;
        let (at, txn) = if let Some(pinned) = &mut state.pinned {
            let at = Snapshot::from([pinned
                .terminal
                .take()
                .context("missing terminal model Entry")?]);
            let txn = db.new_transaction_at(&at).await?;
            (at, txn)
        } else {
            (state.frontier().clone(), state.transaction(db).await?)
        };
        let staged = self
            .staging(
                db,
                &at,
                &txn,
                self.identity
                    .execution_id
                    .as_deref()
                    .context("missing fenced branch")?,
                state.pinned.is_some(),
            )
            .await?;
        let publication = staged.publish(&response, &final_entry.content).await?;
        staged
            .observe(Observation::TurnCompleted {
                completion: Completion {
                    response,
                    publication,
                    attempt: self.attempt.attempt_id.clone(),
                    sender,
                },
            })
            .await?;
        stage_attempt(
            &txn,
            &TurnAttempt {
                status: TurnAttemptStatus::Completed,
                completed_at: Some(final_entry.timestamp),
                ..self.attempt.clone()
            },
        )
        .await?;
        #[cfg(test)]
        ensure!(
            state.fail != Some(FailCommit::Completion),
            "injected refusal after staging completion"
        );
        Box::pin(state.commit(session, &self.attempt, txn)).await?;
        #[cfg(any(test, feature = "tui-path-fixture"))]
        state.path_permit.take();
        Ok(())
    }
}

impl FencedTurn {
    fn frontier(&self) -> &Snapshot {
        &self.legacy.as_ref().expect("legacy fixture").frontier
    }

    async fn transaction(&self, db: &Database) -> anyhow::Result<Transaction> {
        if self.compaction.is_none() {
            Session::require_accepted_history_frontier(db, self.frontier()).await?;
        }
        Ok(db.new_transaction_at(self.frontier()).await?)
    }

    async fn commit(
        &mut self,
        session: &Session,
        attempt: &TurnAttempt,
        txn: Transaction,
    ) -> anyhow::Result<eidetica::entry::ID> {
        self.require_active(session, attempt).await?;
        let entry = txn.commit().await?;
        if let Some(legacy) = &mut self.legacy {
            legacy.frontier = Snapshot::from([entry.clone()]);
        }
        Ok(entry)
    }

    async fn require_active(&self, session: &Session, attempt: &TurnAttempt) -> anyhow::Result<()> {
        if let Some(lineage) = &self.legacy
            && lineage.require_current
        {
            ensure!(
                session.database().snapshot().await? == lineage.frontier,
                "Session changed during path execution"
            );
        }
        if let Some(cancel) = &self.cancel {
            // Eidetica signs against the transaction's historical parents. Check
            // live authority separately; the synthetic writer does not provide a
            // distributed compare-and-swap against revocation or cancellation.
            ensure!(
                session
                    .database()
                    .current_permission()
                    .await
                    .context("fenced writer authority unavailable")?
                    .can_write(),
                "fenced writer has no current write permission"
            );
            ensure!(
                session
                    .read_turn_attempt(&attempt.attempt_id)
                    .await?
                    .as_ref()
                    == Some(attempt),
                "fenced turn no longer owns its attempt"
            );
            ensure!(!cancel.is_cancelled(), "fenced turn cancelled");
        }
        Ok(())
    }
}

pub(super) struct PathExecution {
    pub(super) id: crate::session::ConversationPathId,
    /// Fixtures admit a known, in-process tool, not a configured tool surface.
    tool: Option<String>,
}

impl runtime::RuntimeRecorder for FixtureRecorder {
    fn context_compaction(&self) -> Option<&dyn crate::session::ContextCompaction> {
        self.compaction.then_some(self)
    }

    fn begin_turn(&self, resuming: bool) -> Result<(), String> {
        if resuming || self.admitted.swap(true, Ordering::AcqRel) {
            return Err("fenced attempt cannot execute twice or resume".into());
        }
        Ok(())
    }

    fn validate_turn_scope(
        &self,
        ctx: &crate::tool::ToolContext,
        hub: Option<&crate::extension::ExtensionHub>,
        scope: &runtime::ModelCallScope,
    ) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if hub.is_some_and(crate::extension::ExtensionHub::has_durable_context)
            || scope
                .sources
                .iter()
                .any(|source| matches!(source, ContextSource::DurableContribution { .. }))
        {
            return Err("durable context is not scoped to a conversation path".into());
        }
        if scope.context_strategy.is_some()
            || hub.is_some_and(crate::extension::ExtensionHub::has_context_projection)
            || ctx
                .active_extensions
                .contains(crate::extensions::autocompact::NAME)
        {
            return Err(
                "context projection and compaction are not supported on conversation paths".into(),
            );
        }
        if !Arc::ptr_eq(&ctx.session, &self.session)
            || ctx.agent_name != self.identity.agent
            || ctx.turn_request_id.as_ref() != Some(&self.attempt.request_id)
            || ctx.allow_no_reply
            || !ctx.active_extensions.is_empty()
        {
            return Err(
                "path execution requires its local Session, Agent and request without extensions"
                    .into(),
            );
        }
        if ctx
            .definitions()
            .iter()
            .any(|tool| Some(&tool.name) != path.tool.as_ref())
        {
            return Err("tool is not admitted for the conversation path fixture".into());
        }
        Ok(())
    }

    fn prepare_call<'a>(&'a self, call: CallPreparation<'a>) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(self.fenced_prepare(call).map_err(|err| err.to_string()))
    }

    fn fresh_call_context<'a>(
        &'a self,
        messages: &'a [RuntimeMessage],
        sources: &'a [ContextSource],
    ) -> BoxFuture<'a, Result<Option<runtime::CallContext>, String>> {
        Box::pin(
            self.fresh_pinned_context(messages, sources)
                .map_err(|err| err.to_string()),
        )
    }

    fn begin_tool_execution<'a>(
        &'a self,
        model_sequence: u64,
        call_index: usize,
        name: &'a str,
        args: &'a serde_json::Value,
    ) -> BoxFuture<'a, Result<(), String>> {
        if self.path.is_some() {
            return Box::pin(self.require_fenced_active().map_err(|err| err.to_string()));
        }
        Box::pin(
            self.begin_pinned_tool(model_sequence, call_index, name, args)
                .map_err(|err| err.to_string()),
        )
    }

    fn record(&self, message: RuntimeRecord) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(self.fenced_record(message).map_err(|err| err.to_string()))
    }

    fn observe_call(&self, call: usage::CallObservation) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(self.fenced_observe(call).map_err(|err| err.to_string()))
    }

    fn checkpoint_job_wait(
        &self,
        _wait: runtime::JobWaitIntent,
    ) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move { Err("fenced turn cannot checkpoint a job wait".into()) })
    }
}
