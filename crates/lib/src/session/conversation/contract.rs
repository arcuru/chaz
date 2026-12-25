//! Reader-first session contract. There is deliberately no production activation
//! API: a descriptor records semantics, not proof of the operational writer barrier.
use eidetica::{Database, Snapshot, Transaction, entry::ID, store::DocStore};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

use super::{Ancestry, ConversationError, Originals, Result, atom};

pub(super) const STORE: &str = "conversation_contract_v1";
pub(super) const FENCED_TURN: &str = "fenced-turn-v1";
pub(super) const FENCED_COMPACTION: &str = "fenced-compaction-v1";
pub(super) const FENCED_INPUT_APPENDS: &str = "fenced-input-appends-v1";
pub(super) const PINNED_EXECUTIONS: &str = "pinned-executions-v1";
pub(super) const FROZEN_PATHS: &str = "frozen-paths-v1";
pub(super) const ALIAS_CALL_SETTINGS: &str = "alias-call-settings-v2";

/// Context-owned legacy semantic stores covered by this reader increment.
/// Job/input/auxiliary conversion and full write-door integration remain pending;
/// this list is not an all-writers activation barrier. Authority is not frozen.
const LEGACY_STORES: &[&str] = &[
    "entries",
    "turn_transcript",
    "execution_transcript_v1",
    "session_commands",
    "session_command_results",
    "context_contributions",
    "context_strategy_state",
    "call_telemetry",
    "context_selections",
    "job_inputs",
    "job_input_receipts",
    "job_input_closed",
    "job_input_calls",
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyBoundary {
    pub database: String,
    /// Main DAG frontier; anchors never use a moving current head.
    pub frontier: Snapshot,
    pub adapter_version: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Descriptor {
    pub version: u32,
    pub encoding: u32,
    pub required_operations: BTreeSet<String>,
    pub context_semantics: u32,
    pub renderer: u32,
    pub legacy: LegacyBoundary,
}

/// Only the uncached client projection admits v2 in production. Ordinary
/// inspection is also used to authorize staging at the writer's parents.
#[derive(Clone, Copy)]
pub(super) enum Reader {
    Ordinary,
    PinnedClient,
}

impl Descriptor {
    pub fn require_supported(&self) -> Result<()> {
        self.check(Reader::Ordinary)
    }

    fn check(&self, reader: Reader) -> Result<()> {
        if matches!(reader, Reader::PinnedClient) && !self.alias_call_settings() {
            return Err(ConversationError::Unsupported(
                "expected pinned alias-call-settings-v2 descriptor".into(),
            ));
        }
        if self.version != 1
            || self.encoding != 1
            || self.context_semantics != 1
            || self.renderer != 1
            || self.legacy.adapter_version != 1
        {
            return Err(ConversationError::Unsupported(
                "session conversation contract version".into(),
            ));
        }
        let mut supported = BTreeSet::from(["append-v1".into(), "replace-v1".into()]);
        if self.fenced_turn() {
            supported.insert(FENCED_TURN.into());
            if self.frozen_paths() {
                supported.insert(FROZEN_PATHS.into());
            } else if self.fenced_compaction() {
                supported.insert(FENCED_COMPACTION.into());
            } else if self.pinned_executions() {
                supported.insert(PINNED_EXECUTIONS.into());
                if (matches!(reader, Reader::PinnedClient) || cfg!(test))
                    && self.alias_call_settings()
                {
                    supported.insert(ALIAS_CALL_SETTINGS.into());
                }
            } else if self.fenced_input_appends() {
                supported.insert(FENCED_INPUT_APPENDS.into());
            }
        }
        if self.required_operations != supported {
            return Err(ConversationError::Unsupported(
                "required conversation operation capabilities".into(),
            ));
        }
        if self.legacy.database.is_empty() || self.legacy.frontier.is_empty() {
            return Err(ConversationError::InvalidScope("legacy boundary".into()));
        }
        Ok(())
    }

    pub(super) fn fenced_compaction(&self) -> bool {
        self.required_operations.contains(FENCED_COMPACTION)
    }

    pub(super) fn fenced_turn(&self) -> bool {
        self.required_operations.contains(FENCED_TURN)
    }

    pub(super) fn fenced_input_appends(&self) -> bool {
        self.pinned_executions() || self.required_operations.contains(FENCED_INPUT_APPENDS)
    }

    pub(super) fn pinned_executions(&self) -> bool {
        self.required_operations.contains(PINNED_EXECUTIONS)
    }

    pub(super) fn alias_call_settings(&self) -> bool {
        self.required_operations.contains(ALIAS_CALL_SETTINGS)
    }

    pub(super) fn frozen_paths(&self) -> bool {
        self.required_operations.contains(FROZEN_PATHS)
    }
}

#[cfg(test)]
#[path = "../../../tests/support/session_descriptor.rs"]
mod wire_fixture;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{
        META_STORE, Session, conversation::staging, test_helpers::test_session_db,
        try_read_meta_from_db, update_meta_on_db,
    };

    #[tokio::test]
    async fn compatible_reader_accepts_the_same_alias_settings_descriptor() -> anyhow::Result<()> {
        let (_instance, _account, db) = test_session_db().await;
        let root = db.snapshot().await?;
        let txn = db.new_transaction_at(&root).await?;
        staging::stage_settings_descriptor(&txn, &db, &root).await?;
        let cut = Snapshot::from([txn.commit().await?]);

        let history = Session::history(&db).await?;
        assert_eq!(history.snapshot(), &cut);
        let inspection = history.inspect_conversation().await?.unwrap();
        assert!(inspection.issues.is_empty(), "{:?}", inspection.issues);
        assert_eq!(
            inspection.descriptor.atoms,
            [wire_fixture::pinned_descriptor(db.root_id(), true)].into()
        );
        assert!(history.context().await?.groups.is_empty());
        assert!(history.agent_pin(db.root_id()).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn session_meta_preserves_legacy_fields_under_alias_settings() -> anyhow::Result<()> {
        let (_instance, _account, db) = test_session_db().await;
        let root = db.snapshot().await?;
        let retained_map = r#"{ "agent": "override" }"#;
        let retained_reasoning = r#"{ "[\"openrouter\",\"anthropic/o\"]": "none", "[\"openrouter\",\"anthropic/t\"]": null }"#;
        let txn = db.new_transaction_at(&root).await?;
        let store = txn.get_store::<DocStore>(META_STORE).await?;
        store.set_string("model", "legacy").await?;
        store.set_string("agent_models", retained_map).await?;
        store
            .set_string("reasoning_overrides", retained_reasoning)
            .await?;
        let seeded = Snapshot::from([txn.commit().await?]);
        let txn = db.new_transaction_at(&seeded).await?;
        staging::stage_settings_descriptor(&txn, &db, &root).await?;
        let cut = Snapshot::from([txn.commit().await?]);

        // Each field independently triggers the guard, even for clears.
        for clear_map in [false, true] {
            let error = update_meta_on_db(&db, |meta| {
                meta.description = Some("must not commit either".into());
                if clear_map {
                    meta.agent_models.clear();
                } else {
                    meta.model = None;
                }
            })
            .await
            .expect_err("committed a mixed legacy edit under alias settings");
            assert!(
                error.to_string().contains("alias-call-settings-v2"),
                "{error:#}"
            );
            assert_eq!(db.snapshot().await?, cut);
            let meta = try_read_meta_from_db(&db).await?;
            assert!(meta.description.is_none());
            assert_eq!(meta.model.as_deref(), Some("legacy"));
            assert_eq!(meta.agent_models["agent"], "override");
        }

        update_meta_on_db(&db, |meta| {
            meta.description = Some("unrelated".into());
            // Explicitly assigning the same semantic value isn't a change.
            meta.agent_models = [("agent".into(), "override".into())].into();
        })
        .await?;
        let after = db.snapshot().await?;
        let [tip] = after.tips() else {
            panic!("expected one edited tip");
        };
        let entry = db.get_entry(tip).await?;
        assert_eq!(entry.parents()?, cut.tips());
        let delta = atom::decode_doc(entry.data(META_STORE)?)?;
        for key in ["model", "agent_models", "reasoning_overrides"] {
            assert!(delta.get_literal(key).is_none() && !delta.is_tombstone_literal(key));
        }
        let txn = db.new_transaction_at(&after).await?;
        let store = txn.get_store::<DocStore>(META_STORE).await?;
        assert_eq!(store.get_string("description").await?, "unrelated");
        assert_eq!(store.get_string("model").await?, "legacy");
        assert_eq!(store.get_string("agent_models").await?, retained_map);
        assert_eq!(
            store.get_string("reasoning_overrides").await?,
            retained_reasoning
        );
        Ok(())
    }

    #[test]
    fn alias_call_settings_requires_exact_pinned_capabilities() {
        let root = ID::from_bytes("session");
        let descriptor = Descriptor {
            version: 1,
            encoding: 1,
            required_operations: [
                "append-v1",
                "replace-v1",
                FENCED_TURN,
                PINNED_EXECUTIONS,
                "alias-call-settings-v2",
            ]
            .map(str::to_owned)
            .into(),
            context_semantics: 1,
            renderer: 1,
            legacy: LegacyBoundary {
                database: root.to_string(),
                frontier: Snapshot::from([root]),
                adapter_version: 1,
            },
        };
        descriptor.require_supported().unwrap();
        assert!(descriptor.alias_call_settings());

        for extra in [
            "unknown-v1",
            FENCED_COMPACTION,
            FENCED_INPUT_APPENDS,
            FROZEN_PATHS,
        ] {
            let mut mixed = descriptor.clone();
            mixed.required_operations.insert(extra.into());
            assert!(
                matches!(
                    mixed.require_supported(),
                    Err(ConversationError::Unsupported(_))
                ),
                "accepted extra capability {extra}"
            );
        }

        let mut unpinned = descriptor;
        unpinned.required_operations.remove(PINNED_EXECUTIONS);
        assert!(matches!(
            unpinned.require_supported(),
            Err(ConversationError::Unsupported(_))
        ));
    }
}

pub(super) struct ContractStore(pub(super) DocStore);
super::doc_store!(ContractStore, "chaz/conversation-contract:v1");

/// Route an observer by original atoms, not the mutable projection or a
/// failed ordinary read. Admission still validates the whole contract.
pub(in crate::session) async fn has_alias_descriptor(
    db: &Database,
    frontier: &Snapshot,
) -> Result<bool> {
    let mut originals = Originals::default();
    for entry in super::entries(db, STORE, frontier).await? {
        if originals.delta(&entry, STORE)?.values().any(|text| {
            atom::decode_v1::<Descriptor>(text).is_ok_and(|desc| desc.alias_call_settings())
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A removal or overwrite cannot make an authored descriptor disappear.
pub(super) async fn inspect_at(
    db: &Database,
    frontier: &Snapshot,
    txn: &Transaction,
    ancestry: &Ancestry,
) -> Result<(Option<Descriptor>, BTreeSet<ID>, Originals)> {
    inspect_for(db, frontier, txn, ancestry, Reader::Ordinary).await
}

pub(super) async fn inspect_for(
    db: &Database,
    frontier: &Snapshot,
    txn: &Transaction,
    ancestry: &Ancestry,
    reader: Reader,
) -> Result<(Option<Descriptor>, BTreeSet<ID>, Originals)> {
    let entries = super::entries(db, STORE, frontier).await?;
    let mut originals = Originals::default();
    let mut descriptor = None;
    let mut locations = BTreeSet::new();
    for entry in entries {
        for text in originals.delta(&entry, STORE)?.into_values() {
            let check = async {
                let desc: Descriptor = atom::decode_v1(&text)?;
                match reader {
                    Reader::Ordinary => desc.require_supported()?,
                    Reader::PinnedClient => desc.check(reader)?,
                }
                let parents = ancestry.prefix(&Snapshot::from(entry.parents()?))?;
                if desc.legacy.database != db.root_id().to_string()
                    || !desc
                        .legacy
                        .frontier
                        .tips()
                        .iter()
                        .all(|id| parents.contains(id))
                {
                    return Err(ConversationError::InvalidScope(
                        "activation boundary outside descriptor Entry ancestry".into(),
                    ));
                }
                if desc.fenced_turn() && desc.legacy.frontier.tips() != [db.root_id().clone()] {
                    return Err(ConversationError::InvalidScope(
                        "fenced turn is not on a fresh session".into(),
                    ));
                }
                locations.insert(entry.id());
                descriptor = Some(desc);
                Ok(())
            }
            .await;
            if let Err(error) = check {
                originals.issues.push(error);
            }
        }
    }
    if originals.data.atoms.len() > 1 {
        originals.issues.push(ConversationError::IdentityConflict(
            "multiple session conversation descriptors".into(),
        ));
    }
    if let Err(error) = originals
        .check_materialized::<ContractStore>(txn, STORE)
        .await
    {
        originals.issues.push(error);
    }
    Ok((descriptor, locations, originals))
}

/// Check only the descriptor contract at the actual write parents. Unlike
/// browsing or editing unrelated metadata, an inference edit must not fall
/// back to legacy based on a missing or replaced projected marker.
pub(in crate::session) async fn require_legacy_model_edit(
    db: &Database,
    frontier: &Snapshot,
    txn: &Transaction,
) -> Result<()> {
    match probe_traces(db, frontier, txn).await? {
        Some(false) => return Ok(()),
        Some(true) => {}
        None => {
            return Err(ConversationError::InvalidScope(
                "session frontier changed while checking legacy model edit".into(),
            ));
        }
    }
    let ancestry = Ancestry::load(db, frontier).await?;
    let (descriptor, _, originals) = inspect_at(db, frontier, txn, &ancestry).await?;
    if let Some(issue) = originals.issues.into_iter().next() {
        return Err(issue);
    }
    let descriptor = descriptor.ok_or_else(|| {
        ConversationError::Unsupported("v1 Store traces without a valid descriptor".into())
    })?;
    if descriptor.alias_call_settings() {
        return Err(ConversationError::Unsupported(format!(
            "legacy Session model metadata edits under {ALIAS_CALL_SETTINGS}"
        )));
    }
    Ok(())
}

// Registry metadata is checked too: a declared but empty or mistyped Store
// cannot fall back to the legacy format. The accounting reader is not enabled
// in this slice, but its store name is reserved by the v1 contract.
const FORMAT_STORES: &[&str] = &[
    STORE,
    super::STORE,
    super::provenance::STORE,
    super::pins::STORE,
    super::settings::STORE,
    super::intent::STORE,
    "conversation_call_telemetry_v1",
];

pub(crate) async fn has_traces(
    db: &Database,
    frontier: &Snapshot,
    txn: &Transaction,
) -> Result<bool> {
    if let Some(found) = probe_traces(db, frontier, txn).await? {
        return Ok(found);
    }
    // Historical readers cannot move to the newer service frontier.
    for store in FORMAT_STORES {
        if !super::super::execution::store_entries_at(db, store, frontier)
            .await?
            .is_empty()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// None means the service returned tips for a different frontier. Current-only
/// writers can discard their transaction rather than walk historical entries.
pub(crate) async fn probe_traces(
    db: &Database,
    frontier: &Snapshot,
    txn: &Transaction,
) -> Result<Option<bool>> {
    let index = txn.get_index().await?;
    // One registry read covers both fixed names and the reserved path prefix.
    let registered = index.list().await?;
    for store in FORMAT_STORES {
        if registered.iter().any(|name| name.as_str() == *store) {
            index.get_entry(store).await?;
            return Ok(Some(true));
        }
    }
    if registered.iter().any(|name| super::paths::is_store(name)) {
        return Ok(Some(true));
    }
    // The local lookup is structural only, at Session's accepted frontier;
    // never use the raw backend to fetch bodies or inspect unverified history.
    // A remote handle must do even this probe through its own authenticated key.
    if let Some(engine) = db.backend()?.local_engine() {
        for store in FORMAT_STORES {
            if !engine
                .store_snapshot_at(db.root_id(), store, frontier)
                .await?
                .is_empty()
            {
                return Ok(Some(true));
            }
        }
    } else {
        let names = FORMAT_STORES
            .iter()
            .map(|store| (*store).into())
            .collect::<Vec<_>>();
        let context = db
            .transaction_context(&names, eidetica::service::protocol::ReadScope::Verified)
            .await?;
        let current = Snapshot::from(
            context
                .main_parents
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>(),
        );
        if &current != frontier {
            return Ok(None);
        }
        return Ok(Some(names.iter().any(|name| {
            context
                .subtree_parents
                .get(name)
                .is_none_or(|tips| !tips.is_empty())
        })));
    }
    Ok(Some(false))
}

/// Detect writes in legacy semantic stores outside the pinned prefix, including
/// an unrelated concurrent branch and a same-value write. Effects cannot be
/// undone by this check. Operators must prevent incompatible writers first.
pub(super) async fn require_unchanged_legacy(
    db: &Database,
    frontier: &Snapshot,
    boundary: &LegacyBoundary,
    ancestry: &Ancestry,
) -> Result<()> {
    if boundary.database != db.root_id().to_string() || boundary.frontier.is_empty() {
        return Err(ConversationError::InvalidScope(
            "legacy boundary database/frontier".into(),
        ));
    }
    if boundary.adapter_version != 1 {
        return Err(ConversationError::Unsupported(
            "legacy adapter version".into(),
        ));
    }
    let prefix = ancestry.prefix(&boundary.frontier)?;
    for store in LEGACY_STORES {
        let entries = super::super::execution::store_entries_at(db, store, frontier).await?;
        let later: Vec<_> = entries
            .iter()
            .filter(|entry| !prefix.contains(entry.id_ref()))
            .collect();
        if later.is_empty() {
            continue;
        }
        if *store == "entries" {
            validate_retained_controls(db, boundary, &later).await?;
        } else {
            return Err(ConversationError::InvalidScope(format!(
                "legacy semantic write after conversation boundary in {store}"
            )));
        }
    }
    Ok(())
}

/// Approval, stop and acknowledgement rows are independent safety observations,
/// not model context. Keep their original protocol/body in `entries`; only fresh
/// insertions are compatible after the semantic history boundary.
pub(in crate::session) fn retained_control(entry: &crate::session::SessionEntry) -> bool {
    matches!(
        entry.entry_type,
        crate::session::EntryType::ApprovalRequest
            | crate::session::EntryType::ApprovalDecision
            | crate::session::EntryType::Cancel
            | crate::session::EntryType::Ack
    )
}

async fn validate_retained_controls(
    db: &Database,
    boundary: &LegacyBoundary,
    entries: &[&eidetica::entry::Entry],
) -> Result<()> {
    use eidetica::store::Table;
    let txn = db.new_transaction_at(&boundary.frontier).await?;
    let mut seen: BTreeSet<_> = txn
        .get_store::<Table<crate::session::SessionEntry>>("entries")
        .await?
        .search(|_| true)
        .await?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    for entry in entries {
        // Inspect every signed delta, not just the winning/current Table row:
        // a later repair must not conceal an overwrite, deletion or bad branch.
        let delta = atom::decode_doc(entry.data("entries")?)?;
        let envelope = serde_json::to_value(&delta)?;
        let count = envelope
            .get("children")
            .and_then(serde_json::Value::as_object)
            .map(|children| children.len());
        if delta.is_atomic() || count != Some(delta.len()) {
            return Err(ConversationError::Integrity(
                "atomic retained controls or tombstone".into(),
            ));
        }
        for (id, value) in delta.iter() {
            let Some(text) = value.as_text() else {
                return Err(ConversationError::Integrity(
                    "retained control is not an inserted row".into(),
                ));
            };
            let row: crate::session::SessionEntry = atom::decode(text)?;
            if uuid::Uuid::parse_str(id).is_err()
                || !retained_control(&row)
                || seen.iter().any(|prior| {
                    prior == id
                        || prior
                            .strip_prefix(id)
                            .is_some_and(|tail| tail.starts_with('.'))
                        || id
                            .strip_prefix(prior.as_str())
                            .is_some_and(|tail| tail.starts_with('.'))
                })
            {
                return Err(ConversationError::InvalidScope(
                    "legacy semantic write or reused retained-control identity after conversation boundary in entries".into(),
                ));
            }
            seen.insert(id.clone());
        }
    }
    Ok(())
}
