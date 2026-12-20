//! Optional display references. These records never authorize or restart execution.
use super::{
    EntryType, Session, SessionEntry, TurnAttempt, TurnRequestId, TurnTranscriptMessage,
    TurnTranscriptRecord,
};
use eidetica::{Database, store::Table, transaction::Transaction};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

const SPAWNS: &str = "worker_spawns_v1";
const SENDS: &str = "worker_sends_v1";
const ORIGIN: &str = "worker_origin_v1";
const OUTCOMES: &str = "worker_outcomes_v1";
const VERSION: u32 = 1;

/// Native tool identity scoped by the parent database, not a provider ID alone.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WorkerCallSite {
    pub request_id: TurnRequestId,
    pub attempt_id: String,
    pub execution_id: Option<String>,
    pub agent: String,
    pub model_sequence: u64,
    pub call_index: usize,
    pub call_id: String,
}

impl WorkerCallSite {
    fn same_invocation(&self, other: &Self) -> bool {
        self.request_id == other.request_id
            && self.attempt_id == other.attempt_id
            && self.execution_id == other.execution_id
            && self.agent == other.agent
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerSpawn {
    pub version: u32,
    pub spawn_id: String,
    pub call: WorkerCallSite,
    pub child_session_id: String,
    pub directive_id: TurnRequestId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerOrigin {
    pub version: u32,
    pub parent_session_id: String,
    pub spawn_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerTerminal {
    Reply,
    Failed,
    Cancelled,
    NoReply,
}

/// No copied result body. The final row is committed with this reference.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerOutcome {
    pub version: u32,
    pub directive_id: TurnRequestId,
    pub attempt_id: String,
    pub execution_id: Option<String>,
    pub terminal: WorkerTerminal,
    pub final_entry_id: Option<TurnRequestId>,
}

fn require_version(version: u32) -> anyhow::Result<()> {
    anyhow::ensure!(
        version == VERSION,
        "unsupported Worker reference version {version}"
    );
    Ok(())
}

pub async fn worker_spawns(db: &Database) -> anyhow::Result<Vec<WorkerSpawn>> {
    spawns_in_txn(&db.new_transaction().await?).await
}

/// Original links followed by sends in submission order for each child.
pub async fn worker_turns(db: &Database) -> anyhow::Result<Vec<WorkerSpawn>> {
    turns_in_txn(&db.new_transaction().await?).await
}

pub async fn worker_turns_at(
    db: &Database,
    tips: &eidetica::Snapshot,
) -> anyhow::Result<Vec<WorkerSpawn>> {
    turns_in_txn(&db.new_transaction_at(tips).await?).await
}

/// Picker order across children. Storage order still validates each send chain
/// and drives execution; transcript positions only affect presentation.
pub async fn worker_turns_in_transcript_order(db: &Database) -> anyhow::Result<Vec<WorkerSpawn>> {
    let txn = db.new_transaction().await?;
    let WorkerTurns { turns, chains, .. } = WorkerTurns::read(&txn).await?;
    if turns.is_empty() {
        return Ok(turns);
    }
    let records = txn
        .get_store::<Table<TurnTranscriptRecord>>(super::TURN_TRANSCRIPT_STORE)
        .await?
        .search(|r| {
            matches!(
                r.message,
                TurnTranscriptMessage::ModelResponse {
                    terminal: false,
                    ..
                }
            )
        })
        .await?;
    let mut positions = HashMap::new();
    for (_, record) in &records {
        let (
            Some(identity),
            TurnTranscriptMessage::ModelResponse {
                model_sequence,
                tool_calls,
                ..
            },
        ) = (&record.identity, &record.message)
        else {
            continue;
        };
        for (call_index, call) in tool_calls.iter().enumerate() {
            if !matches!(call.name.as_str(), "spawn_worker" | "worker_send") {
                continue;
            }
            let site = WorkerCallSite {
                request_id: record.request_id.clone(),
                attempt_id: record.attempt_id.clone(),
                execution_id: identity.execution_id.clone(),
                agent: identity.agent.clone(),
                model_sequence: *model_sequence,
                call_index,
                call_id: call.id.clone(),
            };
            // Match the transcript's timestamp and native audit row ordering.
            let position = (
                record.timestamp,
                record.attempt_id.as_str(),
                identity.execution_id.as_deref(),
                record.sequence,
                call_index,
            );
            positions
                .entry((site, call.name.as_str()))
                .and_modify(|slot| *slot = None)
                .or_insert(Some(position));
        }
    }
    let mut positioned: Vec<_> = turns
        .into_iter()
        .enumerate()
        .map(|(index, turn)| {
            let tool = if chains[&turn.spawn_id].original == index {
                "spawn_worker"
            } else {
                "worker_send"
            };
            let position = positions.get(&(turn.call.clone(), tool)).copied().flatten();
            (position, turn)
        })
        .collect();
    // Keep links with no unique transcript position visible at the end.
    positioned.sort_by_key(|(position, _)| (position.is_none(), *position));
    Ok(positioned.into_iter().map(|(_, turn)| turn).collect())
}

async fn turns_in_txn(txn: &Transaction) -> anyhow::Result<Vec<WorkerSpawn>> {
    Ok(WorkerTurns::read(txn).await?.turns)
}

struct WorkerChain {
    original: usize,
    latest: usize,
    directives: HashSet<TurnRequestId>,
}

struct WorkerTurns {
    // Hash indexes validate membership, but never determine the returned order.
    turns: Vec<WorkerSpawn>,
    chains: HashMap<String, WorkerChain>,
    calls: HashMap<WorkerCallSite, usize>,
    children: HashMap<String, usize>,
}

impl WorkerTurns {
    async fn read(txn: &Transaction) -> anyhow::Result<Self> {
        let spawns = spawns_in_txn(txn).await?;
        let sends = txn
            .get_store::<Table<WorkerSpawn>>(SENDS)
            .await?
            .search(|_| true)
            .await?;
        Self::from_rows(spawns, sends)
    }

    fn from_rows(
        spawns: Vec<WorkerSpawn>,
        mut sends: Vec<(String, WorkerSpawn)>,
    ) -> anyhow::Result<Self> {
        sends.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let mut index = Self::new(spawns)?;
        for (key, send) in sends {
            let sequence = index.send_sequence(&send)?;
            anyhow::ensure!(
                key == send_key(&send.spawn_id, sequence),
                "Invalid Worker send chain"
            );
            let next = index.turns.len();
            let chain = index
                .chains
                .get_mut(&send.spawn_id)
                .expect("validated chain");
            chain.latest = next;
            chain.directives.insert(send.directive_id.clone());
            index.calls.insert(send.call.clone(), next);
            index.turns.push(send);
        }
        Ok(index)
    }

    fn new(spawns: Vec<WorkerSpawn>) -> anyhow::Result<Self> {
        let mut chains = HashMap::with_capacity(spawns.len());
        let mut calls = HashMap::with_capacity(spawns.len());
        let mut children = HashMap::with_capacity(spawns.len());
        for (index, spawn) in spawns.iter().enumerate() {
            let chain = WorkerChain {
                original: index,
                latest: index,
                directives: HashSet::from([spawn.directive_id.clone()]),
            };
            anyhow::ensure!(
                chains.insert(spawn.spawn_id.clone(), chain).is_none()
                    && calls.insert(spawn.call.clone(), index).is_none()
                    && children
                        .insert(spawn.child_session_id.clone(), index)
                        .is_none(),
                "Ambiguous Worker spawn"
            );
        }
        Ok(Self {
            turns: spawns,
            chains,
            calls,
            children,
        })
    }

    fn send_sequence(&self, send: &WorkerSpawn) -> anyhow::Result<usize> {
        require_version(send.version)?;
        let chain = self
            .chains
            .get(&send.spawn_id)
            .ok_or_else(|| anyhow::anyhow!("Missing Worker spawn"))?;
        let original = &self.turns[chain.original];
        anyhow::ensure!(
            original.child_session_id == send.child_session_id
                && original.call.agent == send.call.agent
                && !self.calls.contains_key(&send.call)
                && !chain.directives.contains(&send.directive_id),
            "Invalid Worker send chain"
        );
        Ok(chain.directives.len())
    }

    fn original_for_latest(&self, latest: &WorkerSpawn) -> anyhow::Result<&WorkerSpawn> {
        let chain = self
            .chains
            .get(&latest.spawn_id)
            .filter(|chain| self.turns[chain.latest] == *latest)
            .ok_or_else(|| anyhow::anyhow!("Stale Worker request"))?;
        Ok(&self.turns[chain.original])
    }
}

fn send_key(spawn: &str, sequence: usize) -> String {
    format!("{spawn}:{sequence:020}")
}

/// Gate a model observation before opening the supplied child ID. Even a
/// locally readable child is not available to a different invocation.
pub(crate) async fn joinable_worker_spawns(
    parent: &Database,
    child_ids: &[&str],
    caller: &WorkerCallSite,
) -> anyhow::Result<Vec<WorkerSpawn>> {
    let txn = parent.new_transaction().await?;
    let index = WorkerTurns::read(&txn).await?;
    let records = spawning_transcript(&txn, caller).await?;
    let mut latest = HashMap::new();
    for turn in &index.turns {
        if turn.call.same_invocation(caller) {
            latest.insert(turn.child_session_id.as_str(), turn);
        }
    }
    let mut selected = Vec::with_capacity(child_ids.len());
    for &child in child_ids {
        let &turn = latest
            .get(child)
            .ok_or_else(|| anyhow::anyhow!("No Worker request in this invocation"))?;
        let original = &index.turns[index.children[child]];
        if original.call.same_invocation(caller) {
            check_native_call_in_records(&records, &original.call, "spawn_worker")?;
        } else {
            check_native_call(&txn, &original.call, "spawn_worker").await?;
        }
        if turn != original {
            check_native_call_in_records(&records, &turn.call, "worker_send")?;
        }
        selected.push(turn.clone());
    }
    Ok(selected)
}

/// Check the live handle against the exact parent chain tip and its original
/// native spawning call, in one snapshot and before opening the child.
pub(crate) async fn verify_latest_worker_turn(
    parent: &Database,
    latest: &WorkerSpawn,
) -> anyhow::Result<WorkerSpawn> {
    let txn = parent.new_transaction().await?;
    let index = WorkerTurns::read(&txn).await?;
    let original = index.original_for_latest(latest)?;
    check_native_call(&txn, &original.call, "spawn_worker").await?;
    if original != latest {
        check_native_call(&txn, &latest.call, "worker_send").await?;
    }
    Ok(original.clone())
}

/// Read display references from the same snapshot as the parent transcript.
pub async fn worker_spawns_at(
    db: &Database,
    tips: &eidetica::Snapshot,
) -> anyhow::Result<Vec<WorkerSpawn>> {
    spawns_in_txn(&db.new_transaction_at(tips).await?).await
}

async fn spawns_in_txn(txn: &Transaction) -> anyhow::Result<Vec<WorkerSpawn>> {
    let rows = txn
        .get_store::<Table<WorkerSpawn>>(SPAWNS)
        .await?
        .search(|_| true)
        .await?;
    let mut spawns = Vec::new();
    for (key, spawn) in rows {
        require_version(spawn.version)?;
        anyhow::ensure!(key == spawn.spawn_id, "Worker spawn key mismatch");
        spawns.push(spawn);
    }
    spawns.sort_by(|a, b| a.spawn_id.cmp(&b.spawn_id));
    Ok(spawns)
}

async fn origin_in_txn(txn: &Transaction) -> anyhow::Result<Option<WorkerOrigin>> {
    let origin: Option<WorkerOrigin> = optional_row(txn, ORIGIN, "origin").await?;
    if let Some(origin) = &origin {
        require_version(origin.version)?;
        anyhow::ensure!(!origin.spawn_id.is_empty(), "empty Worker spawn identity");
        eidetica::entry::ID::parse(&origin.parent_session_id)?;
    }
    Ok(origin)
}

pub async fn worker_origin(db: &Database) -> anyhow::Result<Option<WorkerOrigin>> {
    origin_in_txn(&db.new_transaction().await?).await
}

/// Metadata-only reciprocal relation check. This does not prove a native call
/// or grant target access; transcript projections separately match the full call.
pub async fn worker_parent(
    child: &Database,
    parent: &Database,
) -> anyhow::Result<Option<WorkerSpawn>> {
    let Some(origin) = worker_origin(child).await? else {
        return Ok(None);
    };
    anyhow::ensure!(
        origin.parent_session_id == parent.root_id().to_string()
            && child.root_id() != parent.root_id(),
        "Worker parent mismatch"
    );
    let txn = parent.new_transaction().await?;
    let spawn: WorkerSpawn = optional_row(&txn, SPAWNS, &origin.spawn_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Worker parent reference missing"))?;
    require_version(spawn.version)?;
    anyhow::ensure!(
        spawn.spawn_id == origin.spawn_id && spawn.child_session_id == child.root_id().to_string(),
        "Worker reciprocal reference mismatch"
    );
    Ok(Some(spawn))
}

/// Evidence, not executor liveness. Retained activity must age at render time.
#[derive(Clone, Debug)]
pub struct WorkerEvidence {
    pub state: &'static str,
    pub result: Option<SessionEntry>,
    pub activity_at: Option<chrono::DateTime<chrono::Utc>>,
}
impl WorkerEvidence {
    pub fn status(&self, now: chrono::DateTime<chrono::Utc>) -> &'static str {
        if let Some(at) = self.activity_at {
            if super::fresh_activity(at, now) {
                "activity recorded; no terminal result"
            } else {
                "outcome unknown"
            }
        } else {
            self.state
        }
    }
}

/// One coherent child snapshot, scoped to the exact linked Directive. Missing
/// outcome references and interrupted executions never inherit parent success.
pub async fn worker_evidence(
    child: &Database,
    parent_id: &str,
    spawn: &WorkerSpawn,
) -> anyhow::Result<WorkerEvidence> {
    worker_evidence_batch(child, parent_id, std::slice::from_ref(spawn))
        .await?
        .pop()
        .expect("one turn")
}

/// Read each history table once per child snapshot. Keep a missing or invalid
/// turn local to its row, preserving the caller's order.
pub async fn worker_evidence_batch(
    child: &Database,
    parent_id: &str,
    turns: &[WorkerSpawn],
) -> anyhow::Result<Vec<anyhow::Result<WorkerEvidence>>> {
    let txn = child.new_transaction().await?;
    let origin = origin_in_txn(&txn)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Worker origin missing"))?;
    anyhow::ensure!(
        origin.parent_session_id == parent_id,
        "Worker parent mismatch"
    );
    let child_id = child.root_id().to_string();
    let mut attempts = HashMap::<_, Vec<_>>::new();
    for (_, attempt) in txn
        .get_store::<Table<TurnAttempt>>(super::TURN_ATTEMPTS_STORE)
        .await?
        .search(|_| true)
        .await?
    {
        attempts
            .entry(attempt.request_id.clone())
            .or_default()
            .push(attempt);
    }
    let mut outcomes = HashMap::<_, Vec<_>>::new();
    for (_, outcome) in txn
        .get_store::<Table<WorkerOutcome>>(OUTCOMES)
        .await?
        .search(|_| true)
        .await?
    {
        outcomes
            .entry((outcome.directive_id.clone(), outcome.attempt_id.clone()))
            .or_default()
            .push(outcome);
    }
    let mut results = Vec::with_capacity(turns.len());
    for spawn in turns {
        let candidates = attempts
            .get(&spawn.directive_id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        results.push(
            async {
                require_version(spawn.version)?;
                anyhow::ensure!(
                    origin.spawn_id == spawn.spawn_id && spawn.child_session_id == child_id,
                    "Worker origin mismatch"
                );
                let entries = txn.get_store::<Table<SessionEntry>>("entries").await?;
                anyhow::ensure!(
                    entries.get(spawn.directive_id.as_str()).await?.entry_type
                        == EntryType::Directive,
                    "Worker Directive missing"
                );
                let Some(attempt) = latest_attempt(candidates)? else {
                    return Ok(WorkerEvidence {
                        state: "not started; no attempt recorded",
                        result: None,
                        activity_at: None,
                    });
                };
                if attempt.status == super::TurnAttemptStatus::Completed {
                    let matches = outcomes
                        .get(&(spawn.directive_id.clone(), attempt.attempt_id.clone()))
                        .map(Vec::as_slice)
                        .unwrap_or_default();
                    let Some((outcome, result)) = resolve_outcome(&txn, attempt, matches).await?
                    else {
                        return Ok(WorkerEvidence {
                            state: "completed attempt; result unavailable",
                            result: None,
                            activity_at: None,
                        });
                    };
                    let state = match outcome.terminal {
                        WorkerTerminal::Reply => "completed",
                        WorkerTerminal::Failed => "failed",
                        WorkerTerminal::Cancelled => "cancelled (acknowledged)",
                        WorkerTerminal::NoReply => "completed without reply",
                    };
                    return Ok(WorkerEvidence {
                        state,
                        result,
                        activity_at: None,
                    });
                }
                let stops = entries
                    .search(|e| {
                        e.entry_type == EntryType::Cancel
                            && serde_json::from_str::<super::CancelRequest>(&e.content).is_ok_and(
                                |r| {
                                    r.request_id == spawn.directive_id
                                        && r.attempt_id == attempt.attempt_id
                                },
                            )
                    })
                    .await?;
                if !stops.is_empty() {
                    return Ok(WorkerEvidence {
                        state: "stop request recorded; outcome not recorded",
                        result: None,
                        activity_at: None,
                    });
                }
                let heartbeat = optional_row::<chrono::DateTime<chrono::Utc>>(
                    &txn,
                    super::TURN_ACTIVITY_STORE,
                    &attempt.attempt_id,
                )
                .await?;
                Ok(WorkerEvidence {
                    state: "outcome unknown",
                    result: None,
                    activity_at: Some(heartbeat.unwrap_or(attempt.started_at)),
                })
            }
            .await,
        );
    }
    Ok(results)
}

async fn optional_row<
    T: serde::de::DeserializeOwned + Serialize + Clone + Send + Sync + 'static,
>(
    txn: &Transaction,
    store: &str,
    key: &str,
) -> anyhow::Result<Option<T>> {
    match txn.get_store::<Table<T>>(store).await?.get(key).await {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(error.into()),
    }
}

async fn insert_once<
    T: serde::de::DeserializeOwned + Serialize + Clone + PartialEq + Send + Sync + 'static,
>(
    txn: &Transaction,
    store: &str,
    key: &str,
    value: T,
) -> anyhow::Result<()> {
    if let Some(old) = optional_row::<T>(txn, store, key).await? {
        anyhow::ensure!(old == value, "immutable Worker reference differs");
    } else {
        txn.get_store::<Table<T>>(store)
            .await?
            .set(key, value)
            .await?;
    }
    Ok(())
}

impl Session {
    #[cfg(test)]
    pub(crate) async fn prepare_worker_directive(
        child: &Database,
        parent: &Database,
        spawn_id: &str,
        directive: SessionEntry,
        linked: bool,
    ) -> anyhow::Result<TurnRequestId> {
        Self::prepare_worker_directive_with_contract(
            child, parent, spawn_id, directive, linked, None,
        )
        .await
    }

    /// Preparation is unindexed; no callback or execution authority is installed here.
    pub(crate) async fn prepare_worker_directive_with_contract(
        child: &Database,
        parent: &Database,
        spawn_id: &str,
        directive: SessionEntry,
        linked: bool,
        contract: Option<&crate::output_contract::Contract>,
    ) -> anyhow::Result<TurnRequestId> {
        anyhow::ensure!(
            directive.entry_type == EntryType::Directive,
            "Worker requires a Directive"
        );
        anyhow::ensure!(
            linked || contract.is_none(),
            "Structured output requires a recorded Worker invocation"
        );
        let txn = child.new_transaction().await?;
        let id = txn
            .get_store::<Table<SessionEntry>>("entries")
            .await?
            .insert(directive)
            .await?;
        crate::output_contract::stage(&txn, &id, contract).await?;
        if linked {
            insert_once(
                &txn,
                ORIGIN,
                "origin",
                WorkerOrigin {
                    version: VERSION,
                    parent_session_id: parent.root_id().to_string(),
                    spawn_id: spawn_id.into(),
                },
            )
            .await?;
        }
        txn.commit().await?;
        Ok(TurnRequestId::parse(id))
    }
}

pub(crate) async fn publish_spawn(
    parent: &Database,
    child: &Database,
    spawn_id: &str,
    directive_id: TurnRequestId,
    call: WorkerCallSite,
) -> anyhow::Result<()> {
    let spawn = WorkerSpawn {
        version: VERSION,
        spawn_id: spawn_id.into(),
        call,
        child_session_id: child.root_id().to_string(),
        directive_id,
    };
    let txn = parent.new_transaction().await?;
    anyhow::ensure!(
        spawns_in_txn(&txn)
            .await?
            .iter()
            .all(|old| old.spawn_id == spawn_id || old.call != spawn.call),
        "Worker invocation already references another child"
    );
    // Validate the exact recorded invocation in the same parent snapshot that
    // publishes the reference, not an opaque runtime key or a later turn.
    check_worker_spawn(parent, &txn, child, &spawn).await?;
    insert_once(&txn, SPAWNS, spawn_id, spawn).await?;
    txn.commit().await?;
    Ok(())
}

/// Both handles must already be authorized. This never opens, syncs or grants a DB.
/// Returns the canonical submitted Directive; parent previews are only requests.
pub async fn verify_worker_spawn(
    parent: &Database,
    child: &Database,
    spawn: &WorkerSpawn,
) -> anyhow::Result<SessionEntry> {
    let txn = parent.new_transaction().await?;
    let recorded: Option<WorkerSpawn> = optional_row(&txn, SPAWNS, &spawn.spawn_id).await?;
    let original =
        recorded.ok_or_else(|| anyhow::anyhow!("Worker relation not recorded in parent"))?;
    if original == *spawn {
        return check_worker_spawn(parent, &txn, child, spawn).await;
    }
    let index = WorkerTurns::read(&txn).await?;
    anyhow::ensure!(
        index
            .calls
            .get(&spawn.call)
            .is_some_and(|&i| index.turns[i] == *spawn),
        "Unknown Worker send"
    );
    check_native_call(&txn, &original.call, "spawn_worker").await?;
    check_native_call(&txn, &spawn.call, "worker_send").await?;
    let child_txn = child.new_transaction().await?;
    verify_worker_child_in_txn(parent, child, &child_txn, &original).await?;
    let directive = child_txn
        .get_store::<Table<SessionEntry>>("entries")
        .await?
        .get(spawn.directive_id.as_str())
        .await?;
    anyhow::ensure!(
        directive.entry_type == EntryType::Directive && directive.sender == spawn.call.agent,
        "Invalid Worker follow-up"
    );
    Ok(directive)
}

async fn check_worker_spawn(
    parent: &Database,
    parent_txn: &Transaction,
    child: &Database,
    spawn: &WorkerSpawn,
) -> anyhow::Result<SessionEntry> {
    let directive = verify_worker_child(parent, child, spawn).await?;
    check_native_call(parent_txn, &spawn.call, "spawn_worker").await?;
    Ok(directive)
}

/// Check the child half of a link already checked by `joinable_worker_spawns`.
pub(crate) async fn verify_worker_child(
    parent: &Database,
    child: &Database,
    spawn: &WorkerSpawn,
) -> anyhow::Result<SessionEntry> {
    let txn = child.new_transaction().await?;
    verify_worker_child_in_txn(parent, child, &txn, spawn).await
}

async fn verify_worker_child_in_txn(
    parent: &Database,
    child: &Database,
    child_txn: &Transaction,
    spawn: &WorkerSpawn,
) -> anyhow::Result<SessionEntry> {
    require_version(spawn.version)?;
    anyhow::ensure!(
        spawn.child_session_id == child.root_id().to_string(),
        "Worker child mismatch"
    );
    anyhow::ensure!(
        parent.root_id() != child.root_id(),
        "Worker cannot parent itself"
    );
    let origin = origin_in_txn(child_txn)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Worker origin missing"))?;
    anyhow::ensure!(
        origin.parent_session_id == parent.root_id().to_string()
            && origin.spawn_id == spawn.spawn_id,
        "Worker origin mismatch"
    );
    let directive = child_txn
        .get_store::<Table<SessionEntry>>("entries")
        .await?
        .get(spawn.directive_id.as_str())
        .await?;
    anyhow::ensure!(
        directive.entry_type == EntryType::Directive && directive.sender == spawn.call.agent,
        "Worker target is not a Directive from the caller"
    );
    Ok(directive)
}

async fn spawning_transcript(
    parent_txn: &Transaction,
    call: &WorkerCallSite,
) -> anyhow::Result<Vec<TurnTranscriptRecord>> {
    Ok(parent_txn
        .get_store::<Table<TurnTranscriptRecord>>(super::TURN_TRANSCRIPT_STORE)
        .await?
        .search(|r| r.request_id == call.request_id && r.attempt_id == call.attempt_id)
        .await?
        .into_iter()
        .map(|(_, record)| record)
        .collect())
}

async fn check_native_call(
    txn: &Transaction,
    site: &WorkerCallSite,
    tool: &str,
) -> anyhow::Result<()> {
    let records = spawning_transcript(txn, site).await?;
    check_native_call_in_records(&records, site, tool)
}

fn check_native_call_in_records(
    records: &[TurnTranscriptRecord],
    site: &WorkerCallSite,
    tool: &str,
) -> anyhow::Result<()> {
    let matches = records.iter().filter(|r| {
        r.identity.as_ref().is_some_and(|identity| identity.agent == site.agent && identity.execution_id == site.execution_id)
            && matches!(&r.message, TurnTranscriptMessage::ModelResponse { model_sequence, tool_calls, .. }
                if *model_sequence == site.model_sequence
                && tool_calls.get(site.call_index).is_some_and(|call| call.id == site.call_id && call.name == tool))
    }).count();
    anyhow::ensure!(
        matches == 1,
        "Worker requires one exact native spawning call"
    );
    Ok(())
}

/// Publish before committing the child transaction: its subscription may wake immediately.
pub(crate) async fn publish_send(
    parent: &Database,
    previous: &WorkerSpawn,
    send: &WorkerSpawn,
) -> anyhow::Result<()> {
    let txn = parent.new_transaction().await?;
    let index = WorkerTurns::read(&txn).await?;
    index.original_for_latest(previous)?;
    anyhow::ensure!(
        send.spawn_id == previous.spawn_id,
        "Worker send changes its original spawn"
    );
    let sequence = index.send_sequence(send)?;
    check_native_call(&txn, &send.call, "worker_send").await?;
    insert_once(
        &txn,
        SENDS,
        &send_key(&send.spawn_id, sequence),
        send.clone(),
    )
    .await?;
    txn.commit().await?;
    Ok(())
}

fn outcome_key(attempt: &str, execution: Option<&str>) -> String {
    // JSON tuple avoids delimiter collisions between opaque native identifiers.
    serde_json::to_string(&(attempt, execution)).expect("string tuple is serializable")
}

/// Called only inside completion's transaction, after inserting its final entry.
pub(crate) async fn complete_in_txn(
    txn: &Transaction,
    attempt: &TurnAttempt,
    execution: Option<&str>,
    final_entry: Option<(&TurnRequestId, &SessionEntry)>,
    transcript: Option<&TurnTranscriptRecord>,
) -> anyhow::Result<()> {
    if origin_in_txn(txn).await?.is_none() {
        return Ok(());
    }
    // Each reference names its Directive and native attempt. A later request
    // cannot overwrite the initial spawn's result.
    let entries = txn.get_store::<Table<SessionEntry>>("entries").await?;
    let request = entries.get(attempt.request_id.as_str()).await?;
    if request.entry_type != EntryType::Directive {
        return Ok(());
    }
    if let Some(record) = transcript {
        anyhow::ensure!(
            record.request_id == attempt.request_id
                && record.attempt_id == attempt.attempt_id
                && record
                    .identity
                    .as_ref()
                    .is_none_or(|identity| identity.execution_id.as_deref() == execution),
            "Worker terminal transcript identity mismatch"
        );
    }
    let terminal = if transcript.is_some_and(|r| r.message == TurnTranscriptMessage::Cancelled) {
        anyhow::ensure!(
            final_entry.is_some_and(|(_, entry)| entry.entry_type == EntryType::Error),
            "Worker cancellation requires its acknowledged final entry"
        );
        WorkerTerminal::Cancelled
    } else {
        match final_entry.map(|(_, e)| &e.entry_type) {
            Some(EntryType::Message) => WorkerTerminal::Reply,
            Some(EntryType::Error) => WorkerTerminal::Failed,
            None => WorkerTerminal::NoReply,
            _ => anyhow::bail!("invalid Worker terminal entry"),
        }
    };
    let key = outcome_key(&attempt.attempt_id, execution);
    // Completion is not replayable: even an identical-looking new final has a
    // different canonical row. Preserve the first committed reference.
    anyhow::ensure!(
        optional_row::<WorkerOutcome>(txn, OUTCOMES, &key)
            .await?
            .is_none(),
        "Worker outcome already recorded"
    );
    insert_once(
        txn,
        OUTCOMES,
        &key,
        WorkerOutcome {
            version: VERSION,
            directive_id: attempt.request_id.clone(),
            attempt_id: attempt.attempt_id.clone(),
            execution_id: execution.map(str::to_string),
            terminal,
            final_entry_id: final_entry.map(|(id, _)| id.clone()),
        },
    )
    .await
}

/// Coherent outcome and final-entry read. Missing/invalid references are errors,
/// never empty success. The caller chooses the native attempt/branch explicitly.
pub async fn worker_outcome(
    db: &Database,
    attempt: &str,
    execution: Option<&str>,
) -> anyhow::Result<Option<(WorkerOutcome, Option<SessionEntry>)>> {
    worker_outcome_in_txn(&db.new_transaction().await?, attempt, execution).await
}

/// Select by native attempt generation, not row order, timestamps or latest text.
/// Conflicting executions or missing terminal evidence remain unavailable.
pub async fn latest_worker_outcome(
    db: &Database,
    directive: &TurnRequestId,
) -> anyhow::Result<Option<(WorkerOutcome, Option<SessionEntry>)>> {
    latest_worker_outcome_in_txn(&db.new_transaction().await?, directive).await
}

/// Admission reads both exact child links and the prior completion from the
/// same snapshot as the next Directive. A no-reply outcome still has a floor.
pub(crate) async fn worker_completion_floor(
    parent: &Database,
    child: &Database,
    txn: &Transaction,
    original: &WorkerSpawn,
    previous: &WorkerSpawn,
) -> anyhow::Result<Option<chrono::DateTime<chrono::Utc>>> {
    let original_entry = verify_worker_child_in_txn(parent, child, txn, original).await?;
    let previous_entry = if previous == original {
        original_entry
    } else {
        verify_worker_child_in_txn(parent, child, txn, previous).await?
    };
    let Some((attempt, _, final_entry)) =
        latest_worker_completion(txn, &previous.directive_id).await?
    else {
        return Ok(None);
    };
    let completed_at = attempt
        .completed_at
        .ok_or_else(|| anyhow::anyhow!("Worker completion has no timestamp"))?;
    Ok(Some(completed_at.max(previous_entry.timestamp).max(
        final_entry.map_or(completed_at, |entry| entry.timestamp),
    )))
}

pub(crate) struct WorkerResult {
    pub outcome: WorkerOutcome,
    pub entry: Option<SessionEntry>,
    pub structured: Option<Result<serde_json::Value, &'static str>>,
}

pub(crate) async fn latest_worker_result(
    db: &Database,
    directive: &TurnRequestId,
) -> anyhow::Result<Option<WorkerResult>> {
    let txn = db.new_transaction().await?;
    let contract = crate::output_contract::read(&txn, directive.as_str()).await?;
    let Some((outcome, mut entry)) = latest_worker_outcome_in_txn(&txn, directive).await? else {
        return Ok(None);
    };
    let structured = contract.and_then(|contract| match outcome.terminal {
        WorkerTerminal::Reply | WorkerTerminal::NoReply => {
            let reply = entry.take();
            Some(contract.validate(reply.as_ref().map(|entry| entry.content.as_str())))
        }
        WorkerTerminal::Failed | WorkerTerminal::Cancelled => None,
    });
    Ok(Some(WorkerResult {
        outcome,
        entry,
        structured,
    }))
}

async fn latest_worker_outcome_in_txn(
    txn: &Transaction,
    directive: &TurnRequestId,
) -> anyhow::Result<Option<(WorkerOutcome, Option<SessionEntry>)>> {
    Ok(latest_worker_completion(txn, directive)
        .await?
        .map(|(_, outcome, entry)| (outcome, entry)))
}

async fn latest_worker_completion(
    txn: &Transaction,
    directive: &TurnRequestId,
) -> anyhow::Result<Option<(TurnAttempt, WorkerOutcome, Option<SessionEntry>)>> {
    let Some(attempt) = latest_attempt_in_txn(txn, directive).await? else {
        return Ok(None);
    };
    if attempt.status != super::TurnAttemptStatus::Completed {
        return Ok(None);
    }
    let (outcome, entry) = completed_outcome_in_txn(txn, &attempt)
        .await?
        .ok_or_else(|| anyhow::anyhow!("completed Worker has no committed outcome"))?;
    Ok(Some((attempt, outcome, entry)))
}

async fn latest_attempt_in_txn(
    txn: &Transaction,
    directive: &TurnRequestId,
) -> anyhow::Result<Option<TurnAttempt>> {
    let attempts = txn
        .get_store::<Table<TurnAttempt>>(super::TURN_ATTEMPTS_STORE)
        .await?
        .search(|a| a.request_id == *directive)
        .await?;
    let attempts: Vec<_> = attempts.into_iter().map(|(_, attempt)| attempt).collect();
    Ok(latest_attempt(&attempts)?.cloned())
}

fn latest_attempt(attempts: &[TurnAttempt]) -> anyhow::Result<Option<&TurnAttempt>> {
    let Some(generation) = attempts.iter().map(|a| a.generation).max() else {
        return Ok(None);
    };
    let mut selected = attempts.iter().filter(|a| a.generation == generation);
    let attempt = selected.next().expect("known generation");
    anyhow::ensure!(selected.next().is_none(), "conflicting Worker attempts");
    Ok(Some(attempt))
}

async fn completed_outcome_in_txn(
    txn: &Transaction,
    attempt: &TurnAttempt,
) -> anyhow::Result<Option<(WorkerOutcome, Option<SessionEntry>)>> {
    if attempt.status != super::TurnAttemptStatus::Completed {
        return Ok(None);
    }
    let outcomes = txn
        .get_store::<Table<WorkerOutcome>>(OUTCOMES)
        .await?
        .search(|o| o.directive_id == attempt.request_id && o.attempt_id == attempt.attempt_id)
        .await?;
    let outcomes: Vec<_> = outcomes.into_iter().map(|(_, outcome)| outcome).collect();
    resolve_outcome(txn, attempt, &outcomes).await
}

async fn resolve_outcome(
    txn: &Transaction,
    attempt: &TurnAttempt,
    outcomes: &[WorkerOutcome],
) -> anyhow::Result<Option<(WorkerOutcome, Option<SessionEntry>)>> {
    anyhow::ensure!(outcomes.len() <= 1, "conflicting Worker execution outcomes");
    let Some(outcome) = outcomes.first() else {
        return Ok(None);
    };
    worker_outcome_in_txn(txn, &attempt.attempt_id, outcome.execution_id.as_deref()).await
}

async fn worker_outcome_in_txn(
    txn: &Transaction,
    attempt: &str,
    execution: Option<&str>,
) -> anyhow::Result<Option<(WorkerOutcome, Option<SessionEntry>)>> {
    let Some(outcome): Option<WorkerOutcome> =
        optional_row(txn, OUTCOMES, &outcome_key(attempt, execution)).await?
    else {
        return Ok(None);
    };
    require_version(outcome.version)?;
    anyhow::ensure!(
        origin_in_txn(txn).await?.is_some(),
        "Worker outcome has no origin"
    );
    anyhow::ensure!(
        outcome.attempt_id == attempt && outcome.execution_id.as_deref() == execution,
        "Worker outcome identity mismatch"
    );
    let completed = txn
        .get_store::<Table<TurnAttempt>>(super::TURN_ATTEMPTS_STORE)
        .await?
        .get(attempt)
        .await?;
    anyhow::ensure!(
        completed.attempt_id == attempt
            && completed.request_id == outcome.directive_id
            && completed.status == super::TurnAttemptStatus::Completed,
        "Worker completion reference mismatch"
    );
    let entry = match &outcome.final_entry_id {
        Some(id) => Some(
            txn.get_store::<Table<SessionEntry>>("entries")
                .await?
                .get(id.as_str())
                .await?,
        ),
        None => None,
    };
    let valid = matches!(
        (&outcome.terminal, entry.as_ref().map(|e| &e.entry_type)),
        (WorkerTerminal::Reply, Some(EntryType::Message))
            | (
                WorkerTerminal::Failed | WorkerTerminal::Cancelled,
                Some(EntryType::Error)
            )
            | (WorkerTerminal::NoReply, None)
    );
    anyhow::ensure!(valid, "Worker terminal reference mismatch");
    Ok(Some((outcome, entry)))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod continuation_tests {
    use super::*;

    fn turn(child: usize, sequence: usize) -> WorkerSpawn {
        WorkerSpawn {
            version: VERSION,
            spawn_id: format!("spawn-{child:03}"),
            call: WorkerCallSite {
                request_id: TurnRequestId::parse("parent-request"),
                attempt_id: "attempt".into(),
                execution_id: None,
                agent: "parent-agent".into(),
                model_sequence: sequence as u64,
                call_index: child,
                call_id: format!("call-{child}-{sequence}"),
            },
            child_session_id: format!("child-{child:03}"),
            // Separate child databases may have the same Directive row keys.
            directive_id: TurnRequestId::parse(sequence.to_string()),
        }
    }

    #[test]
    fn reconstruct_worker_chains_in_storage_order() -> anyhow::Result<()> {
        let spawns: Vec<_> = (0..64).map(|child| turn(child, 0)).collect();
        let ordered: Vec<_> = (0..64)
            .flat_map(|child| (1..=32).map(move |seq| (seq, turn(child, seq))))
            .collect();
        let rows = ordered
            .iter()
            .rev()
            .map(|(seq, send)| (send_key(&send.spawn_id, *seq), send.clone()))
            .collect();
        let index = WorkerTurns::from_rows(spawns.clone(), rows)?;
        assert_eq!(index.turns[..spawns.len()], spawns);
        assert!(
            index.turns[spawns.len()..]
                .iter()
                .eq(ordered.iter().map(|(_, row)| row))
        );
        assert_eq!(index.original_for_latest(&turn(31, 32))?, &turn(31, 0));
        assert!(index.original_for_latest(&turn(31, 31)).is_err());
        assert_eq!(index.send_sequence(&turn(31, 33))?, 33);
        Ok(())
    }

    #[test]
    fn reconstruct_worker_chains_rejects_gaps_and_reused_keys() {
        let spawns = vec![turn(0, 0), turn(1, 0)];
        let send = turn(1, 1);
        let mut repeated_call = send.clone();
        repeated_call.call = spawns[0].call.clone();
        let mut repeated_directive = send.clone();
        repeated_directive.directive_id = spawns[1].directive_id.clone();
        for (sequence, invalid) in [(2, send), (1, repeated_call), (1, repeated_directive)] {
            let key = send_key(&invalid.spawn_id, sequence);
            assert!(WorkerTurns::from_rows(spawns.clone(), vec![(key, invalid)]).is_err());
        }
    }
}
