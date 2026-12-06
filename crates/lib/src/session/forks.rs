//! A completed-turn fork copies visible text, not an execution or a tree.
use super::{
    BridgeKind, EntryType, META_STORE, Session, SessionEntry, SessionMeta, SessionRegistry,
    SessionStatus, TURN_ATTEMPTS_STORE, TurnAttempt, TurnAttemptStatus, TurnRequestId,
    conversation::atom, history::accepted_frontier, transport::STORE_TRANSPORT_BINDINGS,
    try_read_meta_at, update_meta_on_db,
};
use crate::{
    agent_db::AgentDb,
    hosted_index::{DbEntry, HostedIndex},
    types::ConversationId,
};
use anyhow::{Context, ensure};
use eidetica::{
    Database, Snapshot,
    auth::{
        crypto::PublicKey,
        types::{DelegatedTreeRef, KeyStatus, Permission, PermissionBounds, SigKey},
    },
    entry::{Entry, ID},
    store::{DocStore, Table},
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

const ORIGIN_STORE: &str = "chat_fork_origin";
const SEED_SENDER: &str = "chat fork quotation";
const MAX_NATIVE_ENTRIES: usize = 2048;
const MAX_HISTORY_BYTES: usize = 8 * 1024 * 1024;
const MAX_SEED_BYTES: usize = 32 * 1024;
const NO_REPLY: &str = "No completed reply here; choose an earlier turn.";
const UNSUPPORTED: &str = "Fork needs an unshared local TUI chat and its ordinary home Agent route";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    pub parent: ID,
    pub settlement: ID,
    pub request: String,
    pub attempt: String,
    pub reply: String,
    pub seed: String,
}

/// In-memory plan shown to the operator. Confirmation proves it again from
/// storage; neither a UI row nor the visible text constitutes an authority.
#[derive(Debug)]
pub struct Preview {
    point: Origin,
    excerpt: String,
    source: Route,
}

impl Preview {
    pub fn excerpt(&self) -> &str {
        &self.excerpt
    }
}

#[derive(Debug, PartialEq)]
struct Route {
    operator: PublicKey,
    agent: DbEntry,
    host: Option<String>,
    ceiling: crate::grants::Grants,
    delegation: DelegatedTreeRef,
}

impl SessionRegistry {
    pub async fn preview_chat_fork(
        &self,
        parent: &str,
        reply: &str,
        agents: &HostedIndex,
    ) -> anyhow::Result<Preview> {
        let (_, db) = self.open_session(parent).await?;
        let (at, route) = self.fork_source(&db, agents).await?;
        let graph = native_prefix(&db, at.tips(), None).await?;
        let mut settlement = None;
        for entry in graph.values() {
            if let Some(data) = delta_bytes(entry, "entries")?
                && atom::decode_doc(data)?.get(reply).is_some()
            {
                ensure!(
                    settlement.replace(entry.id()).is_none(),
                    "Ambiguous reply: the same row was written more than once"
                );
            }
        }
        let settlement = settlement.context(NO_REPLY)?;
        db.new_transaction_at(&at)
            .await?
            .get_store::<Table<SessionEntry>>("entries")
            .await?
            .get(reply)
            .await
            .context(NO_REPLY)?;
        let graph = native_prefix(&db, std::slice::from_ref(&settlement), Some(&graph)).await?;
        let cut = Snapshot::from(vec![settlement.clone()]);
        let history = Session::history_at(&db, &cut).await?;
        history.require_legacy()?;
        // Check ordinary authority and route at the selected cut, not merely
        // the policy of the open tab. No selected text leaves this function
        // before these checks and the per-prefix proof below.
        check_route_at(&db, &cut, &route).await?;
        let mut point = Origin {
            parent: db.root_id().clone(),
            settlement,
            request: String::new(),
            attempt: String::new(),
            reply: reply.into(),
            seed: String::new(),
        };
        let excerpt =
            quote_prefix(&db, graph, &route, &mut point, history.entries().await?).await?;
        let (_, current) = self.fork_source(&db, agents).await?;
        ensure!(
            current == route,
            "Source audience or route changed; open a new preview"
        );
        Ok(Preview {
            point,
            excerpt,
            source: route,
        })
    }

    pub async fn create_chat_fork(
        &self,
        preview: Preview,
        agents: &HostedIndex,
    ) -> anyhow::Result<(ConversationId, Database)> {
        let mut confirmed = self
            .preview_chat_fork(
                &preview.point.parent.to_string(),
                &preview.point.reply,
                agents,
            )
            .await?;
        ensure!(
            confirmed.point == preview.point
                && confirmed.excerpt == preview.excerpt
                && confirmed.source == preview.source,
            "Source changed; open a new preview"
        );
        let child = {
            let mut user = self.user.lock().await;
            let mut settings = eidetica::crdt::Doc::new();
            settings.set("name", "session:tui-fork");
            user.create_database(settings, &confirmed.source.operator)
                .await?
        };
        let result = async {
            seed_child(&child, &mut confirmed).await?;
            self.publish_chat_fork(&child, &confirmed, agents).await
        }
        .await;
        let id = result.with_context(|| {
            format!(
                "Creation uncertain; check the session hub before trying again. Fork ID: {}",
                child.root_id()
            )
        })?;
        Ok((id, child))
    }

    async fn publish_chat_fork(
        &self,
        child: &Database,
        confirmed: &Preview,
        agents: &HostedIndex,
    ) -> anyhow::Result<ConversationId> {
        let (_, parent) = self
            .open_session(&confirmed.point.parent.to_string())
            .await?;
        let (_, current) = self.fork_source(&parent, agents).await?;
        ensure!(
            current == confirmed.source,
            "Source audience or route changed before publication"
        );
        let agent_db = self
            .open_agent_db(&current.agent.db_id, Some(&current.agent.pubkey))
            .await?
            .context(UNSUPPORTED)?;
        self.attach_agent_on_db(child, &current.agent, agent_db, current.delegation.clone())
            .await?;
        check_route_at(child, &accepted_frontier(child).await?, &current).await?;
        self.publish_prepared_session(child, "tui").await
    }

    async fn fork_source(
        &self,
        db: &Database,
        agents: &HostedIndex,
    ) -> anyhow::Result<(Snapshot, Route)> {
        let identity = db.auth_identity();
        ensure!(
            db.backend()?.local_engine().is_some(),
            "Fork is available only in the embedded TUI"
        );
        let operator = match identity {
            Some(SigKey::Direct { hint }) if !hint.is_global() => {
                hint.pubkey.clone().context(UNSUPPORTED)?
            }
            _ => anyhow::bail!(UNSUPPORTED),
        };
        ensure!(
            db.current_permission().await?.can_admin(),
            "Fork requires direct session Admin access"
        );
        let root = db.root_id().to_string();
        ensure!(
            self.list_sessions()
                .await?
                .iter()
                .any(|row| row.session_db_id == root
                    && row.bridge == BridgeKind::Tui
                    && row.status == SessionStatus::Active),
            "Fork needs an ordinary local TUI session"
        );
        let at = accepted_frontier(db).await?;
        let txn = db.new_transaction_at(&at).await?;
        ensure!(
            txn.get_store::<DocStore>(ORIGIN_STORE)
                .await?
                .get_all()
                .await?
                .is_empty(),
            "Nested forks are not supported"
        );
        let marker = txn.get_store::<DocStore>(META_STORE).await?;
        ensure!(
            marker.get_string("kind").await? == crate::db_kind::KIND_SESSION
                && marker.get_string("display_name").await? == "tui",
            "Fork needs an ordinary local TUI session"
        );
        let meta = try_read_meta_at(db, &at).await?;
        let [member] = meta.agents.as_slice() else {
            anyhow::bail!(UNSUPPORTED);
        };
        let agent = agents
            .find_by_id(&ID::parse(&member.db_id)?)
            .context(UNSUPPORTED)?;
        ensure!(
            agents.find_unique_by_name(&agent.display_name)?.as_ref() == Some(&agent)
                && self.agents.get(&agent.display_name).is_some()
                && agent.pubkey != operator
                && agent.display_name != "user"
                && agent.display_name != SEED_SENDER,
            "{UNSUPPORTED}"
        );
        let auth = txn.get_settings()?.auth_snapshot().await?;
        let delegation = auth.get_delegated_tree(&agent.db_id)?;
        let route = Route {
            operator,
            agent,
            host: meta.host_agent_db_id,
            ceiling: meta.capabilities,
            delegation,
        };
        check_route_at(db, &at, &route).await?;
        let agent_db = self
            .open_agent_db(&route.agent.db_id, Some(&route.agent.pubkey))
            .await?
            .context(UNSUPPORTED)?;
        ensure!(
            agent_db
                .find_session_ref(&root)
                .await?
                .is_some_and(|entry| entry.exposed_on.is_empty()),
            "Fork refuses a transport-bound or unlisted source"
        );
        check_agent_audience(&agent_db, &route).await?;
        Ok((at, route))
    }

    /// Re-open by the original root using this operator's existing key. A
    /// renamed parent is fine; no fallback to a catalog alias or ticket.
    pub async fn open_chat_fork_parent(&self, origin: &Origin) -> anyhow::Result<Database> {
        let (_, parent) = self.open_session(&origin.parent.to_string()).await?;
        parent
            .current_permission()
            .await
            .context("Parent access is unavailable")?;
        let current = accepted_frontier(&parent).await?;
        let txn = parent.new_transaction_at(&current).await?;
        let visible = txn
            .get_store::<Table<SessionEntry>>("entries")
            .await?
            .get(&origin.reply)
            .await
            .context("Parent fork point unavailable")?;
        let cut = Snapshot::from(vec![origin.settlement.clone()]);
        let history = Session::history_at(&parent, &cut).await?;
        history.require_legacy()?;
        let entry = parent.get_entry(&origin.settlement).await?;
        let (id, row, attempt) =
            completed_reply(&entry)?.context("Parent fork point unavailable")?;
        ensure!(
            id == origin.reply
                && attempt.attempt_id == origin.attempt
                && attempt.request_id.as_str() == origin.request
                && row.entry_type == EntryType::Message
                && row.routing.is_none()
                && same_history_row(&row, &visible),
            "Parent fork point unavailable"
        );
        Ok(parent)
    }
}

async fn seed_child(child: &Database, confirmed: &mut Preview) -> anyhow::Result<()> {
    Session::initialize_turn_schema(child).await?;
    crate::db_kind::write_marker(child, crate::db_kind::KIND_SESSION, "tui").await?;
    update_meta_on_db(child, |meta| {
        meta.capabilities = confirmed.source.ceiling.clone();
        meta.host_agent_db_id = confirmed.source.host.clone();
    })
    .await?;
    let txn = child.new_transaction().await?;
    confirmed.point.seed = txn
        .get_store::<Table<SessionEntry>>("entries")
        .await?
        .insert(SessionEntry {
            sender: SEED_SENDER.into(),
            content: confirmed.excerpt.clone(),
            timestamp: chrono::Utc::now(),
            entry_type: EntryType::Summary,
            metadata: None,
            routing: None,
        })
        .await?;
    txn.get_store::<DocStore>(ORIGIN_STORE)
        .await?
        .set_string("v1", serde_json::to_string(&confirmed.point)?)
        .await?;
    txn.commit().await?;
    Ok(())
}

// Native enumeration omits malformed children and the separate global key.
// Neither is an acceptable basis for proving a closed audience.
fn closed_audience(
    auth: &eidetica::auth::settings::AuthSettings,
    keys: usize,
    delegates: usize,
) -> anyhow::Result<bool> {
    use eidetica::crdt::doc::Value;
    let doc = auth.as_doc();
    let count = |field| match doc.get(field) {
        None => Some(0),
        Some(Value::Doc(entries)) => Some(entries.len()),
        _ => None,
    };
    Ok(doc
        .iter()
        .all(|(key, _)| matches!(key.as_str(), "keys" | "delegations"))
        && count("keys") == Some(keys)
        && auth.get_all_keys()?.len() == keys
        && count("delegations") == Some(delegates)
        && auth.get_all_delegated_trees()?.len() == delegates)
}

pub async fn read_origin(db: &Database, at: &Snapshot) -> anyhow::Result<Option<Origin>> {
    let txn = db.new_transaction_at(at).await?;
    let doc = txn
        .get_store::<DocStore>(ORIGIN_STORE)
        .await?
        .get_all()
        .await?;
    if doc.len() != 1 {
        return Ok(None);
    }
    Ok(doc
        .get("v1")
        .and_then(|value| value.as_text())
        .and_then(|text| serde_json::from_str(text).ok()))
}

async fn check_route_at(db: &Database, at: &Snapshot, route: &Route) -> anyhow::Result<()> {
    let meta = try_read_meta_at(db, at).await?;
    let [member] = meta.agents.as_slice() else {
        anyhow::bail!(UNSUPPORTED);
    };
    check_policy(&meta, route)?;
    ensure!(
        member.db_id == route.agent.db_id.to_string()
            && member.display_name == route.agent.display_name
            && member.home_pubkey.as_deref() == Some(route.agent.pubkey.to_string().as_str()),
        "{UNSUPPORTED}"
    );
    let txn = db.new_transaction_at(at).await?;
    ensure!(
        txn.get_store::<DocStore>(STORE_TRANSPORT_BINDINGS)
            .await?
            .get_all()
            .await?
            .is_empty(),
        "Fork refuses a transport-bound source"
    );
    let auth = txn.get_settings()?.auth_snapshot().await?;
    let keys = auth.get_all_keys()?;
    let permits = |key: &PublicKey, allowed: fn(Permission) -> bool| {
        keys.get(&key.to_string())
            .is_some_and(|k| matches!(k.status(), KeyStatus::Active) && allowed(*k.permissions()))
    };
    let delegates = auth.get_all_delegated_trees()?;
    ensure!(
        closed_audience(&auth, 2, 1)?
            && permits(&route.operator, |p| p.can_admin())
            && permits(&route.agent.pubkey, |p| p == Permission::Write(10))
            && delegates.get(&route.agent.db_id) == Some(&route.delegation)
            && route.delegation.tree.root == route.agent.db_id
            && !route.delegation.tree.tips.is_empty()
            && route.delegation.permission_bounds
                == (PermissionBounds {
                    max: Permission::Admin(0),
                    min: None
                }),
        "Fork refuses a shared session or an unproven delegation"
    );
    Ok(())
}

fn check_policy(meta: &SessionMeta, route: &Route) -> anyhow::Result<()> {
    ensure!(
        meta.agent_name.is_none()
            && meta.model.is_none()
            && meta.agent_models.is_empty()
            && meta.role_name.is_none()
            && meta.role_prompt.is_none()
            && meta.backend_name.is_none()
            && meta.backend_url.is_none()
            && meta.backend_key_ref.is_none()
            && meta.burst_budget_override.is_none()
            && meta.ambient_participation.is_none()
            && meta.capabilities == route.ceiling
            && meta.host_agent_db_id == route.host
            && route
                .host
                .as_ref()
                .is_none_or(|id| id == &route.agent.db_id.to_string()),
        "Fork cannot preserve this session's historical or current route and capabilities"
    );
    Ok(())
}

async fn check_agent_audience(agent: &AgentDb, route: &Route) -> anyhow::Result<()> {
    let db = agent.database();
    let at = accepted_frontier(db).await?;
    let pin = Snapshot::from(route.delegation.tree.tips.clone());
    Session::require_accepted_history_frontier(db, &pin).await?;
    for snapshot in [&at, &pin] {
        let txn = db.new_transaction_at(snapshot).await?;
        let auth = txn.get_settings()?.auth_snapshot().await?;
        let keys = auth.get_all_keys()?;
        ensure!(
            closed_audience(&auth, 1, 0)?
                && keys
                    .get(&route.agent.pubkey.to_string())
                    .is_some_and(
                        |k| matches!(k.status(), KeyStatus::Active) && k.permissions().can_admin()
                    ),
            "Fork refuses an Agent DB with another keyholder or delegation"
        );
    }
    ensure!(
        crate::db_kind::read_agent_home_pubkey(db).await.as_ref() == Some(&route.agent.pubkey),
        "Fork Agent is not on this home peer"
    );
    Ok(())
}

async fn native_prefix(
    db: &Database,
    tips: &[ID],
    known: Option<&HashMap<ID, Entry>>,
) -> anyhow::Result<HashMap<ID, Entry>> {
    let mut stack = tips.to_vec();
    let mut graph = HashMap::new();
    let mut bytes = 0usize;
    while let Some(id) = stack.pop() {
        if graph.contains_key(&id) {
            continue;
        }
        ensure!(
            graph.len() < MAX_NATIVE_ENTRIES,
            "Fork history exceeds the lookup limit"
        );
        let entry = match known {
            Some(entries) => entries.get(&id).context("Incomplete fork history")?.clone(),
            None => db.get_entry(&id).await?,
        };
        for store in entry.subtrees() {
            if let Some(data) = delta_bytes(&entry, &store)? {
                bytes = bytes.saturating_add(data.len());
            }
        }
        ensure!(
            bytes <= MAX_HISTORY_BYTES,
            "Fork history exceeds the lookup byte limit"
        );
        stack.extend(entry.parents()?);
        graph.insert(id, entry);
    }
    Ok(graph)
}

fn delta_bytes<'a>(entry: &'a Entry, store: &str) -> anyhow::Result<Option<&'a [u8]>> {
    match entry.data(store) {
        Ok(data) => Ok(Some(data)),
        // Read-only Store participation can record parents without a delta.
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(error.into()),
    }
}

// Table rows are serialized text children. Inspect immutable deltas to prove
// in-Entry completion, reject rewrites/deletions, and avoid timestamp ordering.
fn rows<T: serde::de::DeserializeOwned>(
    entry: &Entry,
    store: &str,
) -> anyhow::Result<Vec<(String, T)>> {
    let Some(data) = delta_bytes(entry, store)? else {
        return Ok(vec![]);
    };
    let delta = atom::decode_doc(data)?;
    let envelope = serde_json::to_value(&delta)?;
    ensure!(
        !delta.is_atomic()
            && envelope
                .get("children")
                .and_then(serde_json::Value::as_object)
                .map(|v| v.len())
                == Some(delta.len()),
        "Fork refuses replaced or deleted history"
    );
    delta
        .iter()
        .map(|(key, raw)| {
            Ok((
                key.clone(),
                atom::decode(raw.as_text().context("Invalid history row")?)?,
            ))
        })
        .collect()
}

fn completed_reply(entry: &Entry) -> anyhow::Result<Option<(String, SessionEntry, TurnAttempt)>> {
    let attempts: Vec<(String, TurnAttempt)> = rows(entry, TURN_ATTEMPTS_STORE)?;
    let [(attempt_id, attempt)] = attempts.as_slice() else {
        return Ok(None);
    };
    if attempt.status != TurnAttemptStatus::Completed
        || attempt.completed_at.is_none()
        || &attempt.attempt_id != attempt_id
    {
        return Ok(None);
    }
    let mut finals = rows::<SessionEntry>(entry, "entries")?;
    if finals.len() != 1 {
        return Ok(None);
    }
    let (id, final_row) = finals.pop().unwrap();
    ensure!(
        final_row
            .metadata
            .as_ref()
            .and_then(|meta| meta.turn_attempt_id.as_ref())
            .is_none_or(|id| id == attempt_id),
        "Reply does not belong to the settled attempt"
    );
    Ok(Some((id, final_row, attempt.clone())))
}

// Only compare fields used by the proof. Private provider metadata is not
// part of the quotation or a coordinate used for navigation.
fn same_history_row(a: &SessionEntry, b: &SessionEntry) -> bool {
    fn attempt_id(row: &SessionEntry) -> Option<&str> {
        row.metadata.as_ref()?.turn_attempt_id.as_deref()
    }
    a.sender == b.sender
        && a.entry_type == b.entry_type
        && a.content == b.content
        && a.timestamp == b.timestamp
        && a.routing == b.routing
        && a.metadata.is_some() == b.metadata.is_some()
        && attempt_id(a) == attempt_id(b)
}

async fn quote_prefix(
    db: &Database,
    graph: HashMap<ID, Entry>,
    route: &Route,
    point: &mut Origin,
    visible: Vec<(TurnRequestId, SessionEntry)>,
) -> anyhow::Result<String> {
    let mut graph: Vec<_> = graph.into_iter().collect();
    graph.sort_unstable_by_key(|(_, entry)| entry.height());
    let mut ordered = Vec::new();
    let mut rank = HashMap::new();
    let mut pending: Option<String> = None;
    let mut completed = Vec::new();
    // Main ancestry can observe a Store contribution without consuming it.
    // Count only confirmed rows at the selected Store frontier; disagreement
    // with any native insert means this is not an ordinary serial prefix.
    let mut visible: HashMap<_, _> = visible.into_iter().collect();
    for (id, entry) in graph {
        let previous = entry
            .parents()?
            .iter()
            .filter_map(|p| rank.get(p).copied())
            .max()
            .unwrap_or(0);
        let mut after = previous;
        if entry.in_subtree(super::SESSION_COMMAND_RESULTS_STORE) {
            let results =
                rows::<super::SessionCommandResult>(&entry, super::SESSION_COMMAND_RESULTS_STORE)?;
            ensure!(
                !results.iter().any(|(_, result)| matches!(
                    result.outcome,
                    super::SessionCommandOutcome::Compact { .. }
                )),
                "Fork refuses compacted history"
            );
        }
        if previous > 0
            && [
                META_STORE,
                eidetica::constants::SETTINGS,
                STORE_TRANSPORT_BINDINGS,
            ]
            .iter()
            .any(|store| entry.data(store).is_ok())
        {
            check_route_at(db, &Snapshot::from(vec![id.clone()]), route).await?;
        }
        let inserts = rows::<SessionEntry>(&entry, "entries")?;
        for (key, row) in inserts {
            let effective = visible
                .remove(&TurnRequestId::parse(&key))
                .context("Native row not visible at the selected cut")?;
            ensure!(
                same_history_row(&row, &effective),
                "Native row changed at the selected cut"
            );
            ensure!(row.routing.is_none(), "Fork refuses transport history");
            match row.entry_type {
                EntryType::Message => {}
                EntryType::ToolCall
                | EntryType::ToolResult
                | EntryType::Ack
                | EntryType::ApprovalRequest
                | EntryType::ApprovalDecision
                | EntryType::TurnContext
                | EntryType::Cancel => continue,
                _ => {
                    anyhow::bail!("Fork needs an uncompacted prefix of successful local exchanges")
                }
            }
            ensure!(
                previous == ordered.len() && after == previous && !row.content.trim().is_empty(),
                "Fork refuses an ambiguous or interleaved prefix"
            );
            check_route_at(db, &Snapshot::from(vec![id.clone()]), route).await?;
            let signer = &entry.auth().key;
            ensure!(
                uuid::Uuid::parse_str(&key).is_ok(),
                "Fork refuses a malformed dialogue row ID"
            );
            if row.sender == "user"
                && row.metadata.is_none()
                && *signer == SigKey::from_pubkey(&route.operator)
            {
                ensure!(
                    pending.replace(key).is_none()
                        && delta_bytes(&entry, TURN_ATTEMPTS_STORE)?.is_none(),
                    "Fork refuses an interleaved request"
                );
                ordered.push(("user", row.content));
            } else if row.sender == route.agent.display_name
                && (*signer == SigKey::from_pubkey(&route.operator)
                    || *signer == SigKey::from_pubkey(&route.agent.pubkey))
            {
                let (reply, _, attempt) = completed_reply(&entry)?.context(NO_REPLY)?;
                let parents = Snapshot::from(entry.parents()?);
                let start = db
                    .new_transaction_at(&parents)
                    .await?
                    .get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
                    .await?
                    .get(&attempt.attempt_id)
                    .await
                    .context("Fork attempt has no accepted start")?;
                ensure!(
                    start
                        == (TurnAttempt {
                            status: TurnAttemptStatus::Started,
                            completed_at: None,
                            ..attempt.clone()
                        }),
                    "Fork attempt does not match its accepted start"
                );
                ensure!(
                    reply == key && pending.take().as_deref() == Some(attempt.request_id.as_str()),
                    "Reply does not settle this local request"
                );
                if id == point.settlement && key == point.reply {
                    point.request = attempt.request_id.as_str().into();
                    point.attempt = attempt.attempt_id.clone();
                }
                completed.push(attempt);
                ordered.push(("assistant", row.content));
            } else {
                anyhow::bail!("Fork refuses a non-local or unidentified speaker");
            }
            after += 1;
        }
        rank.insert(id, after);
    }
    ensure!(
        visible.is_empty() && !point.request.is_empty() && pending.is_none(),
        "{NO_REPLY}"
    );
    let cut = db
        .new_transaction_at(&Snapshot::from(vec![point.settlement.clone()]))
        .await?;
    let attempts = cut
        .get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
        .await?
        .search(|_| true)
        .await?;
    let states = super::index_attempt_states(attempts, &HashSet::new());
    for attempt in completed {
        ensure!(states.get(&TurnRequestId::parse(attempt.request_id.as_str())).is_some_and(|state|
            matches!(state, super::TurnRequestState::Completed { attempt_id } if attempt_id == &attempt.attempt_id)), "Fork refuses an ambiguous attempt");
    }
    let excerpt = ordered
        .into_iter()
        .map(|pair| serde_json::to_string(&pair))
        .collect::<Result<Vec<_>, _>>()?
        .join("\n");
    ensure!(
        excerpt.len() <= MAX_SEED_BYTES,
        "Fork quotation is larger than 32 KiB"
    );
    Ok(excerpt)
}

#[cfg(all(test, unix))]
mod tests;
