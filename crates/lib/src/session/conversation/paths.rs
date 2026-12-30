//! A path Store owns only its genesis and local turn records. Main ancestry
//! bounds what may be read; it does not choose which conversation is inherited.
use super::{
    Ancestry, ConversationError as Error, ConversationRead, ConversationStore, Originals, Result,
    atom, contract,
    provenance::{self, Observation},
    record::{Operation, OperationKind, RepresentationId, View},
};
use crate::session::{SessionContextView, history::DisplayRow};
use eidetica::{
    Database, Snapshot, Transaction,
    entry::{Entry, ID},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub(in crate::session) const PREFIX: &str = "conversation_path_v1_";
pub(in crate::session) const ROOT: &str = "conversation_path_v1_root";

/// A conversation Store in one Session, not a read or execution grant.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationPathId {
    pub database: ID,
    pub store: String,
}

/// A successful turn's native publication and exact settlement frontier.
/// The Store may be an ancestor of the path on which the reply is displayed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationPoint {
    pub path: ConversationPathId,
    pub snapshot: Snapshot,
    pub reply: RepresentationId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConversationPath {
    pub id: ConversationPathId,
    /// Latest settled reply on the path, if any. This is not an idle check.
    pub tip: Option<ConversationPoint>,
}

/// An authorized, resolved path, with inherited identities unchanged.
pub struct ConversationPathHistory {
    pub(super) read: ConversationRead,
    turns: Vec<ConversationPoint>,
    #[cfg(any(test, feature = "tui-path-fixture"))]
    pub(in crate::session) unsettled: bool,
}

impl ConversationPathHistory {
    pub fn settled_turns(&self) -> &[ConversationPoint] {
        &self.turns
    }

    pub fn context(&self) -> Result<SessionContextView> {
        self.read.context()
    }

    pub fn display_rows(&self) -> Result<Vec<DisplayRow>> {
        self.read.display_rows()
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Origin {
    database: ID,
    store: String,
    snapshot: Snapshot,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Atom {
    version: u32,
    record: Record,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", deny_unknown_fields)]
enum Record {
    Genesis { origin: Option<Origin> },
    Operation { operation: Box<Operation> },
    Evidence { observation: Box<Observation> },
}

impl From<Operation> for Record {
    fn from(operation: Operation) -> Self {
        Self::Operation {
            operation: Box::new(operation),
        }
    }
}

impl From<Observation> for Record {
    fn from(observation: Observation) -> Self {
        Self::Evidence {
            observation: Box::new(observation),
        }
    }
}

#[cfg(any(
    test,
    feature = "tui-path-fixture",
    all(feature = "tui-inference-fixture", unix)
))]
async fn stage(txn: &Transaction, store: &str, record: impl Into<Record>) -> Result<()> {
    let store = txn.get_store::<ConversationStore>(store).await?;
    atom::stage(
        &store,
        &Atom {
            version: 1,
            record: record.into(),
        },
    )
    .await
}

#[cfg(any(
    test,
    feature = "tui-path-fixture",
    all(feature = "tui-inference-fixture", unix)
))]
pub(super) async fn stage_operation(txn: &Transaction, store: &str, op: Operation) -> Result<()> {
    stage(txn, store, op).await
}

#[cfg(any(
    test,
    feature = "tui-path-fixture",
    all(feature = "tui-inference-fixture", unix)
))]
pub(super) async fn stage_evidence(
    txn: &Transaction,
    store: &str,
    observation: Observation,
) -> Result<()> {
    stage(txn, store, observation).await
}

#[cfg(any(test, feature = "tui-path-fixture"))]
impl From<&ConversationPoint> for Origin {
    fn from(point: &ConversationPoint) -> Self {
        Self {
            database: point.path.database.clone(),
            store: point.path.store.clone(),
            snapshot: point.snapshot.clone(),
        }
    }
}

#[cfg(any(test, feature = "tui-path-fixture"))]
pub(in crate::session) async fn stage_genesis(
    txn: &Transaction,
    store: &str,
    point: Option<&ConversationPoint>,
) -> Result<()> {
    stage(
        txn,
        store,
        Record::Genesis {
            origin: point.map(Origin::from),
        },
    )
    .await
}

#[cfg(any(test, feature = "tui-path-fixture"))]
pub(in crate::session) async fn stage_descriptor(db: &Database, at: &Snapshot) -> Result<()> {
    let txn = db.new_transaction_at(at).await?;
    super::staging::stage_contract(&txn, db, at, contract::FROZEN_PATHS).await?;
    txn.commit().await?;
    Ok(())
}

pub(super) fn is_store(name: &str) -> bool {
    name.starts_with(PREFIX)
}

pub(super) async fn registered_stores(txn: &Transaction) -> Result<BTreeSet<String>> {
    Ok(txn
        .get_index()
        .await?
        .list()
        .await?
        .into_iter()
        .filter(|name| is_store(name))
        .collect())
}

fn valid_name(name: &str) -> bool {
    name == ROOT
        || name.strip_prefix(PREFIX).is_some_and(|suffix| {
            uuid::Uuid::parse_str(suffix).is_ok_and(|id| id.to_string() == suffix)
        })
}

pub(in crate::session) struct Paths {
    ancestry: Ancestry,
    descriptor_entries: BTreeSet<ID>,
    stores: BTreeSet<String>,
}

impl Paths {
    pub(in crate::session) async fn open(
        db: &Database,
        frontier: &Snapshot,
        txn: &Transaction,
    ) -> Result<Option<Self>> {
        let ancestry = Ancestry::load(db, frontier).await?;
        let (descriptor, descriptor_entries, originals) =
            contract::inspect_at(db, frontier, txn, &ancestry).await?;
        if let Some(issue) = originals.issues.into_iter().next() {
            return Err(issue);
        }
        let stores = registered_stores(txn).await?;
        let Some(descriptor) = descriptor.filter(contract::Descriptor::frozen_paths) else {
            if stores.is_empty() && ancestry.path_entries.is_empty() {
                return Ok(None);
            }
            return Err(Error::Unsupported(
                "path Stores without their descriptor".into(),
            ));
        };
        contract::require_unchanged_legacy(db, frontier, &descriptor.legacy, &ancestry).await?;
        if ancestry.has_flat_stores {
            return Err(Error::InvalidScope(
                "flat conversation data in a path Session".into(),
            ));
        }
        if !stores.contains(ROOT)
            || !stores.iter().all(|store| valid_name(store))
            || !stores.iter().eq(ancestry.path_entries.keys())
        {
            return Err(Error::Integrity(
                "missing or invalid path Store registration or genesis".into(),
            ));
        }
        // A frozen cut also needs a valid typed registration at its own snapshot.
        // Check current registration separately so a historical cut cannot hide removal.
        for name in &stores {
            txn.get_store::<ConversationStore>(name).await?;
        }
        Ok(Some(Self {
            ancestry,
            descriptor_entries,
            stores,
        }))
    }

    pub(in crate::session) async fn list(
        &self,
        db: &Database,
        at: &Snapshot,
    ) -> Result<Vec<ConversationPath>> {
        let mut paths = Vec::new();
        for store in &self.stores {
            let id = ConversationPathId {
                database: db.root_id().clone(),
                store: store.clone(),
            };
            let mut resolved = self.resolve(db, at, &id, None).await?;
            paths.push(ConversationPath {
                id,
                tip: resolved.turns.pop(),
            });
        }
        Ok(paths)
    }

    pub(in crate::session) async fn resolve(
        &self,
        db: &Database,
        at: &Snapshot,
        path: &ConversationPathId,
        point: Option<&ConversationPoint>,
    ) -> Result<ConversationPathHistory> {
        if &path.database != db.root_id() {
            return Err(Error::InvalidScope(
                "path belongs to another Session".into(),
            ));
        }
        let mut name = path.store.clone();
        let mut cut = point.map(|point| point.snapshot.clone());
        let mut seen = BTreeSet::new();
        let mut segments = Vec::new();
        loop {
            if !seen.insert(name.clone()) {
                return Err(Error::InvalidScope("cyclic conversation origin".into()));
            }
            let segment = self.segment(db, at, &name, cut.as_ref()).await?;
            let next = segment
                .origin
                .as_ref()
                .map(|origin| (origin.store.clone(), origin.snapshot.clone()));
            segments.push(segment);
            let Some((parent, snapshot)) = next else {
                break;
            };
            name = parent;
            cut = Some(snapshot);
        }

        let mut selected = Selection {
            read: ConversationRead {
                fenced_turn: true,
                frozen_paths: true,
                descriptor_entries: self.descriptor_entries.clone(),
                ..Default::default()
            },
            ..Default::default()
        };
        for segment in segments.into_iter().rev() {
            segment.append(db, &mut selected)?;
        }
        for (entry, id) in selected.operations {
            selected
                .read
                .validate_operation(entry, &id, db, &self.ancestry, true)?;
        }
        let mut issues = Vec::new();
        selected.read.provenance = Box::pin(provenance::validate(
            db,
            &selected.read,
            &self.ancestry,
            selected.evidence,
            None,
            &mut issues,
        ))
        .await?;
        if let Some(issue) = issues.into_iter().next() {
            return Err(issue);
        }
        selected.read.effective()?;
        if point.is_some_and(|point| selected.turns.last() != Some(point)) {
            return Err(Error::InvalidScope(
                "point differs from the signed settlement".into(),
            ));
        }
        Ok(ConversationPathHistory {
            read: selected.read,
            turns: selected.turns,
            #[cfg(any(test, feature = "tui-path-fixture"))]
            unsettled: selected.unsettled,
        })
    }

    async fn segment<'a>(
        &'a self,
        db: &Database,
        at: &Snapshot,
        name: &str,
        cut: Option<&Snapshot>,
    ) -> Result<Segment<'a>> {
        let entries = self
            .ancestry
            .path_entries
            .get(name)
            .ok_or_else(|| Error::Missing(format!("path Store {name}")))?;
        let prefix = cut.map(|cut| self.ancestry.prefix(cut)).transpose()?;
        let mut entries: Vec<_> = entries
            .iter()
            .filter(|entry| {
                prefix
                    .as_ref()
                    .is_none_or(|prefix| prefix.contains(entry.id_ref()))
            })
            .collect();
        entries.sort_unstable_by_key(|entry| (entry.height(), entry.id_ref()));
        let last = entries
            .last()
            .ok_or_else(|| Error::Missing("path genesis at selected cut".into()))?;
        if cut.is_some_and(|cut| cut.tips() != [last.id()]) {
            return Err(Error::InvalidScope(
                "path cut must be one of its own signed entries".into(),
            ));
        }
        let mut originals = Originals::default();
        let mut records = Vec::new();
        let mut genesis = None;
        let mut previous = None;
        for entry in entries {
            let parents = self.ancestry.prefix(&Snapshot::from(entry.parents()?))?;
            // Compare against *all* signed writes in this main prefix, not only
            // the winning materialization or whichever Store tip it retained.
            if entry.subtree_parents(name)?.iter().ne(previous)
                || previous.is_some_and(|id| !parents.contains(id))
                || entry.subtrees().iter().filter(|s| is_store(s)).count() != 1
            {
                return Err(Error::InvalidScope("nonlinear path Store history".into()));
            }
            if self.descriptor_entries.is_disjoint(&parents) {
                return Err(Error::InvalidScope(
                    "path write did not observe its descriptor".into(),
                ));
            }
            let prior_count = originals.data.atoms.len();
            let atoms = originals.delta(entry, name)?;
            if let Some(issue) = originals.issues.pop() {
                return Err(issue);
            }
            if atoms.is_empty() || prior_count + atoms.len() != originals.data.atoms.len() {
                return Err(Error::Integrity("empty or repeated path delta".into()));
            }
            let mut local = Vec::new();
            for (hash, text) in atoms {
                match atom::decode_v1::<Atom>(&text)?.record {
                    Record::Genesis { origin } if previous.is_none() && genesis.is_none() => {
                        if let Some(origin) = &origin
                            && (&origin.database != db.root_id()
                                || origin.store == name
                                || !matches!(origin.snapshot.tips(), [tip] if parents.contains(tip)))
                        {
                            return Err(Error::InvalidScope(
                                "origin is not a prior cut in this Session".into(),
                            ));
                        }
                        genesis = Some(origin);
                    }
                    Record::Genesis { .. } => {
                        return Err(Error::Integrity("multiple or late path genesis".into()));
                    }
                    record => local.push((hash, record)),
                }
            }
            records.push((entry, local));
            previous = Some(entry.id_ref());
        }
        let origin = genesis.ok_or_else(|| Error::Missing("path genesis".into()))?;
        if (name == ROOT) != origin.is_none() {
            return Err(Error::Integrity("only the root path has no origin".into()));
        }
        let txn = db.new_transaction_at(cut.unwrap_or(at)).await?;
        originals
            .check_materialized::<ConversationStore>(&txn, name)
            .await?;
        Ok(Segment {
            name: name.into(),
            origin,
            frozen: cut.is_some(),
            records,
        })
    }
}

type Delta<'a> = (&'a Entry, Vec<(String, Record)>);

struct Segment<'a> {
    name: String,
    origin: Option<Origin>,
    frozen: bool,
    records: Vec<Delta<'a>>,
}

#[derive(Default)]
struct Selection<'a> {
    read: ConversationRead,
    operations: Vec<(&'a Entry, String)>,
    evidence: Vec<provenance::LocatedRecord<'a>>,
    turns: Vec<ConversationPoint>,
    #[cfg(any(test, feature = "tui-path-fixture"))]
    unsettled: bool,
}

impl<'a> Segment<'a> {
    fn append(self, db: &Database, selected: &mut Selection<'a>) -> Result<()> {
        use super::turn::{AcceptedInput, Completion};
        let mut active: Option<AcceptedInput> = None;
        let mut settled = false;
        for (index, (entry, records)) in self.records.into_iter().enumerate() {
            let mut accepted = None;
            let mut completion: Option<Completion> = None;
            for (_, record) in &records {
                if let Record::Evidence { observation } = record {
                    match observation.as_ref() {
                        Observation::InputAccepted { input } => {
                            if active.is_some()
                                || accepted.replace(input).is_some()
                                || input.branch != input.request()
                                || input.attempt != input.fact.operation
                            {
                                return Err(Error::InvalidScope(
                                    "overlapping or unbound path input".into(),
                                ));
                            }
                        }
                        Observation::TurnCompleted { completion: end } => match completion {
                            None => completion = Some(end.clone()),
                            Some(_) => {
                                return Err(Error::IdentityConflict(
                                    "ambiguous path settlement".into(),
                                ));
                            }
                        },
                        _ => {}
                    }
                }
            }
            if index == 0 && self.origin.is_some() && accepted.is_none() {
                return Err(Error::Missing(
                    "child genesis lacks its first accepted input".into(),
                ));
            }
            if let Some(input) = accepted {
                active = Some(input.clone());
            }
            settled = completion.is_some();
            for (hash, record) in records {
                let input = active
                    .as_ref()
                    .ok_or_else(|| Error::InvalidScope("record outside a path turn".into()))?;
                match record {
                    Record::Operation { operation: op } => {
                        if op.branch_id != input.branch {
                            return Err(Error::InvalidScope(
                                "operation outside its path turn".into(),
                            ));
                        }
                        // A frozen path supports only terminal publication as
                        // a replacement. Summary coverage has no path contract.
                        if op.outputs.iter().any(|output| output.view == View::Summary)
                            || (op.kind == OperationKind::Replace
                                && completion
                                    .as_ref()
                                    .is_none_or(|end| end.publication != op.op_id))
                        {
                            return Err(Error::Unsupported(
                                "compaction on a conversation path".into(),
                            ));
                        }
                        let id = op.op_id.clone();
                        if selected.read.operations.contains_key(&id) {
                            return Err(Error::IdentityConflict(id));
                        }
                        selected.read.insert_operation(entry, hash, *op);
                        selected.operations.push((entry, id));
                    }
                    Record::Evidence { observation } => {
                        match observation.as_ref() {
                            Observation::InputAccepted { .. } => {}
                            Observation::TurnCompleted { completion }
                                if completion.attempt == input.attempt => {}
                            other
                                if other.call_key().is_some_and(|(call, attempt, _)| {
                                    call.request == input.request()
                                        && call.branch == input.branch
                                        && attempt == input.attempt
                                }) => {}
                            _ => {
                                return Err(Error::InvalidScope(
                                    "evidence outside its path turn".into(),
                                ));
                            }
                        }
                        selected.evidence.push((
                            entry,
                            hash,
                            provenance::Record {
                                version: 1,
                                observation: *observation,
                            },
                        ));
                    }
                    Record::Genesis { .. } => unreachable!("genesis is read separately"),
                }
            }
            if let Some(completion) = completion {
                let publication =
                    super::turn::operation_in(&selected.read, entry, &completion.publication)?;
                selected.turns.push(ConversationPoint {
                    path: ConversationPathId {
                        database: db.root_id().clone(),
                        store: self.name.clone(),
                    },
                    snapshot: Snapshot::from([entry.id()]),
                    reply: publication.representation_id(0),
                });
                active = None;
            }
        }
        if self.frozen && (!settled || active.is_some()) {
            return Err(Error::InvalidScope(
                "frozen path cut does not end in a settled reply".into(),
            ));
        }
        #[cfg(any(test, feature = "tui-path-fixture"))]
        {
            selected.unsettled = active.is_some();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
