//! Only Session's authorized history handle selects a format. ConversationStore
//! validates and interprets immutable data; it does not commit or execute it.
pub(in crate::session) mod atom;
mod compaction;
pub(super) mod contract;
pub(super) mod intent;
mod legacy;
pub(super) mod paths;
pub(super) mod pins;
mod provenance;
mod record;
pub(super) mod settings;
mod turn;
mod view;

#[cfg(any(
    test,
    feature = "tui-path-fixture",
    all(feature = "tui-inference-fixture", unix)
))]
pub(super) mod staging;
#[cfg(test)]
mod tests;

pub(crate) use atom::canonical_json;
pub use provenance::{CallInput, CallMessageBinding, Fidelity, RecordRef};
pub use record::{CallId, FactId, ObservedBinding, RepresentationId};

use crate::session::{
    SessionContextView,
    history::{DisplayRow, PublishedSend},
};
use eidetica::{
    Database, Snapshot, Transaction,
    entry::{Entry, ID},
};
use record::Operation;
use std::collections::{BTreeMap, BTreeSet};

const STORE: &str = "conversation_v1";

type Result<T> = std::result::Result<T, ConversationError>;

#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum ConversationError {
    #[error("conversation integrity: {0}")]
    Integrity(String),
    #[error("malformed conversation: {0}")]
    Malformed(String),
    #[error("unsupported conversation: {0}")]
    Unsupported(String),
    #[error("missing conversation reference: {0}")]
    Missing(String),
    #[error("invalid conversation scope: {0}")]
    InvalidScope(String),
    #[error("conversation identity conflict: {0}")]
    IdentityConflict(String),
    #[error("overlapping conversation replacement: {0:?}")]
    ReplacementConflict(RepresentationId),
    #[error("conversation exchange conflict: {0}")]
    ExchangeConflict(String),
    #[error("conversation storage: {0}")]
    Storage(String),
}

impl From<eidetica::Error> for ConversationError {
    fn from(error: eidetica::Error) -> Self {
        anyhow::Error::from(error).into()
    }
}
impl From<anyhow::Error> for ConversationError {
    fn from(error: anyhow::Error) -> Self {
        Self::Storage(format!("{error:#}"))
    }
}
impl From<serde_json::Error> for ConversationError {
    fn from(error: serde_json::Error) -> Self {
        Self::Malformed(error.to_string())
    }
}

// Keep the exact Store identities across readers and writers.
macro_rules! doc_store {
    ($store:ident, $kind:literal) => {
        impl eidetica::Registered for $store {
            fn type_id() -> &'static str {
                $kind
            }
        }
        #[async_trait::async_trait]
        impl eidetica::Store for $store {
            type Data = eidetica::crdt::Doc;
            async fn load(txn: &Transaction, name: String) -> eidetica::Result<Self> {
                Ok(Self(eidetica::store::DocStore::load(txn, name).await?))
            }
            fn name(&self) -> &str {
                self.0.name()
            }
            fn transaction(&self) -> &Transaction {
                self.0.transaction()
            }
        }
        impl $crate::session::conversation::ReadAtoms for $store {
            fn doc(&self) -> &eidetica::store::DocStore {
                &self.0
            }
        }
    };
}
use doc_store;

struct ConversationStore(eidetica::store::DocStore);
doc_store!(ConversationStore, "chaz/conversation:v1");

trait ReadAtoms: eidetica::Store + Send {
    fn doc(&self) -> &eidetica::store::DocStore;
}

/// Byte-preserving inspection. Invalid deltas are keyed by signed Entry ID;
/// an undecodable atom in a well-formed delta is retained in `atoms`.
#[derive(Clone, Debug, Default)]
pub struct ConversationOriginals {
    pub atoms: BTreeMap<String, String>,
    pub invalid_deltas: BTreeMap<String, Vec<u8>>,
}

#[derive(Clone, Debug, Default)]
pub struct ConversationInspection {
    pub descriptor: ConversationOriginals,
    pub operations: ConversationOriginals,
    pub provenance: ConversationOriginals,
    pub pins: ConversationOriginals,
    pub issues: Vec<ConversationError>,
}

#[derive(Default)]
struct Originals {
    data: ConversationOriginals,
    issues: Vec<ConversationError>,
}

impl Originals {
    fn delta(&mut self, entry: &Entry, store: &str) -> Result<BTreeMap<String, String>> {
        let bytes = entry.data(store)?;
        match atom::decode_doc(bytes).and_then(|doc| atom::atoms(&doc)) {
            Ok(atoms) => {
                for (hash, text) in &atoms {
                    if self
                        .data
                        .atoms
                        .insert(hash.clone(), text.clone())
                        .is_some_and(|old| old != *text)
                    {
                        self.issues
                            .push(ConversationError::Integrity("atom hash collision".into()));
                    }
                }
                Ok(atoms)
            }
            Err(error) => {
                self.data
                    .invalid_deltas
                    .insert(entry.id().to_string(), bytes.to_vec());
                self.issues.push(error);
                Ok(BTreeMap::new())
            }
        }
    }

    async fn check_materialized<S: ReadAtoms>(&self, txn: &Transaction, name: &str) -> Result<()> {
        if !self.data.atoms.is_empty() {
            // get_store can register an absent Store in a scratch transaction;
            // it must not cover up missing registration for authored atoms.
            txn.get_index().await?.get_entry(name).await?;
        }
        let store = txn.get_store::<S>(name).await?;
        if atom::atoms(&store.doc().get_all().await?)? != self.data.atoms {
            return Err(ConversationError::Integrity(format!(
                "{name} materialization differs from immutable atom union"
            )));
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct ConversationRead {
    inspection: ConversationInspection,
    legacy: legacy::LegacyView,
    fenced_turn: bool,
    fenced_compaction: bool,
    fenced_input_appends: bool,
    pinned_executions: bool,
    alias_call_settings: bool,
    frozen_paths: bool,
    pins: pins::Pins,
    legacy_frontier: Option<Snapshot>,
    descriptor_entries: BTreeSet<ID>,
    locations: BTreeMap<ID, BTreeSet<String>>,
    operations: BTreeMap<String, Operation>,
    op_atoms: BTreeMap<String, String>,
    provenance: provenance::Evidence,
}

impl ConversationRead {
    pub(super) fn inspection(&self) -> &ConversationInspection {
        &self.inspection
    }

    pub(super) fn settings_activation(&self) -> anyhow::Result<&ID> {
        if let Some(error) = self.inspection.issues.first() {
            return Err(error.clone().into());
        }
        // The isolated client reader already requires v2 at descriptor inspection.
        // Fixture execution can also arrive here through an ordinary v1 read.
        anyhow::ensure!(
            self.alias_call_settings,
            "wrong fixture settings descriptor"
        );
        anyhow::ensure!(
            self.descriptor_entries.len() == 1,
            "ambiguous settings activation"
        );
        Ok(self.descriptor_entries.iter().next().unwrap())
    }

    fn effective(&self) -> Result<view::ConversationView> {
        if let Some(error) = self.inspection.issues.first() {
            return Err(error.clone());
        }
        view::effective(&self.operations, &self.legacy)
    }

    pub(super) fn agent_pin(&self, agent: &str) -> Result<Option<(&ID, &RecordRef)>> {
        if let Some(error) = self.inspection.issues.first() {
            return Err(error.clone());
        }
        if !self.pinned_executions {
            return Err(ConversationError::Unsupported("session Agent pins".into()));
        }
        self.pins.current(agent)
    }

    /// Attempt IDs of every input accepted under one of this Agent's pins.
    #[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
    pub(super) fn agent_attempts<'a>(&'a self, agent: &'a str) -> impl Iterator<Item = &'a str> {
        self.provenance
            .inputs
            .values()
            .filter_map(move |(_, input)| {
                let config = self.pins.config(input.pin.as_ref()?)?;
                (config.database == agent).then_some(input.attempt.as_str())
            })
    }

    pub(super) fn accepted_agent_pin(
        &self,
        accepted_entry: &ID,
    ) -> Result<Option<(&ID, &RecordRef)>> {
        if let Some(error) = self.inspection.issues.first() {
            return Err(error.clone());
        }
        Ok(self.provenance.inputs.values().find_map(|(entry, input)| {
            let pin = input.pin.as_ref().filter(|_| entry == accepted_entry)?;
            Some((pin, self.pins.config(pin)?))
        }))
    }

    pub(super) fn context(&self) -> Result<SessionContextView> {
        self.context_with(None)
    }

    /// Context for one pinned Agent: other Agents' executions appear only as
    /// their named publications, never as this Agent's own turns.
    #[cfg(any(
        test,
        feature = "tui-path-fixture",
        all(feature = "tui-inference-fixture", unix)
    ))]
    pub(super) fn context_for(&self, agent: &str) -> Result<SessionContextView> {
        if !self.pinned_executions {
            return Err(ConversationError::Unsupported(
                "Agent reader without pinned executions".into(),
            ));
        }
        self.context_with(Some(&view::Reader {
            agent,
            authors: self.authors(),
            names: &self.provenance.senders,
        }))
    }

    /// Operation ID → Agent DB ID, through each accepted input's own pin.
    #[cfg(any(
        test,
        feature = "tui-path-fixture",
        all(feature = "tui-inference-fixture", unix)
    ))]
    fn authors(&self) -> BTreeMap<&str, &str> {
        let branches: BTreeMap<_, _> = self
            .provenance
            .inputs
            .values()
            .filter_map(|(_, input)| {
                let config = self.pins.config(input.pin.as_ref()?)?;
                Some((input.branch.as_str(), config.database.as_str()))
            })
            .collect();
        self.operations
            .iter()
            .filter_map(|(id, op)| Some((id.as_str(), *branches.get(op.branch_id.as_str())?)))
            .collect()
    }

    fn context_with(&self, reader: Option<&view::Reader<'_>>) -> Result<SessionContextView> {
        Ok(SessionContextView {
            groups: self.effective()?.context_groups(reader)?,
            contributions: self.legacy.contributions.clone(),
            read_only: true,
            receipts: self.legacy.receipts.clone(),
            #[cfg(test)]
            read_volume: serde_json::Value::Null,
        })
    }

    pub(super) fn display_rows(&self) -> Result<Vec<DisplayRow>> {
        Ok(self
            .effective()?
            .display_rows(&self.provenance.reply_targets, &self.provenance.senders))
    }

    pub(super) fn recorded_call(&self, call: &CallId, attempt: &str) -> Result<Option<&CallInput>> {
        if let Some(error) = self.inspection.issues.first() {
            return Err(error.clone());
        }
        // Even if later concurrent replacements make the current view
        // ambiguous, an independently validated call input is still evidence.
        #[cfg(test)]
        if self.alias_call_settings {
            if self
                .provenance
                .transports
                .contains_key(&(call.clone(), attempt.to_owned(), 1))
            {
                return Err(ConversationError::IdentityConflict(
                    "transport ordinal required".into(),
                ));
            }
            return self
                .recorded_transport(call, attempt, 0)
                .map_err(Into::into);
        }
        Ok(self
            .provenance
            .calls
            .get(&(call.clone(), attempt.to_owned())))
    }

    pub(super) fn recorded_call_entry(&self, entry: &ID) -> Result<Option<&CallInput>> {
        if let Some(issue) = self.inspection.issues.first() {
            return Err(issue.clone());
        }
        #[cfg(test)]
        if let Some(input) = self.rejected_entry(entry) {
            return Ok(Some(input));
        }
        Ok(self
            .provenance
            .model_entries
            .get(entry)
            .and_then(|key| self.provenance.calls.get(key)))
    }

    pub(super) fn accounting(&self) -> Result<Vec<super::usage::CallEvidence>> {
        if let Some(error) = self.inspection.issues.first() {
            return Err(error.clone());
        }
        Ok(self.provenance.accounting.clone())
    }

    pub(super) fn legacy_frontier(&self) -> Result<&Snapshot> {
        if let Some(error) = self.inspection.issues.first() {
            return Err(error.clone());
        }
        self.legacy_frontier
            .as_ref()
            .ok_or_else(|| ConversationError::Missing("legacy boundary".into()))
    }

    fn require_descriptor(&self, ancestors: &BTreeSet<ID>) -> Result<()> {
        if self.descriptor_entries.is_disjoint(ancestors) {
            return Err(ConversationError::InvalidScope(
                "record did not observe the session contract".into(),
            ));
        }
        Ok(())
    }

    fn operations_in(&self, ancestors: &BTreeSet<ID>) -> BTreeMap<String, Operation> {
        let selected: BTreeSet<_> = ancestors
            .iter()
            .filter_map(|id| self.locations.get(id))
            .flatten()
            .collect();
        selected
            .into_iter()
            .map(|id| (id.clone(), self.operations[id].clone()))
            .collect()
    }

    fn insert_operation(&mut self, entry: &Entry, hash: String, op: Operation) -> bool {
        let id = op.op_id.clone();
        let conflict = self.op_atoms.get(&id).is_some_and(|prior| prior != &hash);
        self.op_atoms.insert(id.clone(), hash);
        self.operations.insert(id.clone(), op);
        self.locations.entry(entry.id()).or_default().insert(id);
        conflict
    }

    fn validate_operation(
        &self,
        entry: &Entry,
        id: &str,
        db: &Database,
        ancestry: &Ancestry,
        exact: bool,
    ) -> Result<()> {
        let op = &self.operations[id];
        let signed = Snapshot::from(entry.parents()?);
        let parents = ancestry.prefix(&signed)?;
        if op.observed.database != db.root_id().to_string()
            || (exact && op.observed.frontier != signed)
            || !op
                .observed
                .frontier
                .tips()
                .iter()
                .all(|tip| parents.contains(tip))
        {
            return Err(ConversationError::InvalidScope(
                "operation binding outside Entry ancestry".into(),
            ));
        }
        let observed = if op.observed.frontier == signed {
            parents
        } else {
            ancestry.prefix(&op.observed.frontier)?
        };
        let subset = self.operations_in(&observed);
        // Byte-identical reimport is not a new event; the original
        // occurrence still has to pass signed-boundary validation.
        if !subset.contains_key(id) {
            self.require_descriptor(&observed)?;
            view::validate_at_observed(op, &subset, &self.legacy)?;
        }
        Ok(())
    }
}

/// Read signed Entry bodies only through the caller's Database handle, not the
/// raw local engine or connection-login identity.
async fn entries(db: &Database, name: &str, frontier: &Snapshot) -> Result<Vec<Entry>> {
    Ok(super::execution::store_entries_at(db, name, frontier).await?)
}

/// Per-read main ancestry. All tests of observed parents share these immutable
/// entries; a long prefix is not fetched anew for each atom/provenance record.
#[derive(Default)]
struct Ancestry {
    parents: BTreeMap<ID, Vec<ID>>,
    path_entries: BTreeMap<String, Vec<Entry>>,
    has_flat_stores: bool,
    intent_entries: Vec<Entry>,
    settings_entries: BTreeSet<ID>,
}

impl Ancestry {
    async fn load(db: &Database, frontier: &Snapshot) -> Result<Self> {
        let mut ancestry = Self::default();
        let mut pending = frontier.tips().to_vec();
        while let Some(id) = pending.pop() {
            if let std::collections::btree_map::Entry::Vacant(slot) = ancestry.parents.entry(id) {
                let entry = db.get_entry(slot.key()).await?;
                if !entry.in_tree(db.root_id()) {
                    return Err(ConversationError::InvalidScope("foreign ancestry".into()));
                }
                let parents = entry.parents()?;
                pending.extend(parents.iter().cloned());
                slot.insert(parents);
                if entry.in_subtree(settings::STORE) {
                    ancestry.settings_entries.insert(entry.id());
                    ancestry.has_flat_stores = true;
                }
                for name in entry.subtrees() {
                    if name == intent::STORE {
                        ancestry.intent_entries.push(entry.clone());
                    }
                    if paths::is_store(&name) {
                        ancestry
                            .path_entries
                            .entry(name)
                            .or_default()
                            .push(entry.clone());
                    } else if [STORE, provenance::STORE, pins::STORE].contains(&name.as_str()) {
                        ancestry.has_flat_stores = true;
                    }
                }
            }
        }
        Ok(ancestry)
    }

    fn prefix(&self, frontier: &Snapshot) -> Result<BTreeSet<ID>> {
        let mut seen = BTreeSet::new();
        let mut pending = frontier.tips().to_vec();
        while let Some(id) = pending.pop() {
            if seen.insert(id.clone()) {
                let parents = self.parents.get(&id).ok_or_else(|| {
                    ConversationError::InvalidScope("tip outside selected ancestry".into())
                })?;
                pending.extend(parents.iter().cloned());
            }
        }
        Ok(seen)
    }
}

pub(super) async fn open(
    db: &Database,
    frontier: &Snapshot,
    txn: &Transaction,
) -> Result<ConversationRead> {
    let ancestry = Ancestry::load(db, frontier).await?;
    open_for(db, frontier, txn, &ancestry, contract::Reader::Ordinary).await
}

pub(super) struct PinnedRead {
    read: ConversationRead,
    ancestry: Ancestry,
}

impl PinnedRead {
    pub(super) fn activation_pin(&self, agent: &ID) -> anyhow::Result<(&ID, &RecordRef)> {
        use anyhow::Context;
        let activation = self.read.settings_activation()?;
        // Pins require the descriptor in their ancestry or in their own Entry.
        // Only a pin in that same Entry can be present at activation.
        let reference = self
            .read
            .pins
            .config(activation)
            .filter(|reference| reference.database == agent.to_string())
            .context("missing Agent pin at fixture activation")?;
        Ok((activation, reference))
    }

    pub(super) fn accepted_choice(
        &self,
        input: &ID,
        call: &CallId,
    ) -> Result<(&RecordRef, Option<&intent::Request>)> {
        self.read.accepted_choice(input, call)
    }

    pub(super) fn target(&self, host: Option<&str>) -> anyhow::Result<ID> {
        use anyhow::Context;
        let roots: BTreeSet<_> = self.read.pins.roots().collect();
        let root = match host {
            Some(root) if roots.contains(root) => root,
            Some(_) => anyhow::bail!("Session host has no pinned Agent configuration"),
            None if roots.len() == 1 => *roots.first().unwrap(),
            None => anyhow::bail!("Session has no unambiguous pinned Agent target"),
        };
        self.read.agent_pin(root)?.context("missing Agent pin")?;
        Ok(ID::parse(root)?)
    }

    pub(super) fn pin(&self, agent: &ID) -> anyhow::Result<(&ID, &RecordRef)> {
        use anyhow::Context;
        self.read
            .agent_pin(&agent.to_string())?
            .context("missing Agent pin at this Session frontier")
    }

    pub(super) async fn heads(
        &self,
        db: &Database,
        frontier: &Snapshot,
        agent: &ID,
    ) -> Result<intent::Heads> {
        intent::heads(db, frontier, agent, &self.ancestry).await
    }

    pub(super) fn display(
        &self,
        agent: &ID,
    ) -> anyhow::Result<(Vec<DisplayRow>, Option<PublishedSend>)> {
        let rows = self.read.display_rows()?;
        let sent = self.read.published_send(agent, &rows)?;
        Ok((rows, sent))
    }
}

/// Never return a v2-capable ConversationRead to production history caches or staging.
pub(super) async fn pinned_at(
    db: &Database,
    frontier: &Snapshot,
    txn: &Transaction,
) -> anyhow::Result<PinnedRead> {
    let ancestry = Ancestry::load(db, frontier).await?;
    let read = Box::pin(open_for(
        db,
        frontier,
        txn,
        &ancestry,
        contract::Reader::PinnedClient,
    ))
    .await?;
    read.settings_activation()?;
    Ok(PinnedRead { read, ancestry })
}

/// The disposable writer uses an uncached reader. The cross-crate fixture
/// accepts only v2; core unit tests also exercise the older pinned format.
#[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
pub(super) async fn open_fixture(
    db: &Database,
    frontier: &Snapshot,
    txn: &Transaction,
) -> anyhow::Result<ConversationRead> {
    #[cfg(test)]
    return Ok(Box::pin(open(db, frontier, txn)).await?);
    #[cfg(not(test))]
    Ok(Box::pin(pinned_at(db, frontier, txn)).await?.read)
}

async fn open_for(
    db: &Database,
    frontier: &Snapshot,
    txn: &Transaction,
    ancestry: &Ancestry,
    reader: contract::Reader,
) -> Result<ConversationRead> {
    let (descriptor, descriptor_entries, mut contract) =
        contract::inspect_for(db, frontier, txn, ancestry, reader).await?;
    if descriptor
        .as_ref()
        .is_some_and(contract::Descriptor::frozen_paths)
        || !ancestry.path_entries.is_empty()
        || !paths::registered_stores(txn).await?.is_empty()
    {
        return Err(ConversationError::Unsupported(
            "select a conversation path".into(),
        ));
    }
    let fenced_turn = descriptor
        .as_ref()
        .is_some_and(contract::Descriptor::fenced_turn);
    let fenced_compaction = descriptor
        .as_ref()
        .is_some_and(contract::Descriptor::fenced_compaction);
    let fenced_input_appends = descriptor
        .as_ref()
        .is_some_and(contract::Descriptor::fenced_input_appends);
    let pinned_executions = descriptor
        .as_ref()
        .is_some_and(contract::Descriptor::pinned_executions);
    let alias_call_settings = contract.issues.is_empty()
        && descriptor
            .as_ref()
            .is_some_and(contract::Descriptor::alias_call_settings);
    let legacy_frontier = descriptor.as_ref().map(|d| d.legacy.frontier.clone());
    let mut legacy = if let Some(descriptor) = descriptor.filter(|_| contract.issues.is_empty()) {
        match contract::require_unchanged_legacy(db, frontier, &descriptor.legacy, ancestry).await {
            Ok(()) => match Box::pin(legacy::at(db, &descriptor.legacy)).await {
                Ok(legacy) => legacy,
                Err(error) => {
                    contract.issues.push(error);
                    legacy::LegacyView::default()
                }
            },
            Err(error) => {
                contract.issues.push(error);
                legacy::LegacyView::default()
            }
        }
    } else {
        if contract.issues.is_empty() {
            contract.issues.push(ConversationError::Unsupported(
                "v1 Store traces without a valid descriptor".into(),
            ));
        }
        legacy::LegacyView::default()
    };
    legacy.group_concurrent_tool_results = pinned_executions;
    let mut read = ConversationRead {
        inspection: ConversationInspection {
            descriptor: contract.data,
            issues: contract.issues,
            ..Default::default()
        },
        legacy,
        fenced_turn,
        fenced_compaction,
        fenced_input_appends,
        pinned_executions,
        alias_call_settings,
        pins: Default::default(),
        legacy_frontier,
        descriptor_entries,
        ..Default::default()
    };
    let (pins, pin_originals) = pins::read(db, frontier, txn, ancestry, &read).await?;
    read.pins = pins;
    read.inspection.pins = pin_originals.data;
    read.inspection.issues.extend(pin_originals.issues);
    let entries = entries(db, STORE, frontier).await?;
    let mut originals = Originals::default();
    let mut occurrences = Vec::new();
    for entry in &entries {
        for (hash, text) in originals.delta(entry, STORE)? {
            match atom::decode_v1::<Operation>(&text) {
                Ok(op) => {
                    let id = op.op_id.clone();
                    if read.insert_operation(entry, hash, op) {
                        originals
                            .issues
                            .push(ConversationError::IdentityConflict(id.clone()));
                    }
                    occurrences.push((entry, id));
                }
                Err(error) => originals.issues.push(error),
            }
        }
    }
    if let Err(error) = originals
        .check_materialized::<ConversationStore>(txn, STORE)
        .await
    {
        originals.issues.push(error);
    }
    read.inspection.operations = originals.data;
    read.inspection.issues.extend(originals.issues);
    if read.inspection.issues.is_empty() {
        for (entry, id) in occurrences {
            if let Err(error) = read.validate_operation(entry, &id, db, ancestry, pinned_executions)
            {
                read.inspection.issues.push(error);
            }
        }
    }
    let (provenance, evidence) =
        Box::pin(provenance::read(db, frontier, txn, &read, ancestry)).await?;
    read.inspection.provenance = provenance.data;
    read.inspection.issues.extend(provenance.issues);
    read.provenance = evidence;
    Ok(read)
}
