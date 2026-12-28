//! Sparse defaults for pinned Agents. The mutable Doc is not
//! authoritative: two offline peers can replace the same Agent's entire value.
//! Only the signed writes maximal in the selected main ancestry count.
mod value;

use super::{Ancestry, ConversationError as Error, Result, atom};
#[cfg(test)]
pub(in crate::session) use crate::inference::Change;
#[cfg(test)]
pub(in crate::session) use crate::inference::SettingsPatch;
#[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
pub(in crate::session) use crate::inference::{DefaultsPatch as Patch, ObservedChoice};
use crate::native_doc::{decode_field_key, field_key};
#[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
use crate::{inference::ComposerBinding, session::Session};
use eidetica::{
    Database, Snapshot, Transaction,
    crdt::Doc,
    entry::{Entry, ID},
    store::DocStore,
};
use std::collections::BTreeMap;
pub(in crate::session) use value::Request;
#[cfg(test)]
pub(crate) use value::Settings;
pub use value::Value;

pub(in crate::session) const STORE: &str = "conversation_inference_intent_v1";
pub(in crate::session) struct IntentStore(pub(in crate::session) DocStore);
super::doc_store!(IntentStore, "chaz/conversation-inference-intent:v1");

// One canonical Text field per Agent. Even the last reset writes `{}`: this
// must supersede the previous value and can race a concurrent nonempty edit.
fn decode(entry: &Entry) -> Result<(ID, Value)> {
    let doc = atom::decode_doc(entry.data(STORE)?)?;
    let invalid = || Error::Integrity("expected one sparse Agent intent".into());
    let (key, raw) = doc.iter().next().ok_or_else(invalid)?;
    let root = decode_field_key(key)?;
    let agent = ID::parse(&root).map_err(|_| invalid())?;
    let value: Value = atom::decode(raw.as_text().ok_or_else(invalid)?)?;
    value.validate()?;
    // Doc iteration hides tombstones. Compare the complete envelope, including
    // key encoding, sparse shape, and absence of other mutations.
    let mut expected = Doc::new();
    expected.set(field_key(&agent.to_string()), atom::encode(&value)?);
    if serde_json::to_value(doc)? != serde_json::to_value(expected)? {
        return Err(invalid());
    }
    Ok((agent, value))
}

#[derive(Debug, Default)]
pub(in crate::session) struct Heads(BTreeMap<ID, Value>);

impl Heads {
    pub(in crate::session) fn alternatives(&self) -> &BTreeMap<ID, Value> {
        &self.0
    }

    pub(in crate::session) fn into_alternatives(self) -> BTreeMap<ID, Value> {
        self.0
    }

    pub(in crate::session) fn agreed(&self) -> Result<Value> {
        let mut values = self.0.values();
        let value = values.next().cloned().unwrap_or_default();
        if values.any(|other| other != &value) {
            return Err(Error::IdentityConflict("concurrent Agent defaults".into()));
        }
        Ok(value)
    }

    #[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
    fn matches(&self, binding: &ComposerBinding, db: &Database, agent: &ID, pin: &ID) -> bool {
        &binding.session == db.root_id()
            && &binding.agent == agent
            && &binding.pin == pin
            && self.0.keys().eq(binding.intent_heads.iter())
    }
}

#[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
pub(in crate::session) async fn read_at(db: &Database, at: &Snapshot, agent: &ID) -> Result<Heads> {
    Ok(read_choice_at(db, at, agent).await?.1)
}

#[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
async fn read_choice_at(db: &Database, at: &Snapshot, agent: &ID) -> Result<(ID, Heads)> {
    let history = Box::pin(Session::history_at(db, at)).await?;
    let read = Box::pin(history.fixture_read()).await?;
    let (pin, _) = read
        .agent_pin(&agent.to_string())?
        .ok_or_else(|| Error::Missing("Agent is not pinned in this Session".into()))?;
    let ancestry = Ancestry::load(db, at).await?;
    Ok((pin.clone(), heads(db, at, agent, &ancestry).await?))
}

pub(super) async fn heads(
    db: &Database,
    at: &Snapshot,
    agent: &ID,
    ancestry: &Ancestry,
) -> Result<Heads> {
    // The selected cut can be an accepted input within this verified read.
    // Later edits (including the first use of the Store) are out of scope.
    if ancestry.intent_entries.is_empty() {
        return Ok(Heads::default());
    }
    let prefix = ancestry.prefix(at)?;
    if ancestry
        .intent_entries
        .iter()
        .any(|entry| prefix.contains(entry.id_ref()))
    {
        // Check registration on a scratch transaction, not the input writer.
        let scratch = db.new_transaction_at(at).await?;
        scratch.get_index().await?.get_entry(STORE).await?;
        scratch.get_store::<IntentStore>(STORE).await?;
    }
    let mut heads = Heads::default();
    let mut parents = Vec::new();
    for entry in &ancestry.intent_entries {
        if !prefix.contains(entry.id_ref()) {
            continue;
        }
        let (root, value) = decode(entry)?;
        if root == *agent {
            parents.extend(entry.parents()?);
            heads.0.insert(entry.id(), value);
        }
    }
    // One walk of the union of strict prefixes, independent of traversal
    // order and without rescanning a long shared history for every write.
    let superseded = ancestry.prefix(&Snapshot::from(parents))?;
    heads.0.retain(|id, _| !superseded.contains(id));
    Ok(heads)
}

#[cfg(test)]
pub(in crate::session) type Submission = crate::inference::Submission<Edit>;

#[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
impl ObservedChoice {
    #[cfg(test)]
    pub(in crate::session) async fn read_at(
        db: &Database,
        at: &Snapshot,
        agent: &ID,
    ) -> Result<Self> {
        let (pin, heads) = read_choice_at(db, at, agent).await?;
        Ok(Self {
            binding: ComposerBinding {
                session: db.root_id().clone(),
                agent: agent.clone(),
                pin,
                intent_heads: heads.0.into_keys().collect(),
            },
            frontier: at.clone(),
        })
    }

    pub(in crate::session) async fn validate(
        &self,
        db: &Database,
        at: &Snapshot,
        agent: &ID,
        pin: &ID,
    ) -> Result<Heads> {
        let stale = || Error::InvalidScope("stale composer binding".into());
        let ancestry = Ancestry::load(db, at).await?;
        // A cut can become reachable from current tips without being an
        // ancestor of the actual parents of this transaction.
        ancestry.prefix(&self.frontier)?;
        let current = heads(db, at, agent, &ancestry).await?;
        if !current.matches(&self.binding, db, agent, pin) {
            return Err(stale());
        }
        if &self.frontier != at {
            let (observed_pin, observed) = read_choice_at(db, &self.frontier, agent).await?;
            if !observed.matches(&self.binding, db, agent, &observed_pin) {
                return Err(stale());
            }
        }
        Ok(current)
    }
}

impl super::ConversationRead {
    pub(in crate::session) fn accepted_choice(
        &self,
        entry: &ID,
        call: &super::CallId,
    ) -> Result<(&super::RecordRef, Option<&Request>)> {
        let (pin, reference) = self
            .accepted_agent_pin(entry)?
            .ok_or_else(|| Error::Missing("accepted pin".into()))?;
        self.provenance
            .inputs
            .get(&call.request)
            .and_then(|(id, input)| {
                (id == entry && input.pin.as_ref() == Some(pin) && input.branch == call.branch)
                    .then_some((reference, input.one_call.as_ref()))
            })
            .ok_or_else(|| Error::InvalidScope("call does not answer this input".into()))
    }
}

#[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
pub(in crate::session) enum Edit {
    Patch(Patch),
    // Never apply a partial patch to an arbitrary winner of a conflict.
    #[cfg(test)]
    Resolve(Value),
}

#[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
impl From<Patch> for Edit {
    fn from(patch: Patch) -> Self {
        Self::Patch(patch)
    }
}

/// Stage once in the host's input transaction at `at`, returning the default
/// for that input. The caller owns the commit and supplies the addressed
/// Agent's heads validated at the input's parents.
#[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
pub(in crate::session) async fn stage(
    db: &Database,
    txn: &Transaction,
    agent: &ID,
    heads: Heads,
    edit: Edit,
) -> Result<Value> {
    if txn.get_local_data::<Doc>(STORE)?.is_some() || !db.current_permission().await?.can_write() {
        return Err(Error::InvalidScope(
            "expected one authorized intent edit".into(),
        ));
    }
    let value = match edit {
        Edit::Patch(patch) => {
            let prior = heads.agreed()?;
            let next = prior.patched(patch)?;
            if prior == next {
                return Ok(prior);
            }
            next
        }
        #[cfg(test)]
        Edit::Resolve(value) => {
            if heads.agreed().is_ok() {
                return Err(Error::InvalidScope("no Agent intent conflict".into()));
            }
            value.validate()?;
            value
        }
    };
    txn.get_store::<IntentStore>(STORE)
        .await?
        .0
        .set(field_key(&agent.to_string()), atom::encode(&value)?)
        .await?;
    Ok(value)
}
