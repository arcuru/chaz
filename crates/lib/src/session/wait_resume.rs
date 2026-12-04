//! Restart continuation for one checkpointed `job_wait`.
//!
//! Before a turn observes an Agent job, the runtime records exactly which
//! call is waiting on which child, and until when. After an executor restart
//! that attempt is otherwise `Interrupted` and held for explicit retry. Only
//! when its newest checkpoint is the pending end of a strictly paired
//! transcript may the executor resume it: the same attempt observes the same
//! child until the original absolute deadline, and no earlier model response
//! or tool call runs again. Every other interrupted attempt stays held.

use super::{Session, TurnRequestId, TurnTranscriptMessage, TurnTranscriptRecord};
use crate::runtime::{JobWaitIntent, RuntimeMessage, RuntimeResume, ToolResultOutcome};
use crate::schedule_state::ScheduleReference;
use chrono::{DateTime, Utc};
use eidetica::Snapshot;
use eidetica::store::Table;
use serde::{Deserialize, Serialize};

pub(crate) const JOB_WAIT_CHECKPOINTS_STORE: &str = "job_wait_checkpoints";
pub(crate) const JOB_WAIT_CHECKPOINT_VERSION: u32 = 1;

/// Durable record of one pending `job_wait` call in a parent session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JobWaitCheckpoint {
    /// Readers hold, never resume, a version they do not know.
    pub version: u32,
    pub request_id: TurnRequestId,
    pub attempt_id: String,
    pub agent_name: String,
    pub model_sequence: u64,
    pub call_index: usize,
    pub call_id: String,
    /// The call's arguments after approval and `tool_call` hooks.
    pub arguments: String,
    pub child_session_db_id: String,
    /// Session state the turn's context was assembled from.
    pub context_snapshot: Snapshot,
    pub checkpointed_at: DateTime<Utc>,
    /// Absolute observation deadline; downtime counts against it.
    pub deadline: DateTime<Utc>,
    pub policy_timeout_seconds: u64,
    /// Set durably before result hooks run. The receipt is retained, but an
    /// unfinished result after this boundary is held for explicit retry.
    pub observation_finished: bool,
}

impl JobWaitCheckpoint {
    pub(crate) fn new(
        request_id: TurnRequestId,
        attempt_id: String,
        agent_name: String,
        context_snapshot: Snapshot,
        wait: JobWaitIntent,
    ) -> Self {
        Self {
            version: JOB_WAIT_CHECKPOINT_VERSION,
            request_id,
            attempt_id,
            agent_name,
            model_sequence: wait.model_sequence,
            call_index: wait.call_index,
            call_id: wait.call_id,
            arguments: wait.arguments,
            child_session_db_id: wait.child_session_db_id,
            context_snapshot,
            checkpointed_at: wait.checkpointed_at,
            deadline: wait.deadline,
            policy_timeout_seconds: wait.policy_timeout_seconds,
            observation_finished: false,
        }
    }

    /// Stable row key: rewriting the same call cannot add a second row.
    pub(crate) fn key(&self) -> String {
        format!(
            "{}:{:020}:{:010}",
            self.attempt_id, self.model_sequence, self.call_index
        )
    }

    pub(crate) fn policy_deadline(&self) -> Option<DateTime<Utc>> {
        let seconds = i64::try_from(self.policy_timeout_seconds).ok()?;
        self.checkpointed_at
            .checked_add_signed(chrono::Duration::try_seconds(seconds)?)
    }
}

/// A validated continuation: the checkpoint, the reconstructed runtime
/// state, and the next transcript sequence for the same attempt.
#[derive(Clone, Debug)]
pub struct ResumableWait {
    pub checkpoint: JobWaitCheckpoint,
    pub runtime: RuntimeResume,
    pub next_sequence: u64,
    pub(crate) scheduled: Vec<(u64, ScheduleReference)>,
}

impl Session {
    pub(crate) async fn record_job_wait_checkpoint(
        &self,
        checkpoint: &JobWaitCheckpoint,
    ) -> anyhow::Result<()> {
        let txn = self.database().new_transaction().await?;
        txn.get_store::<Table<JobWaitCheckpoint>>(JOB_WAIT_CHECKPOINTS_STORE)
            .await?
            .set(checkpoint.key(), checkpoint.clone())
            .await?;
        txn.commit().await?;
        Ok(())
    }

    pub(crate) async fn finish_job_wait_checkpoint(
        &self,
        attempt_id: &str,
        model_sequence: u64,
        call_index: usize,
    ) -> anyhow::Result<()> {
        let txn = self.database().new_transaction().await?;
        let store = txn
            .get_store::<Table<JobWaitCheckpoint>>(JOB_WAIT_CHECKPOINTS_STORE)
            .await?;
        let rows = store
            .search(|checkpoint| {
                checkpoint.attempt_id == attempt_id
                    && checkpoint.model_sequence == model_sequence
                    && checkpoint.call_index == call_index
                    && !checkpoint.observation_finished
            })
            .await?;
        if !rows.is_empty() {
            for (key, mut checkpoint) in rows {
                checkpoint.observation_finished = true;
                store.set(key, checkpoint).await?;
            }
            txn.commit().await?;
        }
        Ok(())
    }

    /// The newest checkpoint for an attempt. An earlier wait in the same
    /// attempt already has its result, so only the newest can be pending.
    pub(crate) async fn latest_job_wait_checkpoint(
        &self,
        attempt_id: &str,
    ) -> anyhow::Result<Option<JobWaitCheckpoint>> {
        Self::latest_job_wait_checkpoint_in(self.database(), attempt_id).await
    }

    pub(crate) async fn latest_job_wait_checkpoint_in(
        database: &eidetica::Database,
        attempt_id: &str,
    ) -> anyhow::Result<Option<JobWaitCheckpoint>> {
        let txn = database.new_transaction().await?;
        Ok(txn
            .get_store::<Table<JobWaitCheckpoint>>(JOB_WAIT_CHECKPOINTS_STORE)
            .await?
            .search(|checkpoint| checkpoint.attempt_id == attempt_id)
            .await?
            .into_iter()
            .map(|(_, checkpoint)| checkpoint)
            .max_by_key(|checkpoint| (checkpoint.model_sequence, checkpoint.call_index)))
    }

    /// Validate that the checkpoint's attempt has exactly that wait pending
    /// for `request_id`. `Ok(Err(reason))` means the attempt stays held.
    pub(crate) async fn resumable_job_wait(
        &self,
        request_id: &TurnRequestId,
        checkpoint: JobWaitCheckpoint,
    ) -> anyhow::Result<Result<ResumableWait, &'static str>> {
        if &checkpoint.request_id != request_id {
            return Ok(Err("checkpoint belongs to another request"));
        }
        let txn = self.database().new_transaction().await?;
        let records = self
            .turn_transcript_in(&txn, &checkpoint.attempt_id)
            .await?;
        let mut scheduled = Vec::new();
        let (runtime, next_sequence) =
            match plan_job_wait(&checkpoint, &records, Some(&mut scheduled)) {
                Ok(plan) => plan,
                Err(reason) => return Ok(Err(reason)),
            };
        let rows = Self::scheduled_bindings_in(&txn, &checkpoint.attempt_id).await?;
        // Both directions: a missing marker or receipt cannot silently turn a
        // private continuation into an ordinary one. Bound-but-not-dispatched
        // input remains eligible at the next boundary, not in restored context.
        let mut included = 0;
        for row in rows {
            use super::scheduled::ScheduledInputState::*;
            if row.request_id != *request_id {
                return Ok(Err("scheduled receipt names another request"));
            }
            match row.state {
                Bound => {}
                Included(sequence) if scheduled.contains(&(sequence, row.reference)) => {
                    included += 1
                }
                _ => return Ok(Err("scheduled wait receipt differs")),
            }
        }
        if included != scheduled.len() {
            return Ok(Err("scheduled wait receipt missing"));
        }
        Ok(Ok(ResumableWait {
            checkpoint,
            runtime,
            next_sequence,
            scheduled,
        }))
    }

    /// Whether any attempt without a completion has a wait checkpoint, so
    /// a newly watched session needs an initial reconciliation.
    pub(crate) async fn has_job_wait_checkpoint_for(
        database: &eidetica::Database,
        attempt_ids: &std::collections::HashSet<String>,
    ) -> anyhow::Result<bool> {
        if attempt_ids.is_empty() {
            return Ok(false);
        }
        Self::has_job_wait_checkpoint_in(&database.new_transaction().await?, attempt_ids).await
    }

    pub(super) async fn has_job_wait_checkpoint_in(
        txn: &eidetica::Transaction,
        attempt_ids: &std::collections::HashSet<String>,
    ) -> anyhow::Result<bool> {
        if attempt_ids.is_empty() {
            return Ok(false);
        }
        Ok(!txn
            .get_store::<Table<JobWaitCheckpoint>>(JOB_WAIT_CHECKPOINTS_STORE)
            .await?
            .search(|checkpoint| attempt_ids.contains(&checkpoint.attempt_id))
            .await?
            .is_empty())
    }
}

/// Rebuild the attempt's runtime state from its paired transcript, ending at
/// the checkpointed wait. Any gap, mismatch, completed or advanced turn,
/// unknown record, or wait that is not the last call of its batch refuses.
#[cfg(test)]
pub(crate) fn plan_job_wait_resume(
    checkpoint: &JobWaitCheckpoint,
    records: &[TurnTranscriptRecord],
) -> Result<(RuntimeResume, u64), &'static str> {
    plan_job_wait(checkpoint, records, None)
}

fn plan_job_wait(
    checkpoint: &JobWaitCheckpoint,
    records: &[TurnTranscriptRecord],
    scheduled: Option<&mut Vec<(u64, ScheduleReference)>>,
) -> Result<(RuntimeResume, u64), &'static str> {
    if checkpoint.version != JOB_WAIT_CHECKPOINT_VERSION {
        return Err("unknown checkpoint version");
    }
    if checkpoint.observation_finished {
        return Err("wait observation finished before interruption");
    }
    let window = checkpoint.deadline - checkpoint.checkpointed_at;
    if window <= chrono::Duration::zero() || window > chrono::Duration::seconds(240) {
        return Err("checkpoint deadline is outside the job_wait bound");
    }
    if checkpoint.policy_timeout_seconds == 0 {
        return Err("checkpoint has no policy timeout");
    }
    let policy_deadline = checkpoint
        .policy_deadline()
        .ok_or("checkpoint policy deadline overflows")?;
    let arguments: serde_json::Value =
        serde_json::from_str(&checkpoint.arguments).map_err(|_| "checkpoint arguments")?;
    match crate::tools::jobs::job_wait_arguments(&arguments) {
        Ok((child, _)) if child == checkpoint.child_session_db_id => {}
        _ => return Err("checkpoint arguments do not name its child"),
    }
    plan_exact_wait(
        ExactWait {
            request_id: &checkpoint.request_id,
            attempt_id: &checkpoint.attempt_id,
            model_sequence: checkpoint.model_sequence,
            call_index: checkpoint.call_index,
            call_id: &checkpoint.call_id,
            tool: crate::runtime::JOB_WAIT_TOOL,
            arguments: &checkpoint.arguments,
            checkpointed_at: checkpoint.checkpointed_at,
            deadline: checkpoint.deadline,
            policy_deadline,
            policy_timeout_seconds: checkpoint.policy_timeout_seconds,
        },
        records,
        scheduled,
    )
}

/// The shared, observation-only transcript pairing; each carrier validates
/// its own authority, operation, deadline and checkpoint before calling it.
pub(super) struct ExactWait<'a> {
    pub request_id: &'a TurnRequestId,
    pub attempt_id: &'a str,
    pub model_sequence: u64,
    pub call_index: usize,
    pub call_id: &'a str,
    pub tool: &'a str,
    pub arguments: &'a str,
    pub checkpointed_at: DateTime<Utc>,
    pub deadline: DateTime<Utc>,
    pub policy_deadline: DateTime<Utc>,
    pub policy_timeout_seconds: u64,
}

pub(super) fn plan_exact_wait(
    checkpoint: ExactWait<'_>,
    records: &[TurnTranscriptRecord],
    mut scheduled: Option<&mut Vec<(u64, ScheduleReference)>>,
) -> Result<(RuntimeResume, u64), &'static str> {
    let mut sorted = records.to_vec();
    sorted.sort_by_key(|record| record.sequence);
    for (expected, record) in sorted.iter().enumerate() {
        if record.sequence != expected as u64
            || record.attempt_id != checkpoint.attempt_id
            || &record.request_id != checkpoint.request_id
        {
            return Err("transcript is not one contiguous attempt");
        }
    }

    let mut messages = Vec::new();
    let mut message_sequences = Vec::new();
    let mut input_ids = std::collections::HashSet::new();
    let mut steering_pending = false;
    let mut scheduled_pending = false;
    let mut delivery_ids = std::collections::HashSet::new();
    let mut metadata = Vec::new();
    let mut matrix_send_queued = false;
    let mut rate_limited_calls = Vec::new();
    let mut records = sorted.iter().peekable();
    let mut model_sequence = 0;
    let pending_call = loop {
        let Some(record) = records.next() else {
            return Err("transcript ends before the checkpointed call");
        };
        if let TurnTranscriptMessage::Steering {
            model_sequence: sequence,
            inputs,
        } = &record.message
        {
            if steering_pending
                || scheduled_pending
                || *sequence != model_sequence
                || !super::steering::validate_boundary(
                    inputs,
                    checkpoint.attempt_id,
                    &mut input_ids,
                )
            {
                return Err("steering boundary does not match the attempt/call");
            }
            steering_pending = true;
            messages.extend(inputs.iter().map(|r| RuntimeMessage::User(r.text.clone())));
            message_sequences.extend(std::iter::repeat_n(*sequence, inputs.len()));
            continue;
        }
        if let TurnTranscriptMessage::ScheduledInput {
            model_sequence: sequence,
            references,
        } = &record.message
        {
            let Some(scheduled) = scheduled.as_deref_mut() else {
                return Err("private scheduled input is not supported by this wait carrier");
            };
            if scheduled_pending
                || *sequence != model_sequence
                || references.is_empty()
                || references.iter().any(|reference| {
                    reference.validate().is_err()
                        || !delivery_ids.insert(reference.delivery_id.clone())
                })
            {
                return Err("scheduled boundary does not match the attempt/call");
            }
            scheduled_pending = true;
            scheduled.extend(
                references
                    .iter()
                    .cloned()
                    .map(|reference| (*sequence, reference)),
            );
            continue;
        }
        let TurnTranscriptMessage::ModelResponse {
            model_sequence: sequence,
            content,
            tool_calls,
            provider_extra,
            metadata: response_metadata,
            terminal,
        } = &record.message
        else {
            return Err("expected a model response");
        };
        if *sequence != model_sequence || *terminal {
            return Err("model response is out of order, terminal, or has no calls");
        }
        if *sequence > checkpoint.model_sequence {
            return Err("transcript advanced past the checkpoint");
        }
        steering_pending = false;
        scheduled_pending = false;
        if tool_calls.is_empty() {
            if *sequence >= checkpoint.model_sequence {
                return Err("checkpointed response has no calls");
            }
            if content.as_ref().is_some_and(|text| !text.is_empty()) || !provider_extra.is_empty() {
                messages.push(RuntimeMessage::assistant(
                    content.clone().unwrap_or_default(),
                    provider_extra.clone(),
                ));
                message_sequences.push(*sequence);
            }
            metadata.extend(response_metadata.clone());
            model_sequence += 1;
            continue;
        }
        let pending = *sequence == checkpoint.model_sequence;
        if pending
            && (checkpoint.call_index.checked_add(1) != Some(tool_calls.len())
                || tool_calls[checkpoint.call_index].id != checkpoint.call_id
                || tool_calls[checkpoint.call_index].name != checkpoint.tool)
        {
            return Err("checkpointed call is not the final wait of its batch");
        }
        metadata.extend(response_metadata.clone());
        message_sequences.push(*sequence);
        messages.push(RuntimeMessage::AssistantToolCalls {
            exchange_id: None,
            content: content.clone(),
            tool_calls: tool_calls.clone(),
            provider_extra: provider_extra.clone(),
        });
        let settled = if pending {
            checkpoint.call_index
        } else {
            tool_calls.len()
        };
        for (call_index, call) in tool_calls.iter().take(settled).enumerate() {
            let Some(result) = records.next() else {
                return Err("tool call has no recorded result");
            };
            let TurnTranscriptMessage::ToolResult {
                model_sequence: result_sequence,
                call_index: index,
                call_id,
                name,
                output,
                outcome,
            } = &result.message
            else {
                return Err("expected a tool result");
            };
            if *result_sequence != *sequence
                || *index != call_index
                || call_id != &call.id
                || name != &call.name
            {
                return Err("tool result is not paired with its call");
            }
            // The exact content the live runtime appended for this outcome.
            let content = match outcome {
                ToolResultOutcome::Unknown { .. } => return Err("unknown tool outcome"),
                ToolResultOutcome::Denied | ToolResultOutcome::ApprovalTimedOut => output.clone(),
                ToolResultOutcome::Success if name == crate::tool::NO_REPLY_TOOL => output.clone(),
                _ => crate::runtime::wrap_tool_output(name, output),
            };
            if !matches!(
                outcome,
                ToolResultOutcome::RateLimited | ToolResultOutcome::Unavailable
            ) {
                rate_limited_calls.push((name.clone(), result.timestamp));
            }
            matrix_send_queued |= name == "matrix__send" && *outcome == ToolResultOutcome::Success;
            message_sequences.push(*sequence);
            messages.push(RuntimeMessage::ToolResult {
                call_id: call.id.clone(),
                content,
            });
        }
        if pending {
            break tool_calls[checkpoint.call_index].clone();
        }
        model_sequence += 1;
    };
    if records.next().is_some() {
        return Err("checkpointed wait already has a result");
    }
    rate_limited_calls.push((pending_call.name.clone(), checkpoint.checkpointed_at));
    Ok((
        RuntimeResume {
            prior_messages: messages,
            prior_model_sequences: message_sequences,
            model_sequence: checkpoint.model_sequence,
            call_index: checkpoint.call_index,
            call: crate::runtime::ToolCallRequest {
                arguments: checkpoint.arguments.to_owned(),
                ..pending_call
            },
            deadline: checkpoint.deadline,
            policy_deadline: checkpoint.policy_deadline,
            policy_timeout_seconds: checkpoint.policy_timeout_seconds,
            metadata,
            matrix_send_queued,
            rate_limited_calls,
        },
        sorted.len() as u64,
    ))
}

#[cfg(test)]
#[path = "wait_resume_tests.rs"]
mod tests;
