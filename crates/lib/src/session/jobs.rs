//! Durable Agent job state and attempt tracking.

pub(crate) mod input;
use super::SessionRegistry;
use crate::grants::Grants;
use crate::role_db::RolePin;
use eidetica::Transaction;
use eidetica::crdt::{Doc, doc::Value};
use eidetica::entry::ID;
use eidetica::store::DocStore;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PinnedTargetKind {
    Direct,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DirectPin {
    pub agent_id: String,
    #[serde(deserialize_with = "deserialize_object")]
    pub role: RolePin,
    pub target_kind: PinnedTargetKind,
}

impl DirectPin {
    pub(crate) fn new(agent_id: String, role: RolePin) -> Self {
        Self {
            agent_id,
            role,
            target_kind: PinnedTargetKind::Direct,
        }
    }

    pub(super) fn validate_target(&self, target: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            !target.trim().is_empty() && ID::parse(target.trim()).is_err(),
            "a direct pin requires a named Agent target"
        );
        anyhow::ensure!(
            ID::parse(&self.agent_id)
                .is_ok_and(|id| !id.is_empty() && id.to_string() == self.agent_id),
            "invalid pinned Agent ID"
        );
        Ok(())
    }
}

// Struct derives also accept positional arrays; persisted job records are objects.
pub(super) fn decode_object<T: DeserializeOwned>(json: &str) -> anyhow::Result<T> {
    anyhow::ensure!(json.trim_start().starts_with('{'), "expected a JSON object");
    // Don't echo parser diagnostics: untrusted field names can contain arbitrary text.
    serde_json::from_str(json).map_err(|_| anyhow::anyhow!("malformed JSON job record"))
}

fn deserialize_object<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: DeserializeOwned,
{
    let raw = Box::<RawValue>::deserialize(deserializer)?;
    decode_object(raw.get()).map_err(serde::de::Error::custom)
}

pub(super) fn deserialize_present_pin<'de, D>(
    deserializer: D,
) -> Result<Option<DirectPin>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_object(deserializer).map(Some)
}

/// Trusted-local broad-scope only. Workspace and private jobs are not admitted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StagedAgentDefinition {
    pub target: String,
    pub task: String,
    pub executor_pubkey: String,
    pub call_depth: usize,
    pub max_call_depth: usize,
    /// Concrete tool names, captured before any turn can run (not glob patterns).
    pub allowed_tools: Vec<String>,
    // Snapshot of the parent effective grant for each pinned tool name.
    // Target policy may narrow this, never replace or widen it.
    pub tool_ceilings: BTreeMap<String, Grants>,
    pub capability_ceiling: Grants,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AcceptedAgentJob {
    pub parent_id: String,
    #[serde(deserialize_with = "deserialize_object")]
    pub definition: StagedAgentDefinition,
    pub directive_id: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present_pin"
    )]
    pub pin: Option<DirectPin>,
}

impl AcceptedAgentJob {
    /// Stage acceptance in the caller's transaction; do not commit it here.
    pub(crate) async fn write(&self, txn: &Transaction) -> anyhow::Result<()> {
        let version = if self.pin.is_some() { "v2" } else { "v1" };
        let json = serde_json::to_string(self)?;
        // Validate the bound record even when a caller constructed the pin directly.
        if self.pin.is_some() {
            Self::decode(&json, true)?;
        }
        let store = txn.get_store::<DocStore>(ACCEPTANCE).await?;
        let doc = store.get_all().await?;
        anyhow::ensure!(
            doc.is_empty() || (doc.len() == 1 && doc.get(version).is_some()),
            "cannot change job acceptance wire version"
        );
        store.set_string(version, json).await?;
        Ok(())
    }

    fn decode(json: &str, bound: bool) -> anyhow::Result<Self> {
        let job: Self = decode_object(json)?;
        anyhow::ensure!(
            job.pin.is_some() == bound,
            "job acceptance pin/version mismatch"
        );
        if let Some(pin) = &job.pin {
            pin.validate_target(&job.definition.target)?;
        }
        Ok(job)
    }

    /// True when the child's pinned tool ceiling includes `job_reply`,
    /// reflecting the direct parent's tool scope without adding grants.
    pub(crate) fn parent_can_reply(&self) -> bool {
        self.definition.tool_ceilings.contains_key("job_reply")
    }
}

const ACCEPTANCE: &str = "job_acceptance";

pub(crate) async fn read_accepted_job_in_txn(
    txn: &Transaction,
) -> anyhow::Result<Option<AcceptedAgentJob>> {
    let store = txn.get_store::<DocStore>(ACCEPTANCE).await?;
    let doc = store.get_all().await?;
    if doc.is_empty() {
        return Ok(None);
    }
    anyhow::ensure!(doc.len() == 1, "expected exactly one job acceptance record");
    match (doc.get("v1"), doc.get("v2")) {
        (Some(Value::Text(json)), None) => Ok(Some(AcceptedAgentJob::decode(json, false)?)),
        (None, Some(Value::Text(json))) => Ok(Some(AcceptedAgentJob::decode(json, true)?)),
        _ => anyhow::bail!("unsupported job acceptance record"),
    }
}

pub(crate) async fn read_accepted_job(
    db: &eidetica::Database,
) -> anyhow::Result<Option<AcceptedAgentJob>> {
    let txn = db.new_transaction().await?;
    read_accepted_job_in_txn(&txn).await
}

/// Prevent ordinary runtime registration for any job-marked DB, including
/// obsolete staged rows that have no submitter-owned acceptance path.
pub async fn is_job_session(db: &eidetica::Database) -> bool {
    crate::db_kind::read_marker(db)
        .await
        .is_some_and(|(kind, name)| {
            kind == crate::db_kind::KIND_SESSION && name.starts_with("job-stage:")
        })
}

/// A typed result, committed with the matching turn completion rather than
/// inferred from whichever chat entry happens to be last.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobTerminal {
    Success { text: Option<String> },
    Failure { message: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobResult {
    pub attempt_id: String,
    pub terminal: JobTerminal,
    /// The execution branch which delivered this receipt; absent on
    /// historical receipts written before execution branches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobState {
    Pending,
    Rejected {
        message: String,
    },
    Queued,
    NeedsInput {
        question_id: String,
        question: String,
    },
    Running {
        attempt_id: String,
    },
    StartedUnknown {
        attempt_id: String,
        activity_recent: bool,
    },
    Interrupted {
        attempt_id: String,
    },
    Succeeded {
        text: Option<String>,
    },
    Failed {
        message: String,
    },
}

impl JobState {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Succeeded { .. } | Self::Failed { .. } | Self::Rejected { .. }
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct JobStatus {
    pub session_db_id: String,
    pub state: JobState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_error: Option<&'static str>,
}

const JOB_REJECTION: &str = "job_rejection";

pub(crate) async fn read_job_rejection(db: &eidetica::Database) -> anyhow::Result<Option<String>> {
    let txn = db.new_transaction().await?;
    let doc = txn
        .get_store::<DocStore>(JOB_REJECTION)
        .await?
        .get_all()
        .await?;
    doc.get("v1")
        .map(|v| v.try_into().map_err(Into::into))
        .transpose()
}

pub(crate) async fn reject_job(db: &eidetica::Database, message: &str) -> anyhow::Result<()> {
    let txn = db.new_transaction().await?;
    txn.get_store::<DocStore>(JOB_REJECTION)
        .await?
        .set_string("v1", message)
        .await?;
    txn.commit().await?;
    Ok(())
}

const JOB_RESULT: &str = "job_result";

pub(crate) async fn read_job_result(db: &eidetica::Database) -> anyhow::Result<Option<JobResult>> {
    let txn = db.new_transaction().await?;
    read_job_result_in_txn(&txn).await
}

/// The typed terminal a job final entry settles to, if it is one.
pub(crate) fn job_terminal_for(final_entry: Option<&super::SessionEntry>) -> Option<JobTerminal> {
    match final_entry {
        Some(entry) if entry.entry_type == super::EntryType::Message => {
            Some(JobTerminal::Success {
                text: Some(entry.content.clone()),
            })
        }
        Some(entry) if entry.entry_type == super::EntryType::Error => Some(JobTerminal::Failure {
            message: entry.content.clone(),
        }),
        None => Some(JobTerminal::Success { text: None }),
        Some(_) => None,
    }
}

pub(crate) async fn read_job_result_in_txn(
    txn: &eidetica::transaction::Transaction,
) -> anyhow::Result<Option<JobResult>> {
    let doc = txn
        .get_store::<DocStore>(JOB_RESULT)
        .await?
        .get_all()
        .await?;
    match doc.get("v1") {
        None if doc.is_empty() => Ok(None),
        None => anyhow::bail!("unsupported job result record"),
        Some(Value::Text(json)) => Ok(Some(serde_json::from_str(json)?)),
        Some(Value::Doc(record)) => {
            anyhow::ensure!(
                record.is_atomic() && record.len() == 3,
                "malformed native job result"
            );
            let Some(Value::Text(attempt_id)) = record.get("attempt_id") else {
                anyhow::bail!("malformed native job result: invalid attempt_id");
            };
            let execution_id = match record.get("execution_id") {
                Some(Value::Text(id)) => Some(id.clone()),
                Some(Value::Null) => None,
                _ => anyhow::bail!("malformed native job result: invalid execution_id"),
            };
            let terminal = match (record.get("text"), record.get("message")) {
                (Some(Value::Text(text)), None) => JobTerminal::Success {
                    text: Some(text.clone()),
                },
                (Some(Value::Null), None) => JobTerminal::Success { text: None },
                (None, Some(Value::Text(message))) => JobTerminal::Failure {
                    message: message.clone(),
                },
                _ => anyhow::bail!("malformed native job result: invalid terminal"),
            };
            Ok(Some(JobResult {
                attempt_id: attempt_id.clone(),
                terminal,
                execution_id,
            }))
        }
        _ => anyhow::bail!("unsupported job result representation"),
    }
}

pub(crate) async fn write_job_result_in_txn(
    txn: &eidetica::transaction::Transaction,
    result: &JobResult,
) -> anyhow::Result<()> {
    // Replace the receipt as a unit; an attempt or execution ID cannot
    // merge independently of the terminal it identifies.
    let mut record = Doc::atomic();
    record.set("attempt_id", result.attempt_id.as_str());
    record.set("execution_id", text_or_null(result.execution_id.as_deref()));
    match &result.terminal {
        JobTerminal::Success { text } => record.set("text", text_or_null(text.as_deref())),
        JobTerminal::Failure { message } => record.set("message", message.as_str()),
    };
    txn.get_store::<DocStore>(JOB_RESULT)
        .await?
        .set_node("v1", record)
        .await?;
    Ok(())
}

fn text_or_null(value: Option<&str>) -> Value {
    value.map_or(Value::Null, Value::from)
}

pub(crate) async fn status_from_db(
    db: &eidetica::Database,
    live_attempts: &std::collections::HashSet<String>,
    executor_observer: bool,
) -> anyhow::Result<JobStatus> {
    let snapshot = db.snapshot().await?;
    status_at(
        db,
        &snapshot,
        None,
        live_attempts,
        executor_observer,
        None,
        true,
    )
    .await
}

/// Queue reconciliation is an execution gate, not a result observer. An
/// unreadable contract must not block the executor from recording its failure.
pub(crate) async fn executor_queue_state(
    db: &eidetica::Database,
    live_attempts: &std::collections::HashSet<String>,
) -> anyhow::Result<JobState> {
    let snapshot = db.snapshot().await?;
    Ok(
        status_at(db, &snapshot, None, live_attempts, true, None, false)
            .await?
            .state,
    )
}
/// Local-v1 observation requires existing Write authority even when native reads
/// succeed with Read. This check neither grants permission nor acquires execution.
pub async fn require_observer_write(
    db: &eidetica::Database,
) -> anyhow::Result<eidetica::auth::types::Permission> {
    // The native current-permission resolver still needs a local backend for delegation.
    // Do not panic, guess authority, or substitute another key on service reads.
    anyhow::ensure!(
        !(db.instance()?.remote_connection().is_some()
            && matches!(
                db.auth_identity(),
                Some(eidetica::auth::SigKey::Delegation { .. })
            )),
        "unavailable: cannot verify existing Write authority for this delegated service session identity; native permission query is unsupported"
    );
    let permission = db.current_permission().await?;
    anyhow::ensure!(
        permission.can_write(),
        "insufficient permission: local-v1 job observation requires existing Write authority (Admin allowed); {permission:?} is unsupported"
    );
    Ok(permission)
}

/// Client evidence without a local live-attempt set: never promises liveness.
pub async fn observer_status(db: &eidetica::Database) -> anyhow::Result<JobStatus> {
    require_observer_write(db).await?;
    status_from_db(db, &Default::default(), false).await
}

impl super::Session {
    /// Observe a job using this session's already-loaded transcript and the
    /// same pinned snapshot. Construct the session with `try_new_at` first.
    /// Existing authority is rechecked; this never acquires execution ownership.
    pub async fn observer_status_at(
        &self,
        snapshot: &eidetica::Snapshot,
        steering: &super::steering::SteeringView,
    ) -> anyhow::Result<JobStatus> {
        require_observer_write(&self.database).await?;
        status_at(
            &self.database,
            snapshot,
            Some(self),
            &Default::default(),
            false,
            Some(steering),
            true,
        )
        .await
    }
}

/// One interpretation for executor status and pinned client presentation.
async fn status_at(
    db: &eidetica::Database,
    snapshot: &eidetica::Snapshot,
    session: Option<&super::Session>,
    live_attempts: &std::collections::HashSet<String>,
    executor_observer: bool,
    steering: Option<&super::steering::SteeringView>,
    require_readable_contract: bool,
) -> anyhow::Result<JobStatus> {
    let txn = db.new_transaction_at(snapshot).await?;
    let accepted = read_accepted_job_in_txn(&txn).await?;
    let mut artifact = None;
    let mut contract_error = None;
    let state = if let Some(accepted) = accepted {
        let contract = match crate::output_contract::read(&txn, &accepted.directive_id).await {
            Ok(contract) => Ok(contract),
            Err(error) if require_readable_contract => return Err(error),
            Err(_) => Err(()),
        };
        // The TUI supplies its pinned transcript; other observers hydrate it once.
        let loaded;
        let session = if let Some(session) = session {
            session
        } else {
            loaded = super::Session::try_new_at(
                super::ConversationId(db.root_id().to_string()),
                db.clone(),
                snapshot,
            )
            .await?;
            &loaded
        };
        let baseline = session.read_turn_baseline_at(snapshot).await?;
        let requests = if let Some(steering) = steering {
            session.turn_requests_with_states(|_| false, steering.states.clone(), baseline)?
        } else {
            let attempts = session.read_turn_attempts_at(snapshot).await?;
            session.turn_requests_with_attempts(|_| false, live_attempts, attempts, baseline)?
        };
        let progress = Box::pin(input::Progress::load(&txn, &accepted)).await?;
        let receipt = read_job_result_in_txn(&txn).await?;
        let request = requests
            .into_iter()
            .find(|r| r.id.as_str() == progress.directive_id)
            .ok_or_else(|| anyhow::anyhow!("accepted job Directive is missing"))?;
        match request.state {
            super::TurnRequestState::Queued => {
                anyhow::ensure!(
                    receipt.is_none() && progress.pending.is_none(),
                    "job terminal receipt or question is inconsistent with queued Directive"
                );
                JobState::Queued
            }
            super::TurnRequestState::Interrupted { attempt_id } => {
                anyhow::ensure!(
                    receipt.is_none() && progress.pending.is_none(),
                    "job terminal receipt or question is inconsistent with interrupted Directive"
                );
                if executor_observer {
                    JobState::Interrupted { attempt_id }
                } else {
                    let activity_recent = if let Some(steering) = steering {
                        steering
                            .active_at(chrono::Utc::now())
                            .any(|id| id == attempt_id)
                    } else {
                        let attempts = session
                            .read_turn_attempts_at(snapshot)
                            .await?
                            .into_iter()
                            .map(|(_, a)| a)
                            .collect();
                        let activity = txn
                            .get_store::<eidetica::store::Table<chrono::DateTime<chrono::Utc>>>(
                                super::TURN_ACTIVITY_STORE,
                            )
                            .await?
                            .search(|_| true)
                            .await?
                            .into_iter()
                            .collect();
                        super::visible_attempts(attempts, &activity, chrono::Utc::now())
                            .contains(&attempt_id)
                    };
                    JobState::StartedUnknown {
                        attempt_id,
                        activity_recent,
                    }
                }
            }
            super::TurnRequestState::Completed { attempt_id } if progress.pending.is_some() => {
                anyhow::ensure!(
                    receipt.is_none(),
                    "job has both question and terminal receipt"
                );
                let pending = progress.pending.unwrap();
                anyhow::ensure!(
                    pending.attempt_id == attempt_id,
                    "job question attempt differs"
                );
                JobState::NeedsInput {
                    question_id: pending.question_id,
                    question: pending.question,
                }
            }
            super::TurnRequestState::Completed { attempt_id } => {
                let receipt = receipt
                    .ok_or_else(|| anyhow::anyhow!("completed job lacks terminal receipt"))?;
                anyhow::ensure!(
                    receipt.attempt_id == attempt_id,
                    "job receipt attempt differs"
                );
                match receipt.terminal {
                    JobTerminal::Success { text } => match contract {
                        Ok(Some(contract)) => match contract.validate(text.as_deref()) {
                            Ok(value) => {
                                artifact = Some(value);
                                JobState::Succeeded { text: None }
                            }
                            Err(code) => {
                                contract_error = Some(code);
                                JobState::Failed {
                                    message: format!("Output contract violation: {code}"),
                                }
                            }
                        },
                        Ok(None) => JobState::Succeeded { text },
                        // The internal queue must not retain an unvalidated reply.
                        Err(()) => JobState::Failed {
                            message: crate::output_contract::UNREADABLE.into(),
                        },
                    },
                    JobTerminal::Failure { message } => JobState::Failed { message },
                }
            }
            super::TurnRequestState::InFlight { attempt_id } => {
                anyhow::ensure!(
                    receipt.is_none() && progress.pending.is_none(),
                    "job terminal receipt or question is inconsistent with running Directive"
                );
                JobState::Running { attempt_id }
            }
        }
    } else {
        let rejection = txn
            .get_store::<DocStore>(JOB_REJECTION)
            .await?
            .get_all()
            .await?;
        let rejection: Option<String> = rejection.get("v1").map(TryInto::try_into).transpose()?;
        match rejection {
            Some(message) => JobState::Rejected { message },
            None => {
                let meta = txn.get_store::<DocStore>("meta").await?.get_all().await?;
                let kind: Option<String> = meta.get("kind").map(TryInto::try_into).transpose()?;
                let name: Option<String> = meta
                    .get("display_name")
                    .map(TryInto::try_into)
                    .transpose()?;
                anyhow::ensure!(
                    kind.as_deref() == Some(crate::db_kind::KIND_SESSION)
                        && name
                            .as_deref()
                            .is_some_and(|n| n.starts_with("job-stage:submitter:")),
                    "session has no accepted agent job"
                );
                JobState::Pending
            }
        }
    };
    Ok(JobStatus {
        session_db_id: db.root_id().to_string(),
        state,
        artifact,
        contract_error,
    })
}

impl SessionRegistry {
    /// Open a locally indexed job created by another same-login service
    /// process after this client's AccountSession key-map snapshot was loaded.
    /// Mapping a key is only a lookup hint; the service still verifies the
    /// key against the child DB's auth settings on every operation.
    pub async fn open_job_session(
        &self,
        session_db_id: &str,
    ) -> anyhow::Result<(super::ConversationId, eidetica::Database)> {
        let row = self
            .list_sessions()
            .await?
            .into_iter()
            .find(|row| row.session_db_id == session_db_id)
            .ok_or_else(|| anyhow::anyhow!("unknown job session"))?;
        anyhow::ensure!(
            row.source
                .as_deref()
                .is_some_and(|s| s.starts_with("job-stage:submitter:")),
            "session is not a locally published job"
        );
        let root = eidetica::entry::ID::parse(session_db_id)?;
        let mut user = self.user.lock().await;
        let key = user.get_default_key()?;
        user.map_key(&key, &root, eidetica::auth::SigKey::from_pubkey(&key))
            .await?;
        let db = user.open_database_with_key(&root, &key).await.map_err(|error| {
            anyhow::anyhow!("job unavailable or insufficient permission: local-v1 observation requires existing Write authority (Admin allowed): {error}")
        })?;
        require_observer_write(&db).await?;
        self.local_client_sessions
            .lock()
            .await
            .insert(session_db_id.to_string(), db.clone());
        Ok((super::ConversationId(session_db_id.to_string()), db))
    }
}

/// An actual entered job_wait, not a model's proposed dependency. A persisted
/// unfinished row is recorded activity, never proof a process is still waiting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobWait {
    pub attempt_id: String,
    pub child_id: String,
    pub deadline_at: chrono::DateTime<chrono::Utc>,
    pub finished: bool,
}

const JOB_WAITS: &str = "job_waits";

pub async fn job_waits(db: &eidetica::Database) -> anyhow::Result<Vec<JobWait>> {
    let txn = db.new_transaction().await?;
    Ok(txn
        .get_store::<eidetica::store::Table<JobWait>>(JOB_WAITS)
        .await?
        .search(|_: &JobWait| true)
        .await?
        .into_iter()
        .map(|(_, row)| row)
        .collect())
}

impl super::Session {
    pub(crate) async fn start_job_wait(
        &self,
        request_id: &super::TurnRequestId,
        tool_call_key: &str,
        child_id: &str,
        deadline_at: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<Option<(String, JobWait)>> {
        let Some(accepted) = read_accepted_job(self.database()).await? else {
            return Ok(None);
        };
        anyhow::ensure!(
            input::Progress::read(self.database(), &accepted)
                .await?
                .permits(request_id.as_str()),
            "wait must belong to current job Directive"
        );
        let attempt_id = match self
            .turn_state_for_entry(request_id, &Default::default())
            .await?
        {
            super::TurnRequestState::Interrupted { attempt_id } => attempt_id,
            _ => anyhow::bail!("job wait has no started attempt"),
        };
        let key = format!("{attempt_id}:{tool_call_key}");
        let row = JobWait {
            attempt_id,
            child_id: child_id.into(),
            deadline_at,
            finished: false,
        };
        write_job_wait(self.database(), &key, row.clone()).await?;
        Ok(Some((key, row)))
    }
}

pub(crate) async fn write_job_wait(
    db: &eidetica::Database,
    key: &str,
    row: JobWait,
) -> anyhow::Result<()> {
    let txn = db.new_transaction().await?;
    txn.get_store::<eidetica::store::Table<JobWait>>(JOB_WAITS)
        .await?
        .set(key, row)
        .await?;
    txn.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use eidetica::{Instance, NewAccount, backend::database::Sqlite};

    fn direct_pin(db: &eidetica::Database, reader_key: String) -> DirectPin {
        DirectPin::new(
            db.root_id().to_string(),
            RolePin {
                role_id: db.root_id().to_string(),
                revision: "a".repeat(64),
                reader_key,
            },
        )
    }

    #[tokio::test]
    async fn bound_request_uses_only_v2_and_requires_a_named_target_and_pin() {
        let (_instance, registry) = crate::test_support::fresh_session_registry().await;
        let (parent_id, parent) = registry.create_session(Some("cli")).await.unwrap();
        let key = registry.user.lock().await.get_default_key().unwrap();
        let pin = direct_pin(&parent, key.to_string());
        assert!(
            registry
                .prepare_agent_job_with_options(
                    &parent_id.0,
                    &pin.agent_id,
                    "task",
                    Some(pin.clone()),
                    None
                )
                .await
                .is_err()
        );
        let child = registry
            .prepare_agent_job_with_options(
                &parent_id.0,
                "default",
                "a.b\n雪",
                Some(pin.clone()),
                None,
            )
            .await
            .unwrap();
        let request = SessionRegistry::read_job_request(&child.db).await.unwrap();
        assert_eq!(request.pin.as_ref(), Some(&pin));
        assert_eq!(request.target, "default");
        assert_eq!(request.task, "a.b\n雪");

        let txn = child.db.new_transaction().await.unwrap();
        let store = txn.get_store::<DocStore>("job_request").await.unwrap();
        let doc = store.get_all().await.unwrap();
        assert_eq!(doc.len(), 1);
        let record = doc.get("v2").unwrap().as_doc().unwrap();
        assert!(record.is_atomic());
        let wire_pin = record.get("pin").unwrap().as_text().unwrap();
        let pin_json: serde_json::Value = serde_json::from_str(wire_pin).unwrap();
        assert_eq!(pin_json["target_kind"], "direct");
        let mut bad_agent = pin_json.clone();
        bad_agent["agent_id"] = "invalid-id".into();
        for bad_pin in [
            Value::Null,
            Value::Text("null".into()),
            Value::Text(bad_agent.to_string()),
            Value::Text(wire_pin.replace("\"direct\"", "\"group\"")),
        ] {
            let txn = child.db.new_transaction().await.unwrap();
            let mut bad = record.clone();
            bad.set("pin", bad_pin);
            txn.get_store::<DocStore>("job_request")
                .await
                .unwrap()
                .set_node("v2", bad)
                .await
                .unwrap();
            assert!(
                SessionRegistry::read_job_request_in_txn(&txn)
                    .await
                    .is_err()
            );
        }

        let legacy_txn = parent.new_transaction().await.unwrap();
        let legacy_store = legacy_txn
            .get_store::<DocStore>("job_request")
            .await
            .unwrap();
        legacy_store.set_node("v3", record.clone()).await.unwrap();
        assert!(
            SessionRegistry::read_job_request_in_txn(&legacy_txn)
                .await
                .is_err()
        );
        let legacy_txn = parent.new_transaction().await.unwrap();
        let legacy_store = legacy_txn
            .get_store::<DocStore>("job_request")
            .await
            .unwrap();
        legacy_store.set_node("v1", record.clone()).await.unwrap();
        assert!(
            SessionRegistry::read_job_request_in_txn(&legacy_txn)
                .await
                .is_err()
        );
        legacy_store
            .set_string("v1", serde_json::to_string(&request).unwrap())
            .await
            .unwrap();
        assert!(
            SessionRegistry::read_job_request_in_txn(&legacy_txn)
                .await
                .is_err()
        );
        store.set_node("v1", record.clone()).await.unwrap();
        assert!(
            SessionRegistry::read_job_request_in_txn(&txn)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn acceptance_preserves_v1_and_fails_closed_on_invalid_v2() {
        const V1: &str = concat!(
            r#"{"parent_id":"parent","definition":{"target":"default","task":"task","executor_pubkey":"peer","#,
            r#""call_depth":1,"max_call_depth":1,"allowed_tools":[],"tool_ceilings":{},"capability_ceiling":{}},"#,
            r#""directive_id":"directive"}"#,
        );
        let (_instance, user, db) = crate::session::test_helpers::test_session_db().await;
        assert_eq!(read_accepted_job(&db).await.unwrap(), None);
        let txn = db.new_transaction().await.unwrap();
        let store = txn.get_store::<DocStore>(ACCEPTANCE).await.unwrap();
        // Literal historical JSON: both read it and check the no-pin writer byte for byte.
        store.set_string("v1", V1).await.unwrap();
        let legacy = read_accepted_job_in_txn(&txn).await.unwrap().unwrap();
        assert_eq!(legacy.pin, None);
        legacy.write(&txn).await.unwrap();
        assert_eq!(store.get_string("v1").await.unwrap(), V1);

        let pin = direct_pin(&db, user.get_default_key().unwrap().to_string());
        let bound = AcceptedAgentJob {
            pin: Some(pin),
            ..legacy.clone()
        };
        assert!(bound.write(&txn).await.is_err());
        let txn = db.new_transaction().await.unwrap();
        let store = txn.get_store::<DocStore>(ACCEPTANCE).await.unwrap();
        bound.write(&txn).await.unwrap();
        assert_eq!(store.get_all().await.unwrap().len(), 1);
        let wire = store.get_string("v2").await.unwrap();
        assert_eq!(read_accepted_job_in_txn(&txn).await.unwrap(), Some(bound));
        assert!(legacy.write(&txn).await.is_err());

        let pinless: serde_json::Value = serde_json::from_str(V1).unwrap();
        let valid: serde_json::Value = serde_json::from_str(&wire).unwrap();
        let mut null_pin = valid.clone();
        null_pin["pin"] = serde_json::Value::Null;
        let mut bad_role = valid.clone();
        bad_role["pin"]["role"]["revision"] = "not-a-revision".into();
        let mut unknown_field = valid.clone();
        unknown_field["pin"]["extra"] = true.into();
        let mut bad_target = valid.clone();
        bad_target["definition"]["target"] = db.root_id().to_string().into();
        for (key, json) in [
            ("v2", pinless),
            ("v2", null_pin.clone()),
            ("v2", bad_role),
            ("v2", unknown_field),
            ("v2", bad_target),
            ("v1", null_pin),
            ("v1", valid.clone()),
            ("v3", valid),
        ] {
            let txn = db.new_transaction().await.unwrap();
            txn.get_store::<DocStore>(ACCEPTANCE)
                .await
                .unwrap()
                .set_string(key, json.to_string())
                .await
                .unwrap();
            assert!(
                read_accepted_job_in_txn(&txn).await.is_err(),
                "accepted {key}: {json}"
            );
        }
        store.set_string("v1", V1).await.unwrap();
        assert!(read_accepted_job_in_txn(&txn).await.is_err());
    }

    #[tokio::test]
    async fn job_result_writer_stages_whole_native_records() {
        let (_instance, _user, db) = crate::session::test_helpers::test_session_db().await;
        let txn = db.new_transaction().await.unwrap();
        let store = txn.get_store::<DocStore>(JOB_RESULT).await.unwrap();
        for (terminal, execution_id) in [
            (
                JobTerminal::Failure {
                    message: "error".into(),
                },
                Some("branch".into()),
            ),
            (JobTerminal::Success { text: None }, None),
            (
                JobTerminal::Success {
                    text: Some(String::new()),
                },
                Some("other".into()),
            ),
        ] {
            let result = JobResult {
                attempt_id: "attempt".into(),
                execution_id,
                terminal,
            };
            write_job_result_in_txn(&txn, &result).await.unwrap();
            let value = store.get("v1").await.unwrap();
            assert!(matches!(value, Value::Doc(record) if record.is_atomic()));
            assert_eq!(read_job_result_in_txn(&txn).await.unwrap(), Some(result));
        }
        assert_eq!(read_job_result(&db).await.unwrap(), None);
    }

    #[tokio::test]
    async fn job_record_readers_preserve_legacy_and_native_after_sqlite_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("jobs.db").display());
        let (instance, mut user) = Instance::create_backend(
            Box::new(Sqlite::connect(&url).await.unwrap()),
            NewAccount::with_password("jobs", "test-password"),
        )
        .await
        .unwrap();
        let key = user.get_default_key().unwrap();
        let legacy = user.create_database(Doc::new(), &key).await.unwrap();
        let native = user.create_database(Doc::new(), &key).await.unwrap();
        let legacy_id = legacy.root_id().clone();
        let native_id = native.root_id().clone();
        // Literal historical bytes, including a receipt predating execution IDs.
        let txn = legacy.new_transaction().await.unwrap();
        txn.get_store::<DocStore>("job_request")
            .await
            .unwrap()
            .set_string(
                "v1",
                r#"{"parent_id":"parent","target":"default","task":"a.b\n雪"}"#,
            )
            .await
            .unwrap();
        txn.get_store::<DocStore>(JOB_RESULT)
            .await
            .unwrap()
            .set_string(
                "v1",
                r#"{"attempt_id":"original-attempt","terminal":{"Success":{"text":null}}}"#,
            )
            .await
            .unwrap();
        txn.commit().await.unwrap();

        // Independent native fixtures let reader-only builds verify the new form
        // without needing to enable either writer.
        let txn = native.new_transaction().await.unwrap();
        let mut record = Doc::atomic();
        record.set("parent_id", "parent");
        record.set("target", "default");
        record.set("task", "a.b\n雪");
        txn.get_store::<DocStore>("job_request")
            .await
            .unwrap()
            .set_node("v1", record)
            .await
            .unwrap();
        let mut record = Doc::atomic();
        record.set("attempt_id", "bound-attempt");
        record.set("execution_id", "bound-branch");
        record.set("message", "opaque \"error\" 雪");
        txn.get_store::<DocStore>(JOB_RESULT)
            .await
            .unwrap()
            .set_node("v1", record)
            .await
            .unwrap();
        txn.commit().await.unwrap();
        drop((native, legacy, user, instance));

        let instance = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                match Instance::connect(&url).await {
                    Ok(instance) => break instance,
                    Err(_) => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
                }
            }
        })
        .await
        .expect("SQLite instance was not released");
        let user = instance
            .login_account("jobs", "test-password")
            .await
            .unwrap();
        let legacy = user.open_database(&legacy_id).await.unwrap();
        let native = user.open_database(&native_id).await.unwrap();
        let old_request = SessionRegistry::read_job_request(&legacy).await.unwrap();
        assert_eq!(old_request.task, "a.b\n雪");
        assert_eq!(old_request.pin, None);
        assert_eq!(
            SessionRegistry::read_job_request(&native).await.unwrap(),
            old_request
        );
        assert_eq!(
            read_job_result(&legacy).await.unwrap(),
            Some(JobResult {
                attempt_id: "original-attempt".into(),
                terminal: JobTerminal::Success { text: None },
                execution_id: None,
            })
        );
        assert_eq!(
            read_job_result(&native).await.unwrap(),
            Some(JobResult {
                attempt_id: "bound-attempt".into(),
                terminal: JobTerminal::Failure {
                    message: "opaque \"error\" 雪".into()
                },
                execution_id: Some("bound-branch".into()),
            })
        );
        let txn = native.new_transaction().await.unwrap();
        for name in ["job_request", JOB_RESULT] {
            let store = txn.get_store::<DocStore>(name).await.unwrap();
            // The pre-conversion reader's exact operation cannot treat a
            // native value as absent (which could reopen a completed job).
            assert!(String::try_from(store.get_all().await.unwrap().get("v1").unwrap()).is_err());
            store.set_node("v1", Doc::atomic()).await.unwrap();
        }
        // A whole malformed replacement cannot inherit fields and look valid.
        assert!(read_job_result_in_txn(&txn).await.is_err());
        txn.commit().await.unwrap();
        assert!(read_job_result(&native).await.is_err());
        assert!(
            SessionRegistry::read_job_request(&native)
                .await
                .unwrap_err()
                .to_string()
                .contains("malformed native request")
        );
    }
}
