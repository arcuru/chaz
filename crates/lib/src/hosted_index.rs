//! In-memory peer-local indices of hosted Agent and Memory Bank DBs.
//!
//! Derived in-memory cache built once at startup by walking
//! `eidetica::AccountSession::databases()` — eidetica's authoritative list of
//! every DB the user holds keys for. Each entry's `meta.kind` marker (see
//! [`crate::db_kind`]) tells the walker which bucket the entry belongs in.
//!
//! Why in-memory: routing reads hit this on every session entry, and
//! "ownership = key possession" means the source of truth is already
//! eidetica's key store. Mirroring it into the group DB's `agents` /
//! `memory_banks` DocStores added a second source that could drift; an
//! in-memory cache built from eidetica's list at boot can't.
//!
//! The cache is mutable at runtime: `/agent new`, `/agent delete`,
//! `/memory new`, `/memory delete`, `/agent import`, `/memory import` all
//! call `register` / `unregister` to keep the cache in sync without
//! restarting. Cross-peer sync of *new* keys mid-runtime is not handled
//! here — same gap as the prior `DbRegistry` mirror.

use crate::agent_db::agent_db_name;
use crate::db_kind::{KIND_AGENT, read_marker};
use anyhow::{Context, ensure};
use eidetica::auth::crypto::PublicKey;
use eidetica::entry::ID;
use eidetica::{AccountSession, Database};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use tracing::{debug, info, warn};

/// Work performed while assembling a targeted hosted index. Kept explicit so
/// service-backed regression tests can prove unrelated history does not add DB
/// opens without relying on wall-clock timing.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TargetedBuildStats {
    pub tracked_catalog_reads: usize,
    pub agent_database_opens: usize,
    /// Roots checked under the requested agents' keys, but not loaded as agents.
    pub non_agent_candidate_opens: usize,
}

/// One row in a hosted-DBs index. Same shape for agents and memory banks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DbEntry {
    pub db_id: ID,
    pub display_name: String,
    pub pubkey: PublicKey,
}

/// Peer-local in-memory index of hosted entity DBs of one kind (agents OR
/// memory banks). Cheap to clone (`Arc` over the inner state).
#[derive(Clone)]
pub struct HostedIndex {
    /// Used only in log messages (e.g. "agent", "bank").
    label: &'static str,
    inner: Arc<RwLock<Inner>>,
}

#[derive(Default)]
struct Inner {
    by_id: HashMap<ID, DbEntry>,
    by_name: HashMap<String, DbEntry>,
    by_pubkey: HashMap<PublicKey, DbEntry>,
}

impl HostedIndex {
    pub fn empty(label: &'static str) -> Self {
        Self {
            label,
            inner: Arc::new(RwLock::new(Inner::default())),
        }
    }

    /// Insert or overwrite an entry. Keyed by `db_id` across all three maps;
    /// if a stale entry with the same `db_id` exists, its old `display_name`
    /// and `pubkey` indices are evicted before the new ones go in.
    pub fn register(&self, entry: DbEntry) {
        let mut inner = self.inner.write().expect("HostedIndex lock poisoned");
        if let Some(prev) = inner.by_id.get(&entry.db_id).cloned() {
            inner.by_name.remove(&prev.display_name);
            inner.by_pubkey.remove(&prev.pubkey);
        }
        inner.by_id.insert(entry.db_id.clone(), entry.clone());
        inner
            .by_name
            .insert(entry.display_name.clone(), entry.clone());
        inner.by_pubkey.insert(entry.pubkey.clone(), entry.clone());
        debug!(
            kind = self.label,
            name = %entry.display_name,
            db_id = %entry.db_id,
            "Registered in hosted index"
        );
    }

    /// Remove an entry by `db_id`. Missing entries are silently ignored.
    pub fn unregister(&self, db_id: &ID) {
        let mut inner = self.inner.write().expect("HostedIndex lock poisoned");
        if let Some(entry) = inner.by_id.remove(db_id) {
            inner.by_name.remove(&entry.display_name);
            inner.by_pubkey.remove(&entry.pubkey);
            debug!(kind = self.label, db_id = %db_id, "Unregistered from hosted index");
        }
    }

    pub fn find_by_id(&self, db_id: &ID) -> Option<DbEntry> {
        self.inner
            .read()
            .expect("HostedIndex lock poisoned")
            .by_id
            .get(db_id)
            .cloned()
    }

    pub fn find_by_name(&self, name: &str) -> Option<DbEntry> {
        self.inner
            .read()
            .expect("HostedIndex lock poisoned")
            .by_name
            .get(name)
            .cloned()
    }

    /// Administrative lookups that cannot pick a name collision's routing winner.
    pub(crate) fn entries_named(&self, name: &str) -> Vec<DbEntry> {
        self.inner
            .read()
            .expect("HostedIndex lock poisoned")
            .by_id
            .values()
            .filter(|entry| entry.display_name == name)
            .cloned()
            .collect()
    }

    /// Bridge routing must not pick a winner between distinct roots sharing a name.
    pub fn find_unique_by_name(&self, name: &str) -> anyhow::Result<Option<DbEntry>> {
        let inner = self.inner.read().expect("HostedIndex lock poisoned");
        let mut matches = inner
            .by_id
            .values()
            .filter(|entry| entry.display_name == name);
        let first = matches.next();
        ensure!(
            matches.next().is_none(),
            "multiple hosted {} databases named {name:?}",
            self.label
        );
        Ok(first.cloned())
    }

    pub fn find_by_pubkey(&self, pubkey: &PublicKey) -> Option<DbEntry> {
        self.inner
            .read()
            .expect("HostedIndex lock poisoned")
            .by_pubkey
            .get(pubkey)
            .cloned()
    }

    pub fn list(&self) -> Vec<DbEntry> {
        self.inner
            .read()
            .expect("HostedIndex lock poisoned")
            .by_id
            .values()
            .cloned()
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn len(&self) -> usize {
        self.inner
            .read()
            .expect("HostedIndex lock poisoned")
            .by_id
            .len()
    }
}

/// Walk `user.databases()`, classify each tracked DB by its `meta.kind`
/// marker, and return a fully populated `(agents, memory_banks,
/// skill_banks)` triple. Anything without a recognized marker
/// (chaz_group, chaz_peer, sessions, pre-Stage-4 DBs) is skipped.
///
/// O(n) DB opens — fine at chaz scale (dozens of agents/banks). If the
/// installation grows past that, eidetica's `TrackedDatabase` could carry a
/// `properties` map so we read everything off the user's own catalog
/// without opening each DB.
pub async fn build_from_user(
    user: &AccountSession,
) -> anyhow::Result<(HostedIndex, HostedIndex, HostedIndex)> {
    build_excluding_sessions(user, &HashSet::new()).await
}

pub(crate) async fn build_excluding_sessions(
    user: &AccountSession,
    sessions: &HashSet<ID>,
) -> anyhow::Result<(HostedIndex, HostedIndex, HostedIndex)> {
    let agents = HostedIndex::empty("agent");
    let memory_banks = HostedIndex::empty("memory_bank");
    let skill_banks = HostedIndex::empty("skill_bank");

    let tracked = user.databases().await?;
    for td in tracked {
        if sessions.contains(&td.database_id) {
            continue;
        }
        let database = match user
            .open_database_with_key(&td.database_id, &td.key_id)
            .await
        {
            Ok(db) => db,
            Err(e) => {
                warn!(db_id = %td.database_id, "Skipping tracked DB: open failed: {e}");
                continue;
            }
        };
        debug!(db_id = %td.database_id, "Opened tracked DB for hosted discovery");
        let Some((kind, marker_name)) = crate::db_kind::read_marker(&database).await else {
            continue;
        };
        let display_name = if marker_name.is_empty() {
            user.key_display_name(&td.key_id)
                .map(|s| s.to_string())
                .unwrap_or_default()
        } else {
            marker_name
        };
        let entry = DbEntry {
            db_id: td.database_id.clone(),
            display_name,
            pubkey: td.key_id.clone(),
        };
        match kind.as_str() {
            crate::db_kind::KIND_AGENT => agents.register(entry),
            crate::db_kind::KIND_BANK => memory_banks.register(entry),
            crate::db_kind::KIND_SKILL_BANK => skill_banks.register(entry),
            crate::db_kind::KIND_SESSION => {} // Sessions aren't cached here.
            crate::db_kind::KIND_BRIDGE => {}  // Bridge settings — holds credentials; not hosted.
            other => {
                warn!(db_id = %td.database_id, kind = %other, "Unknown entity kind, skipping");
            }
        }
    }

    info!(
        agents = agents.len(),
        memory_banks = memory_banks.len(),
        skill_banks = skill_banks.len(),
        "Built hosted indices from user.databases()"
    );

    Ok((agents, memory_banks, skill_banks))
}

/// Build the hosted indices needed by one selected (or newly-created)
/// session. Explicit agent references come from `SessionMeta`; `agent_names`
/// are the configured defaults used when the session does not exist yet.
///
/// Unlike [`build_from_user`], this doesn't walk every tracked DB. Selected
/// session references already carry their IDs. Default names use the tracked
/// catalog to narrow the search to roots using the corresponding agent keys;
/// the keys can also be used on sessions, so each candidate must be checked.
pub async fn build_targeted(
    user: &AccountSession,
    explicit_agents: &[(ID, String)],
    agent_names: &[String],
) -> anyhow::Result<(HostedIndex, HostedIndex, HostedIndex, TargetedBuildStats)> {
    let agents = HostedIndex::empty("agent");
    let memory_banks = HostedIndex::empty("memory_bank");
    let skill_banks = HostedIndex::empty("skill_bank");
    let stats = extend_targeted(
        user,
        explicit_agents,
        agent_names,
        &agents,
        &memory_banks,
        &skill_banks,
    )
    .await?;

    Ok((agents, memory_banks, skill_banks, stats))
}

/// Add one session's entities to already-live hosted indices. This is used
/// when the TUI opens another session after startup; the indices are shared by
/// the server and extensions, so the selected session becomes usable without
/// rebuilding from every tracked DB.
pub async fn extend_targeted(
    user: &AccountSession,
    explicit_agents: &[(ID, String)],
    agent_names: &[String],
    agents: &HostedIndex,
    memory_banks: &HostedIndex,
    skill_banks: &HostedIndex,
) -> anyhow::Result<TargetedBuildStats> {
    let mut stats = TargetedBuildStats::default();
    let mut targeted_agents: Vec<(DbEntry, Database)> = Vec::new();

    for (db_id, display_name) in explicit_agents {
        if let Some(pubkey) = user.find_key(db_id)? {
            let entry = DbEntry {
                db_id: db_id.clone(),
                display_name: display_name.clone(),
                pubkey,
            };
            let db = user.open_database_with_key(db_id, &entry.pubkey).await?;
            targeted_agents.push((entry, db));
        }
    }

    if targeted_agents.is_empty() && !agent_names.is_empty() {
        let tracked = user.databases().await?;
        stats.tracked_catalog_reads = 1;
        for name in agent_names {
            let db_name = agent_db_name(name);
            let keys = user.find_keys_by_display_name(&db_name);
            let mut selected = None;
            for td in tracked.iter().filter(|td| keys.contains(&td.key_id)) {
                let db = user
                    .open_database_with_key(&td.database_id, &td.key_id)
                    .await
                    .with_context(|| {
                        format!(
                            "cannot resolve agent {name:?}: tracked database {} is unavailable",
                            td.database_id
                        )
                    })?;
                debug!(db_id = %td.database_id, "Opened DB for named Agent discovery");
                if db.get_name().await? != db_name {
                    stats.non_agent_candidate_opens += 1;
                    continue;
                }
                ensure!(
                    read_marker(&db).await.is_some_and(
                        |(kind, display_name)| kind == KIND_AGENT && display_name == *name
                    ),
                    "cannot resolve agent {name:?}: database {} has missing or conflicting agent metadata",
                    td.database_id
                );
                ensure!(
                    selected.is_none(),
                    "multiple hosted agent databases named {name:?}"
                );
                let entry = DbEntry {
                    db_id: td.database_id.clone(),
                    display_name: name.clone(),
                    pubkey: td.key_id.clone(),
                };
                selected = Some((entry, db));
            }
            targeted_agents.extend(selected);
        }
    }

    for (entry, db) in targeted_agents {
        agents.register(entry);
        stats.agent_database_opens += 1;
        let agent_db = crate::agent_db::AgentDb::from_database(db);
        // Targeted discovery must expose the same hosted default bank as a
        // full restart, without treating an unsynced locator as a local bank.
        if let Ok(Some(db_id)) = agent_db.default_memory_bank_id().await
            && let Some(pubkey) = user.find_key(&db_id)?
            && let Ok(bank) = user.open_database_with_key(&db_id, &pubkey).await
            && let Some((kind, display_name)) = read_marker(&bank).await
            && kind == crate::db_kind::KIND_BANK
        {
            memory_banks.register(DbEntry {
                db_id,
                display_name,
                pubkey,
            });
        }
        for bank in agent_db.list_memory_banks().await.unwrap_or_default() {
            let Ok(db_id) = ID::parse(&bank.db_id) else {
                continue;
            };
            if let Some(pubkey) = user.find_key(&db_id)? {
                memory_banks.register(DbEntry {
                    db_id,
                    display_name: bank.name,
                    pubkey,
                });
            }
        }
        for bank in agent_db.list_skill_banks().await.unwrap_or_default() {
            let Ok(db_id) = ID::parse(&bank.db_id) else {
                continue;
            };
            if let Some(pubkey) = user.find_key(&db_id)? {
                skill_banks.register(DbEntry {
                    db_id,
                    display_name: bank.name,
                    pubkey,
                });
            }
        }
    }

    info!(
        agents = agents.len(),
        memory_banks = memory_banks.len(),
        skill_banks = skill_banks.len(),
        tracked_catalog_reads = stats.tracked_catalog_reads,
        agent_database_opens = stats.agent_database_opens,
        non_agent_candidate_opens = stats.non_agent_candidate_opens,
        "Built targeted hosted indices"
    );

    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_db::{AgentDbConfig, AgentMeta, create_agent_db};
    use crate::memory_bank_db::{MemoryBankMeta, create_memory_bank};
    use eidetica::backend::database::InMemory;
    use eidetica::{Instance, NewAccount};

    async fn fresh_user() -> (Instance, eidetica::AccountSession) {
        let (instance, user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("t", "test-password"),
        )
        .await
        .unwrap();
        (instance, user)
    }

    #[tokio::test]
    async fn register_then_lookup_round_trip() {
        let index = HostedIndex::empty("agent");
        let (_inst, mut user) = fresh_user().await;
        let cfg = AgentDbConfig::default();
        let meta = AgentMeta {
            display_name: Some("alpha".into()),
            ..Default::default()
        };
        let (db, pubkey) = create_agent_db(&mut user, "alpha", &cfg, &meta)
            .await
            .unwrap();
        let entry = DbEntry {
            db_id: db.id(),
            display_name: "alpha".into(),
            pubkey: pubkey.clone(),
        };
        index.register(entry.clone());

        assert_eq!(index.find_by_id(&db.id()), Some(entry.clone()));
        assert_eq!(index.find_by_name("alpha"), Some(entry.clone()));
        assert_eq!(index.find_by_pubkey(&pubkey), Some(entry));
        assert_eq!(index.len(), 1);
    }

    #[tokio::test]
    async fn unregister_evicts_all_three_keys() {
        let index = HostedIndex::empty("agent");
        let (_inst, mut user) = fresh_user().await;
        let cfg = AgentDbConfig::default();
        let meta = AgentMeta {
            display_name: Some("alpha".into()),
            ..Default::default()
        };
        let (db, pubkey) = create_agent_db(&mut user, "alpha", &cfg, &meta)
            .await
            .unwrap();
        index.register(DbEntry {
            db_id: db.id(),
            display_name: "alpha".into(),
            pubkey: pubkey.clone(),
        });
        index.unregister(&db.id());
        assert!(index.find_by_id(&db.id()).is_none());
        assert!(index.find_by_name("alpha").is_none());
        assert!(index.find_by_pubkey(&pubkey).is_none());
    }

    #[tokio::test]
    async fn build_from_user_classifies_by_kind() {
        let (_inst, mut user) = fresh_user().await;
        let cfg = AgentDbConfig::default();
        let agent_meta = AgentMeta {
            display_name: Some("alpha".into()),
            ..Default::default()
        };
        let _ = create_agent_db(&mut user, "alpha", &cfg, &agent_meta)
            .await
            .unwrap();
        let mbank_meta = MemoryBankMeta {
            display_name: Some("patrick".into()),
            ..Default::default()
        };
        let _ = create_memory_bank(&mut user, "patrick", &mbank_meta)
            .await
            .unwrap();
        let sbank_meta = crate::skill_bank_db::SkillBankMeta {
            display_name: Some("devops".into()),
            ..Default::default()
        };
        let _ = crate::skill_bank_db::create_skill_bank(&mut user, "devops", &sbank_meta)
            .await
            .unwrap();

        let (agents, memory_banks, skill_banks) = build_from_user(&user).await.unwrap();
        assert_eq!(agents.len(), 1);
        assert_eq!(memory_banks.len(), 2); // The agent default plus the named bank.
        assert_eq!(skill_banks.len(), 1);
        assert!(agents.find_by_name("alpha").is_some());
        assert!(memory_banks.find_by_name("patrick").is_some());
        assert!(skill_banks.find_by_name("devops").is_some());
    }

    #[tokio::test]
    async fn targeted_build_opens_only_selected_agents_as_history_grows() {
        let (_inst, mut user) = fresh_user().await;
        let mut selected = None;
        for name in ["selected", "unrelated-a", "unrelated-b", "unrelated-c"] {
            let (db, _) = create_agent_db(
                &mut user,
                name,
                &AgentDbConfig::default(),
                &AgentMeta {
                    display_name: Some(name.into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            if name == "selected" {
                selected = Some(db.id());
            }
        }
        for n in 0..32 {
            let mut settings = eidetica::crdt::Doc::new();
            settings.set("name", format!("session:{n}").as_str());
            let key = user.get_default_key().unwrap();
            let db = user.create_database(settings, &key).await.unwrap();
            crate::db_kind::write_marker(&db, crate::db_kind::KIND_SESSION, "history")
                .await
                .unwrap();
        }

        let selected = selected.unwrap();
        let explicit = vec![(selected.clone(), "selected".to_string())];
        let (agents, banks, _, stats) = build_targeted(&user, &explicit, &[]).await.unwrap();
        assert_eq!(banks.len(), 1);
        assert!(
            banks
                .find_by_name(&format!("default-memory-{selected}"))
                .is_some()
        );

        assert_eq!(agents.len(), 1);
        assert!(agents.find_by_id(&selected).is_some());
        assert_eq!(stats.tracked_catalog_reads, 0);
        assert_eq!(stats.agent_database_opens, 1);
    }

    #[tokio::test]
    async fn targeted_build_resolves_new_session_default_with_one_entity_open() {
        let (_inst, mut user) = fresh_user().await;
        for name in ["selected", "unrelated-a", "unrelated-b"] {
            create_agent_db(
                &mut user,
                name,
                &AgentDbConfig::default(),
                &AgentMeta {
                    display_name: Some(name.into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        }

        let defaults = vec!["selected".to_string()];
        let (agents, _, _, stats) = build_targeted(&user, &[], &defaults).await.unwrap();

        assert_eq!(agents.len(), 1);
        assert!(agents.find_by_name("selected").is_some());
        assert_eq!(stats.tracked_catalog_reads, 1);
        assert_eq!(stats.agent_database_opens, 1);
    }

    #[tokio::test]
    async fn targeted_default_keeps_matrix_binding_when_sessions_share_its_key() {
        use crate::db_kind::{KIND_AGENT, KIND_SESSION, write_marker};
        use crate::session::{EntryType, Session, SessionEntry, SessionRegistry};

        let (instance, mut user) = fresh_user().await;
        let pubkey = user.add_private_key(Some("agent:selected")).await.unwrap();
        // AccountSession lists tracked DBs in root-ID order. Put a session
        // before the owning agent under the same key, as can happen on adoption.
        let mut pair = Vec::new();
        for name in ["session:fixture-a", "session:fixture-b"] {
            let mut settings = eidetica::crdt::Doc::new();
            settings.set("name", name);
            pair.push(user.create_database(settings, &pubkey).await.unwrap());
        }
        pair.sort_by_key(|db| db.root_id().to_string());
        let [other, owner]: [_; 2] = pair.try_into().unwrap();
        write_marker(&other, KIND_SESSION, "fixture").await.unwrap();
        let txn = owner.new_transaction().await.unwrap();
        txn.get_settings()
            .unwrap()
            .set_name("agent:selected")
            .await
            .unwrap();
        txn.commit().await.unwrap();
        write_marker(&owner, KIND_AGENT, "selected").await.unwrap();
        let owner_id = owner.root_id().clone();
        let agent = DbEntry {
            db_id: owner_id.clone(),
            display_name: "selected".into(),
            pubkey,
        };
        let registry = SessionRegistry::new(instance, user, Arc::default())
            .await
            .unwrap();
        let login = "@bot:example";
        let room = "!room:example";
        let (conv, established) = registry
            .get_or_create_conversational_channel_session(&agent, login, "matrix", login, room)
            .await
            .unwrap();
        let established_id = established.root_id().clone();
        let mut session = Session::new(conv, established).await;
        session
            .add_entry(SessionEntry {
                sender: "user".into(),
                content: "synthetic prior history".into(),
                timestamp: chrono::Utc::now(),
                entry_type: EntryType::Directive,
                metadata: None,
                routing: None,
            })
            .await
            .unwrap();
        let original_count = registry.list_sessions().await.unwrap().len();

        let defaults = ["selected".into()];
        let (index, _, _, stats) = build_targeted(&*registry.user_lock().await, &[], &defaults)
            .await
            .unwrap();
        let resolved = index.find_unique_by_name("selected").unwrap().unwrap();
        // Use the same get-or-create path as startup backfill, not just an
        // index assertion: a wrong root used to provision a second room DB.
        let (_, routed) = registry
            .get_or_create_conversational_channel_session(&resolved, login, "matrix", login, room)
            .await
            .unwrap();
        assert_eq!(
            routed.root_id(),
            &established_id,
            "restart replaced the room session; resolved owner was {} instead of {owner_id}",
            resolved.db_id
        );
        assert_eq!(stats.agent_database_opens, 1);
        assert_eq!(stats.non_agent_candidate_opens, 1);
        assert_eq!(
            registry.list_sessions().await.unwrap().len(),
            original_count
        );
        let snapshot = routed.snapshot().await.unwrap();
        let entries = Session::entries_at_snapshot(&routed, &snapshot)
            .await
            .unwrap();
        assert!(
            entries
                .iter()
                .any(|entry| entry.content == "synthetic prior history")
        );

        // A matching root with missing metadata is not a second viable owner.
        // Do not fall through to another root when the actual owner is unreadable.
        let mut user = registry.user_lock().await;
        let mut settings = eidetica::crdt::Doc::new();
        settings.set("name", "agent:selected");
        let rival = user.create_database(settings, &agent.pubkey).await.unwrap();
        let resolution = build_targeted(&user, &[], &defaults).await;
        assert!(
            matches!(resolution, Err(error) if error.to_string().contains("missing or conflicting agent metadata"))
        );

        write_marker(&rival, KIND_AGENT, "selected").await.unwrap();
        let resolution = build_targeted(&user, &[], &defaults).await;
        assert!(
            matches!(resolution, Err(error) if error.to_string().contains("multiple hosted agent databases"))
        );
        let (full, _, _) = build_from_user(&user).await.unwrap();
        assert!(full.find_unique_by_name("selected").is_err());
    }

    #[tokio::test]
    async fn targeted_extension_does_not_reopen_agents_from_prior_sessions() {
        let (_inst, mut user) = fresh_user().await;
        let mut entries = Vec::new();
        for name in ["prior", "selected"] {
            let (db, pubkey) = create_agent_db(
                &mut user,
                name,
                &AgentDbConfig::default(),
                &AgentMeta {
                    display_name: Some(name.into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            entries.push(DbEntry {
                db_id: db.id(),
                display_name: name.into(),
                pubkey,
            });
        }

        let agents = HostedIndex::empty("agent");
        agents.register(entries[0].clone());
        let stats = extend_targeted(
            &user,
            &[(entries[1].db_id.clone(), "selected".into())],
            &[],
            &agents,
            &HostedIndex::empty("memory_bank"),
            &HostedIndex::empty("skill_bank"),
        )
        .await
        .unwrap();

        assert_eq!(agents.len(), 2);
        assert_eq!(stats.agent_database_opens, 1);
    }

    #[tokio::test]
    async fn register_overwrites_stale_name_index() {
        let index = HostedIndex::empty("agent");
        let (_inst, mut user) = fresh_user().await;
        let cfg = AgentDbConfig::default();
        let (db1, pk1) = create_agent_db(
            &mut user,
            "alpha",
            &cfg,
            &AgentMeta {
                display_name: Some("alpha".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        index.register(DbEntry {
            db_id: db1.id(),
            display_name: "alpha".into(),
            pubkey: pk1,
        });

        // Re-register the same db_id under a new name; the old name index
        // should evict.
        let (_db2, pk2) = create_agent_db(
            &mut user,
            "renamed",
            &cfg,
            &AgentMeta {
                display_name: Some("renamed".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        index.register(DbEntry {
            db_id: db1.id(),
            display_name: "renamed".into(),
            pubkey: pk2,
        });
        assert!(index.find_by_name("alpha").is_none());
        assert!(index.find_by_name("renamed").is_some());
        assert_eq!(index.len(), 1);
    }
}
