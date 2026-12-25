//! The pinned fixture has one live transaction per execution. It has no
//! reopen-to-execute path, durable dispatch lease, or external effect grant.
use super::*;
use crate::agent_db::AgentDb;
use eidetica::entry::ID;

#[cfg(all(feature = "tui-inference-fixture", unix))]
mod tui_fixture;
#[cfg(all(feature = "tui-inference-fixture", unix))]
pub use tui_fixture::InferenceFixture;

pub(super) struct PinnedTurn {
    pub(super) agent: AgentDb,
    /// Read once, at acceptance, from the exact pinned revision.
    instructions: String,
    pub(super) model: Option<Execution>,
    pub(super) selection: Option<crate::session::CallInput>,
    #[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
    pub(super) applied: Option<(
        crate::session::conversation::settings::Settings,
        Vec<crate::tool::ToolDefinition>,
    )>,
    #[cfg(all(unix, any(test, feature = "tui-inference-fixture")))]
    pub(super) retry: Option<ID>,
    pub(super) tool: Option<(u64, usize, Execution)>,
    pub(super) terminal: Option<ID>,
}

pub(super) struct Execution {
    pub(super) at: Snapshot,
    pub(super) txn: Transaction,
}

impl Execution {
    pub(super) async fn current(db: &Database) -> anyhow::Result<Self> {
        // This verified-history read runs inside both the model and tool
        // runtime futures, which already have substantial debug frames.
        let at = Box::pin(Session::history(db)).await?.snapshot().clone();
        let txn = db.new_transaction_at(&at).await?;
        Ok(Self { at, txn })
    }
}

impl TurnRecorder {
    pub(in crate::session::turn_recorder) async fn fresh_pinned_context(
        &self,
        fenced: &Mutex<FencedTurn>,
        messages: &[RuntimeMessage],
        sources: &[ContextSource],
    ) -> anyhow::Result<Option<crate::runtime::CallContext>> {
        if fenced.lock().await.pinned.is_none() {
            return Ok(None);
        }
        let session = self.write_session().await.map_err(anyhow::Error::msg)?;
        let mut state = fenced.lock().await;
        state.require_active(&session, &self.attempt).await?;
        let pin = state.pinned.as_mut().context("missing pinned turn")?;
        ensure!(
            pin.model.is_none() && pin.tool.is_none(),
            "execution already in progress"
        );
        let db = session.database();
        let exec = Box::pin(Execution::current(db)).await?;
        let call = self.call_id(0);
        #[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
        let staged = Box::pin(Staging::at_pinned(db, &exec.at, &exec.txn, &call.branch)).await?;
        #[cfg(not(any(test, all(feature = "tui-inference-fixture", unix))))]
        let staged = Box::pin(Staging::at(db, &exec.at, &exec.txn, &call.branch)).await?;
        let mut fresh = crate::runtime::CallContext {
            messages: Vec::new(),
            sources: Vec::new(),
        };
        if !pin.instructions.is_empty() {
            fresh
                .messages
                .push(RuntimeMessage::System(pin.instructions.clone()));
            fresh.sources.push(ContextSource::Instructions);
        }
        // The one inline prompt comes from the pinned Agent revision, not
        // from caller-selected latest config. Preserve actual hook injections.
        for (message, source) in messages.iter().zip(sources) {
            if *source == ContextSource::TurnInjection {
                fresh.messages.push(message.clone());
                fresh.sources.push(source.clone());
            }
        }
        for group in staged.context_for(&pin.agent.id().to_string())?.groups {
            let HistoryBody::Recorded { messages, .. } = group.body else {
                anyhow::bail!("pinned fixture requires signed context");
            };
            for (message, id) in messages {
                fresh.messages.push(message);
                fresh
                    .sources
                    .push(ContextSource::ConversationRepresentation { id });
            }
        }
        pin.model = Some(exec);
        Ok(Some(fresh))
    }

    pub(in crate::session::turn_recorder) async fn begin_pinned_tool(
        &self,
        fenced: &Mutex<FencedTurn>,
        sequence: u64,
        index: usize,
        name: &str,
        args: &serde_json::Value,
    ) -> anyhow::Result<()> {
        if fenced.lock().await.pinned.is_none() {
            return Ok(());
        }
        let session = self.write_session().await.map_err(anyhow::Error::msg)?;
        let mut state = fenced.lock().await;
        state.require_active(&session, &self.attempt).await?;
        let pin = state.pinned.as_ref().context("missing pinned turn")?;
        ensure!(
            pin.tool.is_none() && pin.model.is_none(),
            "execution already in progress"
        );
        let db = session.database();
        let exec = Box::pin(Execution::current(db)).await?;
        let response = state
            .responses
            .get(&sequence)
            .context("tool has no native response")?;
        let id = self.call_id(sequence);
        let staged = Box::pin(Staging::at(db, &exec.at, &exec.txn, &id.branch)).await?;
        let Payload::NativeModelResponse { response } = staged.payload(response)? else {
            anyhow::bail!("tool has no native call");
        };
        let call = response
            .tool_calls
            .get(index)
            .context("invalid tool occurrence")?;
        ensure!(
            call.name == name
                && serde_json::from_str::<serde_json::Value>(&call.arguments)? == *args,
            "fixture cannot execute altered tool arguments"
        );
        state.pinned.as_mut().unwrap().tool = Some((sequence, index, exec));
        Ok(())
    }
}

#[cfg(all(test, unix))]
impl TurnRecorder {
    // Only the still-running in-memory adapter can supply a positive refusal.
    // Never reconstruct a permit from history or an ambiguous transport error.
    pub(in crate::session::turn_recorder) async fn rejected_fixture(
        &self,
        authorize: bool,
        refuse_commit: bool,
    ) -> anyhow::Result<()> {
        let session = self.write_session().await.map_err(anyhow::Error::msg)?;
        let db = session.database();
        let mut state = self.fenced.as_ref().context("not fenced")?.lock().await;
        ensure!(
            state.next_model == 1 && state.terminal.is_none(),
            "wrong rejection sequence"
        );
        let observed = state.pending.take().context("no pending transport")?;
        let pin = state.pinned.as_mut().context("missing pin")?;
        let exec = pin.model.take().context("missing execution")?;
        let (used, tools) = pin.applied.take().context("missing controls")?;
        ensure!(tools.is_empty(), "tool transport cannot retry");
        let input = pin.selection.take().context("missing selection")?;
        let call = self.call_id(0);
        ensure!(
            input.call == call && input.attempt == self.attempt.attempt_id,
            "wrong rejected call"
        );
        let staged = Box::pin(self.staging(db, &exec.at, &exec.txn, &call.branch, true)).await?;
        let retry = Box::pin(staged.stage_rejection(db, &used, input, observed)).await?;
        ensure!(!refuse_commit, "injected rejection commit refusal");
        let receipt = Box::pin(state.commit(&session, &self.attempt, exec.txn)).await?;
        ensure!(!retry && authorize, "no further transport authorized");
        state.pinned.as_mut().unwrap().retry = Some(receipt);
        Ok(())
    }
}

#[cfg(all(unix, any(test, feature = "tui-inference-fixture")))]
impl TurnRecorder {
    /// Bind the adapter's actual controls to the retained execution before
    /// releasing the serialized request to the in-memory recorder.
    pub(in crate::session::turn_recorder) async fn bind_adapter_fixture(
        &self,
        resolved: &crate::inference::Resolved<'_>,
        cache: &crate::cache::CacheOptions,
        wire: &serde_json::Value,
        tools: &[crate::tool::ToolDefinition],
    ) -> anyhow::Result<()> {
        let used = crate::session::conversation::settings::Settings::from_serialized(
            resolved, cache, wire,
        )
        .context("serialized request controls")?;
        let mut state = self.fenced.as_ref().context("not fenced")?.lock().await;
        let pin = state.pinned.as_mut().context("missing pin")?;
        ensure!(
            pin.model.is_some() && pin.applied.is_none() && pin.selection.is_none(),
            "wrong or repeated fixture preparation"
        );
        ensure!(
            tools.is_empty()
                || (pin.retry.is_none()
                    && used.api()? == crate::config::ModelApi::ChatCompletions
                    && used.candidate_id == "o"
                    && tools.len() == 1),
            "unsupported fixture tools"
        );
        pin.applied = Some((used, tools.to_vec()));
        Ok(())
    }
}

#[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
impl Session {
    /// Create the fixture's pinned Session or join another Agent to it.
    #[cfg(test)]
    pub(in crate::session) async fn fixture_join_agent(
        session: &Arc<Mutex<Self>>,
        agent: &AgentDb,
    ) -> anyhow::Result<ID> {
        let mut session = session.lock().await;
        session.refresh_writer().await?;
        let db = session.database();
        ensure!(
            db.current_permission().await?.can_write(),
            "no current Session write permission"
        );
        let read = Self::history(db).await?;
        let root = Snapshot::from([db.root_id().clone()]);
        let at = read.snapshot();
        let txn = db.new_transaction_at(at).await?;
        let (_, config) = agent
            .read_config_bound(&agent.database().snapshot().await?)
            .await?;
        if at == &root {
            ensure!(
                read.entries().await?.is_empty(),
                "expected fresh Session for first pin"
            );
            stage_pinned_descriptor(&txn, db, at).await?;
        } else {
            ensure!(
                read.agent_pin(&agent.id()).await?.is_none(),
                "Agent already pinned in this Session"
            );
        }
        crate::session::conversation::pins::stage(&txn, config, false).await?;
        Ok(txn.commit().await?)
    }

    /// A Session write wakes this check; it never responds by itself. One
    /// history read resolves the Agent's unique pin, the exact config is read
    /// once, and the input commits with its Started attempt only if the Agent
    /// owes a response. Unavailable or ambiguous pins accept nothing.
    #[cfg(test)]
    pub(in crate::session) async fn start_pinned_fixture(
        session: Arc<Mutex<Self>>,
        agent: AgentDb,
        entry: SessionEntry,
        display: String,
        cancel: TurnCancel,
    ) -> anyhow::Result<(ID, TurnAttempt, TurnRecorder)> {
        Box::pin(Self::submit_pinned_fixture(
            session,
            agent,
            entry,
            display,
            cancel,
            crate::session::conversation::intent::Submission::Ordinary,
        ))
        .await
    }

    pub(in crate::session) async fn submit_pinned_fixture(
        session: Arc<Mutex<Self>>,
        agent: AgentDb,
        entry: SessionEntry,
        display: String,
        cancel: TurnCancel,
        submission: crate::inference::Submission<
            impl Into<crate::session::conversation::intent::Edit>,
        >,
    ) -> anyhow::Result<(ID, TurnAttempt, TurnRecorder)> {
        use crate::{inference::Submission, session::conversation::intent};
        ensure!(
            entry.sender != display,
            "an Agent's own reply is not input it owes a response to"
        );
        let mut guard = session.lock().await;
        guard.refresh_writer().await?;
        let db = guard.database();
        ensure!(
            db.current_permission().await?.can_write() && !cancel.is_cancelled(),
            "cannot accept input without live writer"
        );
        let exec = Execution::current(db).await?;
        let staged = Box::pin(Staging::at_pinned(db, &exec.at, &exec.txn, "fixture")).await?;
        let (pin, reference) = staged.agent_pin(&agent.id())?;
        let config = agent.read_config_ref(&reference).await?;
        ensure!(
            config.prompt_sources.is_none()
                && config.system_prompt_ref.is_none()
                && config.system_prompt_files.is_empty(),
            "fixture only reads inline pinned instructions"
        );
        // All reads and the optional edit share the input's parents. Never
        // re-read the merged projection to obtain a just-staged default.
        let (defaults, one_call) = match submission {
            Submission::Edit {
                observed,
                edit,
                one_call,
            } => {
                ensure!(config.inference.is_some(), "missing pinned profile");
                let heads = Box::pin(observed.validate(db, &exec.at, &agent.id(), &pin)).await?;
                let defaults = Box::pin(intent::stage(
                    db,
                    &exec.txn,
                    &agent.id(),
                    heads,
                    edit.into(),
                ))
                .await?;
                (defaults, one_call)
            }
            Submission::OneCall { observed, request } => (
                Box::pin(observed.validate(db, &exec.at, &agent.id(), &pin))
                    .await?
                    .agreed()?,
                Some(request),
            ),
            Submission::Ordinary => (
                Box::pin(intent::read_at(db, &exec.at, &agent.id()))
                    .await?
                    .agreed()?,
                None,
            ),
        };
        let one_call = one_call.map(intent::Request::from);
        match &config.inference {
            Some(profile) => defaults.validate_selection(profile, one_call.as_ref())?,
            None => ensure!(
                defaults == intent::Value::default() && one_call.is_none(),
                "missing pinned profile"
            ),
        }
        let (_, accepted, attempt) = staged
            .accept_pinned_input(entry, &agent.id(), pin, one_call)
            .await?;
        drop(staged);
        let entry = exec.txn.commit().await?;
        drop(guard);
        let mut recorder = Self::turn_recorder(
            session,
            &attempt,
            TurnCallIdentity {
                agent: display,
                requested_model: String::new(),
                execution_id: Some(accepted.branch.clone()),
            },
            Default::default(),
        );
        recorder.fenced = Some(Mutex::new(FencedTurn {
            legacy: None,
            pinned: Some(PinnedTurn {
                agent,
                instructions: config.system_prompt,
                model: None,
                selection: None,
                #[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
                applied: None,
                #[cfg(all(unix, any(test, feature = "tui-inference-fixture")))]
                retry: None,
                tool: None,
                terminal: None,
            }),
            compaction: None,
            cancel: Some(cancel),
            input: accepted.representation(),
            next_model: 0,
            pending: None,
            responses: Default::default(),
            additions: Default::default(),
            tools: Vec::new(),
            exchanges: Default::default(),
            terminal: None,
            #[cfg(test)]
            fail: None,
            #[cfg(any(test, feature = "tui-path-fixture"))]
            path_permit: None,
        }));
        Ok((entry, attempt, recorder))
    }
}
