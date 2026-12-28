//! Validate v2 native results. Resolve sparse fields from signed writes,
//! never from the current Agent or a sibling's materialized settings.
#[cfg(test)]
mod tests;
mod transport;
mod wire;
#[cfg(test)]
use super::record::NativeResponse;
#[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
use super::staging;
use super::{CallId, CallInput};
pub(super) use transport::Transports;
#[cfg(test)]
pub(super) use transport::stage_rejection;
use transport::{Outcome, Rejection, Responded, Transport};

use super::{
    Ancestry, CallMessageBinding, ConversationRead, FactId, Originals, atom,
    provenance::{
        self, Accounting, Evidence, ModelExecution, Observation, ProvenanceStore, Record,
    },
    record::{Fact, Payload},
    turn,
};
use crate::{
    cache::CacheOptions,
    config::{ModelApi, ReasoningControl, ReasoningEffort},
    native_doc::field_key,
};
use anyhow::{Context, Result, ensure};
use eidetica::{
    Database, Entry, PublicKey, Snapshot, Transaction,
    auth::{SigKey, crypto::verify_entry_signature},
    crdt::Doc,
    entry::ID,
    store::DocStore,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub(in crate::session) const STORE: &str = "fixture_call_settings";
struct SettingsStore(DocStore);
super::doc_store!(SettingsStore, "chaz/fixture-call-settings:v1");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[allow(
    clippy::enum_variant_names,
    reason = "Variants name the exact wire fields"
)]
pub(in crate::session) enum Output {
    MaxTokens(u32),
    MaxCompletionTokens(u32),
    MaxOutputTokens(u32),
}

// No skip_serializing_if: null is a recorded omission, not inheritance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::session) struct Settings {
    pub candidate_id: String,
    pub requested_model: String,
    pub reasoning: Option<ReasoningControl>,
    pub output: Option<Output>,
    pub window: Option<usize>,
    pub context_ceiling: usize,
    pub output_reserve: usize,
    pub cache: CacheOptions,
}

type Fields = BTreeMap<String, String>;
pub(super) type Rows = BTreeMap<String, Fields>;

impl Settings {
    pub(in crate::session) fn api(&self) -> Result<ModelApi> {
        // This fixture always applies an explicit Responses cap, so the wire
        // field disambiguates the API without another persisted setting.
        if let Some(Output::MaxOutputTokens(limit)) = self.output {
            ensure!(
                limit != 0
                    && limit as usize == self.output_reserve
                    && match self.reasoning {
                        None => true,
                        Some(ReasoningControl::Object(effort)) => effort != ReasoningEffort::Max,
                        Some(ReasoningControl::TopLevel(_)) => false,
                    }
                    && self.cache == CacheOptions::default(),
                "invalid recorded Responses controls"
            );
            return Ok(ModelApi::Responses);
        }
        Ok(ModelApi::ChatCompletions)
    }

    fn fields(&self) -> Result<Fields> {
        ensure!(
            !self.candidate_id.trim().is_empty()
                && !self.requested_model.trim().is_empty()
                && self.output_reserve < self.context_ceiling
                && self.window.is_none_or(|w| w >= self.context_ceiling)
                && !matches!(
                    self.output,
                    Some(Output::MaxTokens(0) | Output::MaxCompletionTokens(0))
                ),
            "invalid recorded settings"
        );
        self.api()?;
        // No indexed message anchors until the adapter validates those slots.
        self.cache.validate(&[])?;
        let serde_json::Value::Object(fields) = serde_json::to_value(self)? else {
            unreachable!()
        };
        fields
            .into_iter()
            .map(|(k, v)| Ok((k, atom::encode(&v)?)))
            .collect()
    }

    fn decode(fields: &Fields) -> Result<Self> {
        let values: BTreeMap<_, serde_json::Value> = fields
            .iter()
            .map(|(k, v)| Ok((k, atom::decode(v)?)))
            .collect::<Result<_>>()?;
        let settings: Self = serde_json::from_value(serde_json::to_value(values)?)?;
        // In particular serde would accept a missing Option as an omission.
        ensure!(
            settings.fields()? == *fields,
            "incomplete or noncanonical settings"
        );
        Ok(settings)
    }

    fn controls(&self) -> Result<BTreeMap<String, serde_json::Value>> {
        let mut fields: BTreeMap<_, _> = serde_json::from_value(serde_json::to_value(self)?)?;
        fields.remove("requested_model");
        Ok(fields)
    }

    fn budget(&self) -> usize {
        self.context_ceiling - self.output_reserve
    }
}

fn signer(key: &SigKey) -> Result<PublicKey> {
    let public = key
        .hint()
        .pubkey
        .as_ref()
        .context("missing concrete signer")?;
    ensure!(
        *key == SigKey::from_pubkey(public),
        "expected direct signer"
    );
    Ok(public.clone())
}

fn lane(
    read: &ConversationRead,
    input: &turn::AcceptedInput,
    call: &CallId,
    attempt: &str,
    key: &PublicKey,
) -> Result<String> {
    ensure!(
        input.request() == call.request && input.branch == call.branch && input.attempt == attempt,
        "wrong accepted call or attempt"
    );
    let config = input
        .pin
        .as_ref()
        .and_then(|pin| read.pins.config(pin))
        .context("missing accepted Agent pin")?;
    Ok(field_key(&format!("{}:{key}:", config.database)))
}

fn delta(doc: &Doc, lane: &str) -> Result<Fields> {
    let mut expected = Doc::new();
    let mut fields = Fields::new();
    for (key, raw) in doc.iter() {
        let name = key.strip_prefix(lane).context("foreign settings lane")?;
        let text = raw.as_text().context("expected settings text")?;
        fields.insert(name.to_owned(), text.to_owned());
        expected.set(key.clone(), text.to_owned());
    }
    ensure!(
        !fields.is_empty() && serde_json::to_value(doc)? == serde_json::to_value(expected)?,
        "invalid settings delta"
    );
    Ok(fields)
}

struct Write {
    entry: ID,
    parents: BTreeSet<ID>,
    fields: Fields,
}

// Incomparable writes must agree before a field can be inherited.
fn inherited(writes: &[Write], cut: &BTreeSet<ID>) -> Result<Fields> {
    let mut row = Fields::new();
    for write in writes.iter().filter(|w| cut.contains(&w.entry)) {
        for (name, text) in &write.fields {
            if writes.iter().any(|later| {
                cut.contains(&later.entry)
                    && later.parents.contains(&write.entry)
                    && later.fields.contains_key(name)
            }) {
                continue;
            }
            ensure!(
                row.insert(name.clone(), text.clone())
                    .is_none_or(|old| old == *text),
                "ambiguous settings"
            );
        }
    }
    Ok(row)
}

// Input and completion atoms retain their v1 codec. Single responses retain
// their v2 bytes; only a retry uses the explicit ordinal-one result tag.
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
enum Native {
    ModelExecuted { result: ResultV2 },
    RetryExecuted { result: ResultV2 },
    RejectedBeforeExecution { receipt: Rejection },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResultV2 {
    response: FactId,
    messages: Vec<CallMessageBinding>,
    tools: Vec<FactId>,
    accounting: Measurements,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Measurements {
    agent: String,
    timestamp: chrono::DateTime<chrono::Utc>,
    input_tokens: u64,
    output_tokens: u64,
    prices: Option<crate::backends::ModelInfo>,
}

impl ResultV2 {
    fn project(self, used: &Settings) -> Result<Record> {
        let measured = self.accounting;
        let result = ModelExecution {
            response: self.response,
            requested_model: used.requested_model.clone(),
            cache: serde_json::to_value(&used.cache)?,
            messages: self.messages,
            tools: self.tools,
            accounting: Box::new(Accounting {
                agent: measured.agent,
                timestamp: measured.timestamp,
                request_budget_tokens: Some(used.budget()),
                input_tokens: measured.input_tokens,
                output_tokens: measured.output_tokens,
                prices: measured.prices,
            }),
        };
        Ok(Record {
            version: 2,
            observation: Observation::ModelExecuted {
                result: Box::new(result),
            },
        })
    }
}

async fn materialized(txn: &Transaction) -> Result<Doc> {
    txn.get_index().await?.get_entry(STORE).await?;
    Ok(txn
        .get_store::<SettingsStore>(STORE)
        .await?
        .0
        .get_all()
        .await?)
}

pub(super) async fn read(
    db: &Database,
    txn: &Transaction,
    conversation: &ConversationRead,
    ancestry: &Ancestry,
    entries: &[Entry],
    originals: &mut Originals,
) -> Result<Evidence> {
    // Retain all signed originals for inspection even when a payload fails.
    let mut deltas = Vec::new();
    for entry in entries {
        deltas.push((entry, originals.delta(entry, provenance::STORE)?));
    }
    originals
        .check_materialized::<ProvenanceStore>(txn, provenance::STORE)
        .await?;
    let mut authored = Vec::new();
    let mut inputs = BTreeMap::new();
    let mut results = BTreeMap::new();
    for (entry, delta) in deltas {
        for (hash, text) in delta {
            let envelope: serde_json::Value = atom::decode(&text)?;
            match envelope["version"].as_u64() {
                Some(1) => {
                    ensure!(
                        envelope["observation"]["kind"]
                            .as_str()
                            .is_some_and(|kind| kind != "ModelExecuted"),
                        "v1 model result under v2 descriptor"
                    );
                    let record: Record = serde_json::from_value(envelope)?;
                    if let Observation::InputAccepted { input } = &record.observation {
                        ensure!(
                            inputs
                                .insert(input.request(), (entry, input.clone()))
                                .is_none(),
                            "duplicate accepted input"
                        );
                    }
                    authored.push((entry, hash, record));
                }
                Some(2) => {
                    let record: Record<Native> = serde_json::from_value(envelope)?;
                    ensure!(
                        results
                            .insert(entry.id(), (hash, record.observation))
                            .is_none(),
                        "multiple native results"
                    );
                }
                _ => anyhow::bail!("unsupported provenance version"),
            }
        }
    }
    ensure!(
        ancestry
            .settings_entries
            .iter()
            .all(|id| results.contains_key(id)),
        "standalone settings"
    );

    // The provenance traversal is parent-first, but never use traversal order
    // for inheritance. A sibling may have finished before this response.
    let mut lanes: BTreeMap<String, Vec<Write>> = BTreeMap::new();
    let mut projections = BTreeMap::new();
    let mut transports = Transports::default();
    for entry in entries {
        let Some((hash, result)) = results.remove(entry.id_ref()) else {
            continue;
        };
        let key = signer(&entry.auth().key)?;
        ensure!(
            entry.root().as_ref() == Some(db.root_id())
                && verify_entry_signature(entry, &key).is_ok()
                && db.verify_entry_signature(entry.id()).await?,
            "invalid result signature"
        );
        let (call, attempt, ordinal) = result.identity(conversation, entry, &inputs)?;
        let parents = ancestry.prefix(&Snapshot::from(entry.parents()?))?;
        let (owner, input) = inputs
            .get(&call.request)
            .context("missing accepted input")?;
        ensure!(
            parents.contains(owner.id_ref()),
            "unobserved accepted input"
        );
        let address = lane(conversation, input, &call, &attempt, &key)?;
        if ordinal == 1 {
            let prior = transports
                .get(&(call.clone(), attempt.clone(), 0))
                .context("retry without receipt")?;
            ensure!(
                parents.contains(&prior.entry)
                    && prior.signer == key
                    && matches!(prior.outcome, Outcome::Rejected(..)),
                "retry lacks same-executor ancestral rejection"
            );
        }
        let writes = lanes.entry(address.clone()).or_default();
        let mut row = inherited(writes, &parents)?;
        if entry.in_subtree(STORE) {
            let fields = delta(&atom::decode_doc(entry.data(STORE)?)?, &address)?;
            for (name, value) in &fields {
                ensure!(
                    row.insert(name.clone(), value.clone()).as_ref() != Some(value),
                    "redundant settings write"
                );
            }
            writes.push(Write {
                entry: entry.id(),
                parents: parents.clone(),
                fields,
            });
        }
        let used = Settings::decode(&row)?;
        let at = db.new_transaction_at(&Snapshot::from([entry.id()])).await?;
        let doc = materialized(&at).await?;
        let actual: Fields = doc
            .iter()
            .filter_map(|(k, v)| Some((k.strip_prefix(&address)?.to_owned(), v)))
            .map(|(k, v)| Ok((k, v.as_text().context("expected settings text")?.to_owned())))
            .collect::<Result<_>>()?;
        ensure!(
            actual == row,
            "settings materialization disagrees with signed history"
        );
        if ordinal == 1 || matches!(result, Native::RejectedBeforeExecution { .. }) {
            transport::validate_route(input, &used, ordinal)?;
        }
        let outcome = match result {
            Native::RejectedBeforeExecution { receipt } => {
                let rejected = receipt.project(db, entry, input, &used)?;
                provenance::validate_input(
                    db,
                    entry,
                    &parents,
                    &rejected.input,
                    conversation,
                    ancestry,
                    true,
                )?;
                provenance::own_exchanges(conversation, &inputs, &rejected.input)?;
                Outcome::Rejected(
                    #[cfg(test)]
                    Box::new(rejected),
                )
            }
            Native::ModelExecuted { result } | Native::RetryExecuted { result } => {
                let outcome = Outcome::Responded(Responded {
                    fact: result.response.clone(),
                    candidate: used.candidate_id.clone(),
                    reasoning: used.reasoning,
                });
                authored.push((entry, hash, result.project(&used)?));
                projections.insert(entry.id(), used);
                outcome
            }
        };
        ensure!(
            transports
                .insert(
                    (call, attempt, ordinal),
                    Transport {
                        entry: entry.id(),
                        signer: key,
                        outcome
                    }
                )
                .is_none(),
            "duplicate transport outcome"
        );
    }
    // Reuse the normal accepted-pin, attempt, selection, native FactId and
    // accounting checks. Never expose a projection if any link failed.
    let mut evidence = Box::pin(provenance::validate(
        db,
        conversation,
        ancestry,
        authored,
        Some(&projections),
        &mut originals.issues,
    ))
    .await?;
    if !originals.issues.is_empty() || !conversation.inspection.issues.is_empty() {
        return Ok(Evidence::default());
    }
    evidence.transports = transports;
    for (id, used) in projections {
        let key = evidence.model_entries.get(&id).context("unbound result")?;
        let input = evidence
            .calls
            .get_mut(key)
            .context("missing validated call")?;
        input.effective_nonsecret_settings = used.controls()?;
    }
    let all = ancestry.parents.keys().cloned().collect();
    for (lane, writes) in lanes {
        evidence.settings.insert(lane, inherited(&writes, &all)?);
    }
    Ok(evidence)
}

#[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
pub(super) async fn stage(
    txn: &Transaction,
    read: &ConversationRead,
    db: &Database,
    used: &Settings,
    call: &CallId,
    attempt: &str,
) -> Result<bool> {
    ensure!(read.alias_call_settings, "expected v2 settings descriptor");
    let (_, input) = read
        .provenance
        .inputs
        .get(&call.request)
        .context("missing accepted input")?;
    let key = signer(db.auth_identity().context("missing executor")?)?;
    let address = lane(read, input, call, attempt, &key)?;
    let retry = read.retry_receipt(call, attempt, &key)?.is_some();
    if retry {
        transport::validate_route(input, used, 1)?;
    }
    let mut changes = used.fields()?;
    if let Some(prior) = read.provenance.settings.get(&address) {
        changes.retain(|name, value| prior.get(name) != Some(value));
    }
    if !changes.is_empty() {
        let store = txn.get_store::<SettingsStore>(STORE).await?;
        for (name, text) in changes {
            store.0.set(format!("{address}{name}"), text).await?;
        }
    }
    Ok(retry)
}

#[cfg(any(test, all(feature = "tui-inference-fixture", unix)))]
pub(super) async fn stage_result(
    txn: &Transaction,
    response: FactId,
    messages: Vec<CallMessageBinding>,
    tools: Vec<FactId>,
    measured: Accounting,
    used: &Settings,
    retry: bool,
) -> Result<()> {
    ensure!(
        measured.request_budget_tokens == Some(used.budget()),
        "inconsistent request budget"
    );
    let result = ResultV2 {
        response,
        messages,
        tools,
        accounting: Measurements {
            agent: measured.agent,
            timestamp: measured.timestamp,
            input_tokens: measured.input_tokens,
            output_tokens: measured.output_tokens,
            prices: measured.prices,
        },
    };
    staging::atom_in(
        &txn.get_store::<ProvenanceStore>(provenance::STORE).await?,
        &Record {
            version: 2,
            observation: if retry {
                Native::RetryExecuted { result }
            } else {
                Native::ModelExecuted { result }
            },
        },
    )
    .await?;
    Ok(())
}
