//! Sparse defaults for pinned Agents. The mutable Doc is not
//! authoritative: two offline peers can replace the same Agent's entire value.
//! Only the signed writes maximal in the selected main ancestry count.
mod value;

use super::{Ancestry, ConversationError as Error, Result, atom};
use crate::native_doc::{decode_field_key, field_key};
#[cfg(test)]
use crate::session::Session;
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
#[cfg(test)]
pub(in crate::session) use value::{Change, Patch, SettingsPatch};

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
}

#[cfg(test)]
pub(in crate::session) async fn read_at(db: &Database, at: &Snapshot, agent: &ID) -> Result<Heads> {
    read_observed(db, at, agent, at).await
}

#[cfg(test)]
async fn read_observed(
    db: &Database,
    at: &Snapshot,
    agent: &ID,
    observed: &Snapshot,
) -> Result<Heads> {
    let history = Box::pin(Session::history_at(db, at)).await?;
    if Box::pin(history.agent_pin(agent)).await?.is_none() {
        return Err(Error::Missing("Agent is not pinned in this Session".into()));
    }
    let ancestry = Ancestry::load(db, at).await?;
    let heads = heads(db, at, agent, &ancestry).await?;
    if observed != at {
        let seen = ancestry.prefix(observed)?;
        if heads.alternatives().keys().any(|id| !seen.contains(id)) {
            return Err(Error::InvalidScope("stale Agent intent edit".into()));
        }
    }
    Ok(heads)
}

pub(super) async fn heads(
    db: &Database,
    at: &Snapshot,
    agent: &ID,
    ancestry: &Ancestry,
) -> Result<Heads> {
    if !ancestry.intent_entries.is_empty() {
        // Check registration on a scratch transaction, not the input writer.
        let scratch = db.new_transaction_at(at).await?;
        scratch.get_index().await?.get_entry(STORE).await?;
        scratch.get_store::<IntentStore>(STORE).await?;
    }
    let mut heads = Heads::default();
    let mut parents = Vec::new();
    for entry in &ancestry.intent_entries {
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
#[derive(Default)]
pub(in crate::session) struct Submission {
    pub(in crate::session) edit: Option<(Snapshot, Edit)>,
    pub(in crate::session) one_call: Option<Request>,
}

#[cfg(test)]
impl super::ConversationRead {
    pub(in crate::session) fn addressed_input(
        &self,
        entry: &ID,
        pin: &ID,
        call: &super::CallId,
    ) -> Result<&super::turn::AcceptedInput> {
        self.provenance
            .inputs
            .get(&call.request)
            .and_then(|(id, input)| {
                (id == entry && input.pin.as_ref() == Some(pin) && input.branch == call.branch)
                    .then_some(input)
            })
            .ok_or_else(|| Error::InvalidScope("call does not answer this input".into()))
    }
}

#[cfg(test)]
pub(in crate::session) enum Edit {
    Patch(Patch),
    // Never apply a partial patch to an arbitrary winner of a conflict.
    Resolve(Value),
}

/// Stage once in the host's input transaction at `at`, returning the default
/// for that input. The caller owns the commit. Compare only the addressed
/// Agent's writes: unrelated intervening messages need not stale the edit.
#[cfg(test)]
pub(in crate::session) async fn stage(
    db: &Database,
    at: &Snapshot,
    txn: &Transaction,
    agent: &ID,
    observed: &Snapshot,
    edit: Edit,
) -> Result<Value> {
    if txn.get_local_data::<Doc>(STORE)?.is_some() || !db.current_permission().await?.can_write() {
        return Err(Error::InvalidScope(
            "expected one authorized intent edit".into(),
        ));
    }
    let heads = read_observed(db, at, agent, observed).await?;
    let value = match edit {
        Edit::Patch(patch) => {
            let prior = heads.agreed()?;
            let next = prior.patched(patch)?;
            if prior == next {
                return Ok(prior);
            }
            next
        }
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
