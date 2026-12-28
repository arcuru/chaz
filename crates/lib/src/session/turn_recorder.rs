//! Persistence for the runtime's awaited recording seam. The executor still
//! schedules calls, tool effects and publication; this recorder writes the
//! selected history format without choosing when to run them.
use super::{
    EntryType, Session, SessionEntry, TurnAttempt, TurnCallIdentity, TurnRequestId,
    TurnTranscriptMessage, TurnTranscriptRecord, execution, fixed_call, jobs, steering, usage,
    wait_resume,
};
use crate::runtime;
use chrono::Utc;
use eidetica::{Database, Snapshot};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use tokio::sync::Mutex;

mod fenced;
#[cfg(all(feature = "tui-inference-fixture", unix))]
pub use fenced::InferenceFixture;
#[cfg(feature = "tui-path-fixture")]
pub use fenced::PathFixture;
#[cfg(test)]
mod fenced_tests;
#[cfg(all(unix, any(test, feature = "tui-inference-fixture")))]
mod recording;
#[cfg(all(feature = "tui-inference-fixture", unix))]
pub use recording::FixtureSelection;

/// The writer bound to one attempt and one execution branch.
pub(crate) struct TurnRecorder {
    session: Arc<Mutex<Session>>,
    attempt: TurnAttempt,
    identity: TurnCallIdentity,
    sequence: AtomicU32,
    terminal: std::sync::Mutex<Option<TurnTranscriptRecord>>,
    explicit_bridge_send: AtomicBool,
    /// The session state this attempt's context was assembled from. Without
    /// it a wait cannot be reconstructed, so none is checkpointed.
    context_snapshot: Option<Snapshot>,
    can_suspend: bool,
    matrix_history: Option<fixed_call::FixedCall>,
    #[cfg(test)]
    fail_after: Option<Arc<std::sync::Mutex<Option<usize>>>>,
    fenced: Option<Mutex<fenced::FencedTurn>>,
    fenced_admitted: AtomicBool,
    fenced_compaction: bool,
    path: Option<PathExecution>,
}

struct PathExecution {
    id: super::ConversationPathId,
    /// Fixtures admit a known, in-process tool, not a configured tool surface.
    tool: Option<String>,
}

#[derive(Default)]
pub(crate) struct TurnRecorderOptions {
    pub next_sequence: u64,
    pub explicit_bridge_send: bool,
    pub context_snapshot: Option<Snapshot>,
    pub can_suspend: bool,
    pub matrix_history: Option<fixed_call::FixedCall>,
    #[cfg(test)]
    pub fail_after: Option<Arc<std::sync::Mutex<Option<usize>>>>,
}

impl Session {
    pub(crate) fn turn_recorder(
        session: Arc<Mutex<Self>>,
        attempt: &TurnAttempt,
        identity: TurnCallIdentity,
        options: TurnRecorderOptions,
    ) -> TurnRecorder {
        TurnRecorder {
            session,
            attempt: attempt.clone(),
            identity,
            sequence: AtomicU32::new(options.next_sequence as u32),
            terminal: Default::default(),
            explicit_bridge_send: AtomicBool::new(options.explicit_bridge_send),
            context_snapshot: options.context_snapshot,
            can_suspend: options.can_suspend,
            matrix_history: options.matrix_history,
            #[cfg(test)]
            fail_after: options.fail_after,
            fenced: None,
            fenced_admitted: AtomicBool::new(false),
            fenced_compaction: false,
            path: None,
        }
    }
}

impl TurnRecorder {
    async fn issue_matrix_history(
        &self,
        endpoint: &fixed_call::FixedCall,
        intent: runtime::MatrixHistoryIntent<'_>,
    ) -> anyhow::Result<runtime::MatrixObservation> {
        if intent.issue.is_some() && intent.cancel.is_some_and(runtime::TurnCancel::is_cancelled) {
            return Ok(runtime::MatrixObservation::Cancelled);
        }
        anyhow::ensure!(
            self.fenced.is_none()
                && self.identity.execution_id.is_none()
                && intent.site.execution_id.is_none()
                && intent.site.attempt_id == self.attempt.attempt_id
                && intent.site.request_id == self.attempt.request_id
                && intent.site.agent == self.identity.agent,
            "fixed history call does not belong to this recorder"
        );
        let mut endpoint = endpoint.clone();
        if let Some((arguments, timeout, model_origin)) = intent.issue {
            let Some(context) = self.context_snapshot.clone() else {
                return Ok(runtime::MatrixObservation::NotConfigured);
            };
            let deadline = Utc::now() + chrono::TimeDelta::from_std(timeout)?;
            endpoint
                .issue_with_model_origin(
                    intent.site.clone(),
                    arguments.to_string(),
                    context,
                    deadline,
                    Some(model_origin),
                )
                .await?;
        }
        // No retry on an ambiguous issue; a later run may only observe the
        // original signed request if it actually committed.
        self.observe_issued_matrix_history(
            &mut endpoint,
            intent.site,
            intent.cancel,
            intent.leak_detector,
        )
        .await
    }

    async fn observe_issued_matrix_history(
        &self,
        endpoint: &mut fixed_call::FixedCall,
        site: &super::worker_links::WorkerCallSite,
        cancel: Option<&runtime::TurnCancel>,
        leak_detector: &crate::security::LeakDetector,
    ) -> anyhow::Result<runtime::MatrixObservation> {
        loop {
            if cancel.is_some_and(runtime::TurnCancel::is_cancelled) {
                endpoint.cancel(site).await?;
            }
            let (wait, record) = endpoint
                .resume_checked(site, |output| {
                    leak_detector
                        .scan(output)
                        .is_ok_and(|scanned| scanned == output)
                })
                .await?;
            if let fixed_call::Wait::Pending { deadline } = wait {
                // Hints are not authority. This opt-in bounded wait can
                // independently observe a missed hint or its own deadline.
                let next = (deadline - Utc::now())
                    .to_std()
                    .unwrap_or_default()
                    .min(std::time::Duration::from_millis(200));
                if let Some(cancel) = cancel {
                    tokio::select! {
                        _ = cancel.cancelled() => {},
                        _ = tokio::time::sleep(next) => {},
                    }
                } else {
                    tokio::time::sleep(next).await;
                }
                continue;
            }
            let record =
                record.ok_or_else(|| anyhow::anyhow!("history wait was already paired"))?;
            self.accept_matrix_result(&record)?;
            if matches!(wait, fixed_call::Wait::Cancelled)
                || cancel.is_some_and(runtime::TurnCancel::is_cancelled)
            {
                return Ok(runtime::MatrixObservation::Cancelled);
            }
            let proof = endpoint
                .paired_matrix_wait(&site.request_id, &site.attempt_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("exact history pair is no longer available"))?;
            anyhow::ensure!(
                record == proof.record,
                "fixed history result changed after pairing"
            );
            return Ok(runtime::MatrixObservation::Paired(Box::new(proof)));
        }
    }

    fn accept_matrix_result(&self, record: &TurnTranscriptRecord) -> anyhow::Result<()> {
        anyhow::ensure!(
            record.request_id == self.attempt.request_id
                && record.attempt_id == self.attempt.attempt_id
                && record.identity.as_ref() == Some(&self.identity),
            "paired history result does not belong to this recorder"
        );
        let sequence = u32::try_from(record.sequence)?;
        let next = sequence
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("history transcript sequence overflow"))?;
        self.sequence
            .compare_exchange(sequence, next, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| anyhow::anyhow!("history result is not the next recorder sequence"))?;
        Ok(())
    }

    pub(crate) fn has_explicit_bridge_send(&self) -> bool {
        self.explicit_bridge_send.load(Ordering::Acquire)
    }

    /// Recover a question candidate from the model fact even when the runtime
    /// suppressed the visible text because the turn requires `finish`.
    pub(crate) fn terminal_question(&self) -> Option<String> {
        self.terminal
            .lock()
            .unwrap()
            .as_ref()
            .and_then(TurnTranscriptRecord::terminal_model_text)
            .filter(|text| jobs::input::is_question(text))
            .map(str::to_owned)
    }

    /// Settle using the caller's existing lock on this recorder's Session,
    /// held across any reply preflight and the commit.
    pub(crate) async fn complete(
        &self,
        session: &mut Session,
        final_entry: Option<SessionEntry>,
        outbound: Option<SessionEntry>,
    ) -> anyhow::Result<()> {
        if let Some(fenced) = &self.fenced {
            return Box::pin(self.fenced_complete(fenced, session, final_entry, outbound)).await;
        }
        let transcript = self.terminal.lock().unwrap().clone();
        session
            .complete_turn_attempt_for_branch(
                &self.attempt,
                final_entry,
                outbound,
                transcript,
                self.identity.execution_id.as_deref(),
            )
            .await
    }

    /// Keep late job evidence without writing a receipt or completing the attempt.
    pub(crate) async fn preserve_undelivered(
        &self,
        db: &Database,
        terminal: jobs::JobTerminal,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(self.fenced.is_none(), "fenced turn cannot settle a job");
        let branch =
            self.identity.execution_id.as_ref().ok_or_else(|| {
                anyhow::anyhow!("undelivered outcome requires an execution branch")
            })?;
        let transcript = self.terminal.lock().unwrap().take();
        execution::record_undelivered(
            db,
            &execution::ExecutionOutcome {
                execution_id: branch.clone(),
                result: jobs::JobResult {
                    attempt_id: self.attempt.attempt_id.clone(),
                    terminal,
                    execution_id: Some(branch.clone()),
                },
                delivered: false,
            },
            transcript.as_ref(),
        )
        .await
    }

    async fn write_session(&self) -> Result<tokio::sync::MutexGuard<'_, Session>, String> {
        let mut session = self.session.lock().await;
        session
            .refresh_writer()
            .await
            .map_err(|error| format!("runtime persistence failed: writer refresh: {error}"))?;
        Ok(session)
    }
}

impl runtime::RuntimeRecorder for TurnRecorder {
    fn observe_matrix_history<'a>(
        &'a self,
        intent: runtime::MatrixHistoryIntent<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<runtime::MatrixObservation, String>> + Send + 'a>> {
        Box::pin(async move {
            let Some(endpoint) = &self.matrix_history else {
                return Ok(runtime::MatrixObservation::NotConfigured);
            };
            self.issue_matrix_history(endpoint, intent)
                .await
                .map_err(|err| err.to_string())
        })
    }

    fn context_compaction(&self) -> Option<&dyn crate::session::ContextCompaction> {
        self.fenced_compaction.then_some(self)
    }

    fn begin_turn(&self, resuming: bool) -> Result<(), String> {
        if self.fenced.is_some() && (resuming || self.fenced_admitted.swap(true, Ordering::AcqRel))
        {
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
        use crate::extension::projection::ContextSource;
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

    fn prepare_call<'a>(
        &'a self,
        call: runtime::CallPreparation<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            if let Some(fenced) = &self.fenced {
                return Box::pin(self.fenced_prepare(fenced, call))
                    .await
                    .map_err(|err| err.to_string());
            }
            self.input_dispatch(
                call.observation.model_sequence,
                call.messages,
                call.baseline,
            )
            .await?;
            self.observe_call(call.observation).await
        })
    }

    fn fresh_call_context<'a>(
        &'a self,
        messages: &'a [runtime::RuntimeMessage],
        sources: &'a [crate::extension::projection::ContextSource],
    ) -> Pin<Box<dyn Future<Output = Result<Option<runtime::CallContext>, String>> + Send + 'a>>
    {
        Box::pin(async move {
            match &self.fenced {
                Some(fenced) => Box::pin(self.fresh_pinned_context(fenced, messages, sources))
                    .await
                    .map_err(|err| err.to_string()),
                None => Ok(None),
            }
        })
    }

    fn begin_tool_execution<'a>(
        &'a self,
        model_sequence: u64,
        call_index: usize,
        name: &'a str,
        args: &'a serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            if let Some(fenced) = &self.fenced {
                if self.path.is_some() {
                    return self
                        .require_fenced_active(fenced)
                        .await
                        .map_err(|err| err.to_string());
                }
                Box::pin(self.begin_pinned_tool(fenced, model_sequence, call_index, name, args))
                    .await
                    .map_err(|err| err.to_string())?;
            }
            Ok(())
        })
    }

    fn can_suspend_job_wait(&self) -> bool {
        self.can_suspend
    }

    fn input_boundary<'a>(
        &'a self,
        model_sequence: u64,
        closing: bool,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<runtime::RuntimeMessage>, String>> + Send + 'a>>
    {
        Box::pin(async move {
            if self.fenced.is_some() {
                return Ok(Vec::new()); // no steering or job activity on this fixture
            }
            let session = self.write_session().await?;
            let mut messages: Vec<runtime::RuntimeMessage> = steering::input_boundary(
                session.database(),
                &self.attempt.attempt_id,
                model_sequence,
                closing,
            )
            .await
            .map(|texts| {
                texts
                    .into_iter()
                    .map(runtime::RuntimeMessage::User)
                    .collect()
            })
            .map_err(|error| format!("runtime persistence failed: job input boundary: {error}"))?;
            // Parallel-execution notices join at the same safe boundary;
            // a closing boundary never demands another model call for them.
            if let Some(branch) = &self.identity.execution_id {
                if let Some(yielded) = execution::observe(session.database(), branch)
                    .await
                    .map_err(|error| format!("execution observation failed: {error}"))?
                {
                    return Err(execution_yield_error(&yielded));
                }
                messages.extend(
                    execution::take_notices(session.database(), branch, closing)
                        .await
                        .map_err(|error| format!("execution notice delivery failed: {error}"))?
                        .into_iter()
                        .map(runtime::RuntimeMessage::User),
                );
            }
            Ok(messages)
        })
    }

    fn input_dispatch<'a>(
        &'a self,
        model_sequence: u64,
        messages: &'a [runtime::RuntimeMessage],
        baseline: &'a [runtime::RuntimeMessage],
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let inputs = {
                let session = self.write_session().await?;
                steering::dispatch_inputs(
                    session.database(),
                    &self.attempt.attempt_id,
                    model_sequence,
                    messages,
                    baseline,
                )
                .await
                .map_err(|e| format!("steering dispatch refused: {e}"))?
            };
            if !inputs.is_empty() {
                self.record(runtime::RuntimeRecord::Steering {
                    model_sequence,
                    inputs,
                })
                .await?;
            }
            Ok(())
        })
    }

    fn record<'a>(
        &'a self,
        message: runtime::RuntimeRecord,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            if let Some(fenced) = &self.fenced {
                return Box::pin(self.fenced_record(fenced, message))
                    .await
                    .map_err(|err| err.to_string());
            }
            #[cfg(test)]
            if let Some(counter) = &self.fail_after {
                let mut remaining = counter.lock().unwrap();
                if let Some(value) = remaining.as_mut() {
                    if *value == 0 {
                        return Err("injected transcript failure".to_string());
                    }
                    *value -= 1;
                }
            }
            if let runtime::RuntimeRecord::ModelResponse { model_sequence, .. } = &message {
                let session = self.write_session().await?;
                steering::input_call_observed(
                    session.database(),
                    &self.attempt.attempt_id,
                    *model_sequence,
                )
                .await
                .map_err(|error| format!("job input receipt: {error}"))?;
            }
            let explicit_send = matches!(
                &message,
                runtime::RuntimeRecord::ToolResult {
                    name,
                    outcome,
                    ..
                } if name == "matrix__send" && outcome.is_success()
            );
            let sequence = self.sequence.fetch_add(1, Ordering::SeqCst) as u64;
            let record = transcript_record(
                self.attempt.request_id.clone(),
                self.attempt.attempt_id.clone(),
                self.identity.clone(),
                sequence,
                message,
            );
            if matches!(
                record.message,
                TurnTranscriptMessage::ModelResponse { terminal: true, .. }
                    | TurnTranscriptMessage::Cancelled
            ) {
                // Usage is observable before response hooks or reply preflight
                // finish. No final Message, completion or outbox is published.
                self.write_session()
                    .await?
                    .append_turn_transcript_for_branch(
                        record.clone(),
                        Vec::new(),
                        self.identity.execution_id.as_deref(),
                    )
                    .await
                    .map_err(|error| format!("failed to persist terminal telemetry: {error}"))?;
                *self.terminal.lock().unwrap() = Some(record);
                return Ok(());
            }
            let display_entries = display_entries_for_record(&self.identity.agent, &record);
            self.write_session()
                .await?
                .append_turn_transcript_for_branch(
                    record,
                    display_entries,
                    self.identity.execution_id.as_deref(),
                )
                .await
                .map_err(|error| format!("failed to persist runtime transcript: {error}"))?;
            if explicit_send {
                self.explicit_bridge_send.store(true, Ordering::Release);
            }
            Ok(())
        })
    }

    fn observe_call<'a>(
        &'a self,
        call: usage::CallObservation,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            if let Some(fenced) = &self.fenced {
                return self
                    .fenced_observe(fenced, call)
                    .await
                    .map_err(|err| err.to_string());
            }
            let session = self.write_session().await?;
            usage::persist_call(
                session.database(),
                &self.attempt.attempt_id,
                self.identity.execution_id.as_deref(),
                &self.identity.agent,
                call,
            )
            .await
        })
    }

    fn checkpoint_job_wait<'a>(
        &'a self,
        wait: runtime::JobWaitIntent,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            if self.fenced.is_some() {
                return Err("fenced turn cannot checkpoint a job wait".into());
            }
            let Some(snapshot) = self.context_snapshot.clone() else {
                return Err("turn context has no recorded snapshot".into());
            };
            let checkpoint = wait_resume::JobWaitCheckpoint::new(
                self.attempt.request_id.clone(),
                self.attempt.attempt_id.clone(),
                self.identity.agent.clone(),
                snapshot,
                wait,
            );
            let session = self.write_session().await?;
            session
                .record_job_wait_checkpoint(&checkpoint)
                .await
                .map_err(|error| format!("failed to persist job wait checkpoint: {error}"))?;
            if self.can_suspend {
                // The tool will not enter until readmission. Keep the same
                // bounded monitor activity that a resident wait records.
                session
                    .start_job_wait(
                        &self.attempt.request_id,
                        &format!(
                            "{}:{}:{}",
                            checkpoint.model_sequence, checkpoint.call_index, checkpoint.call_id
                        ),
                        &checkpoint.child_session_db_id,
                        checkpoint.deadline,
                    )
                    .await
                    .map_err(|error| format!("failed to record entered job wait: {error}"))?;
            }
            Ok(())
        })
    }

    fn finish_job_wait<'a>(
        &'a self,
        model_sequence: u64,
        call_index: usize,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            self.write_session()
                .await?
                .finish_job_wait_checkpoint(&self.attempt.attempt_id, model_sequence, call_index)
                .await
                .map_err(|error| format!("failed to retire job wait checkpoint: {error}"))
        })
    }
}

pub(crate) const EXECUTION_YIELDED: &str = "execution yielded to an earlier branch";

fn execution_yield_error(yielded: &execution::ExecutionYield) -> String {
    format!(
        "{EXECUTION_YIELDED}: {} (entry {})",
        yielded.earlier_execution, yielded.earlier_entry
    )
}

pub(crate) fn transcript_record(
    request_id: TurnRequestId,
    attempt_id: String,
    identity: TurnCallIdentity,
    sequence: u64,
    message: runtime::RuntimeRecord,
) -> TurnTranscriptRecord {
    use TurnTranscriptMessage as T;
    use runtime::RuntimeRecord as R;
    let message = match message {
        R::Steering {
            model_sequence,
            inputs,
        } => T::Steering {
            model_sequence,
            inputs,
        },
        R::Cancelled => T::Cancelled,
        R::ModelResponse {
            model_sequence,
            content,
            tool_calls,
            provider_extra,
            metadata,
            terminal,
        } => T::ModelResponse {
            model_sequence,
            content,
            tool_calls,
            provider_extra,
            metadata,
            terminal,
        },
        R::ToolResult {
            model_sequence,
            call_index,
            call_id,
            name,
            output,
            outcome,
        } => T::ToolResult {
            model_sequence,
            call_index,
            call_id,
            name,
            output,
            outcome,
        },
    };
    TurnTranscriptRecord {
        request_id,
        attempt_id,
        sequence,
        timestamp: Utc::now(),
        identity: Some(identity),
        message,
    }
}

pub(crate) fn display_entries_for_record(
    agent_name: &str,
    record: &TurnTranscriptRecord,
) -> Vec<SessionEntry> {
    match &record.message {
        TurnTranscriptMessage::Cancelled
        | TurnTranscriptMessage::Unknown { .. }
        | TurnTranscriptMessage::ToolResult {
            outcome: runtime::ToolResultOutcome::Unknown { .. },
            ..
        } => Vec::new(),
        TurnTranscriptMessage::Steering { inputs, .. } => inputs
            .iter()
            .map(|input| SessionEntry {
                sender: "user".into(),
                content: input.text.clone(),
                timestamp: record.timestamp,
                entry_type: EntryType::TurnContext,
                metadata: None,
                routing: None,
            })
            .collect(),
        TurnTranscriptMessage::ModelResponse {
            content,
            tool_calls,
            ..
        } => content
            .iter()
            .filter(|t| !t.is_empty())
            .map(|text| SessionEntry {
                sender: agent_name.into(),
                content: text.clone(),
                timestamp: record.timestamp,
                entry_type: EntryType::TurnContext,
                metadata: None,
                routing: None,
            })
            .chain(tool_calls.iter().map(|call| SessionEntry {
                sender: agent_name.to_string(),
                content: format!("{}({})", call.name, call.arguments),
                timestamp: record.timestamp,
                entry_type: EntryType::ToolCall,
                metadata: None,
                routing: None,
            }))
            .collect(),
        TurnTranscriptMessage::ToolResult {
            name,
            output,
            outcome,
            ..
        } => {
            let output = if !outcome.is_success() {
                format!("{name}: ERROR: {output}")
            } else {
                let truncated = crate::util::truncate_chars(output, 500);
                let suffix = if truncated.len() < output.len() {
                    "…"
                } else {
                    ""
                };
                format!("{name}: {truncated}{suffix}")
            };
            vec![SessionEntry {
                sender: agent_name.to_string(),
                content: output,
                timestamp: record.timestamp,
                entry_type: EntryType::ToolResult,
                metadata: None,
                routing: None,
            }]
        }
    }
}
