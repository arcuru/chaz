//! Storage witness only. A synthetic result stands in for a validated native
//! response. Neither store is part of the v1 descriptor or a dispatch path.
use super::{Ancestry, atom};
use crate::{
    cache::CacheOptions, config::ReasoningControl, native_doc::field_key, session::Session,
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
pub(super) const RESULTS: &str = "fixture_model_results";
struct SettingsStore(DocStore);
struct Results(DocStore);
super::doc_store!(SettingsStore, "chaz/fixture-call-settings:v1");
super::doc_store!(Results, "chaz/fixture-model-results:v1");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::session) enum Output {
    MaxTokens(u32),
    MaxCompletionTokens(u32),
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

impl Settings {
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
        self.cache.validate(&[])?; // Synthetic results have no message slots.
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

fn prefix(agent: &ID, signer: &PublicKey) -> String {
    field_key(&format!("{agent}:{signer}:"))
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

async fn require_pin(db: &Database, at: &Snapshot, agent: &ID) -> Result<()> {
    let history = Box::pin(Session::history_at(db, at)).await?;
    Box::pin(history.agent_pin(agent))
        .await?
        .context("missing fixture Agent pin")?;
    Ok(())
}

// Never take a signer from the marker. A settings-only Entry is invalid even
// if a later result would overwrite every one of its fields.
async fn source(db: &Database, entry: &Entry) -> Result<(ID, PublicKey)> {
    ensure!(entry.in_subtree(RESULTS), "standalone settings");
    let key = signer(&entry.auth().key)?;
    ensure!(
        entry.root().as_ref() == Some(db.root_id())
            && verify_entry_signature(entry, &key).is_ok()
            && db.verify_entry_signature(entry.id()).await?,
        "invalid result signature"
    );
    let atoms = atom::atoms(&atom::decode_doc(entry.data(RESULTS)?)?)?;
    ensure!(atoms.len() == 1, "expected one synthetic result");
    let text = atoms.values().next().unwrap();
    let marker: (ID, String) = atom::decode(text)?;
    uuid::Uuid::parse_str(&marker.1)?;
    ensure!(atom::encode(&marker)? == *text, "noncanonical marker");
    Ok((marker.0, key))
}

struct Write {
    entry: ID,
    parents: BTreeSet<ID>,
    fields: Fields,
}

// The fixture favors an independent signed-history oracle over incremental
// indexing. Incomparable writes must agree before a field can be inherited.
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

async fn validated(db: &Database, at: &Snapshot, lane: &str) -> Result<Fields> {
    let ancestry = Ancestry::load(db, at).await?;
    let mut writes = Vec::new();
    for entry in &ancestry.result_entries {
        let (agent, key) = source(db, entry).await?;
        let address = prefix(&agent, &key);
        let fields = if entry.in_subtree(STORE) {
            delta(&atom::decode_doc(entry.data(STORE)?)?, &address)?
        } else {
            Fields::new()
        };
        if address == lane {
            let parents = Snapshot::from(entry.parents()?);
            Box::pin(require_pin(db, &parents, &agent)).await?;
            writes.push(Write {
                entry: entry.id(),
                parents: ancestry.prefix(&parents)?,
                fields,
            });
        }
    }
    for write in &writes {
        let mut row = inherited(&writes, &write.parents)?;
        for (name, value) in &write.fields {
            ensure!(
                row.insert(name.clone(), value.clone()).as_ref() != Some(value),
                "redundant settings write"
            );
        }
        Settings::decode(&row)?;
    }
    let row = inherited(&writes, &ancestry.prefix(at)?)?;
    if !ancestry.result_entries.is_empty() {
        let scratch = db.new_transaction_at(at).await?;
        let index = scratch.get_index().await?;
        index.get_entry(RESULTS).await?;
        scratch.get_store::<Results>(RESULTS).await?;
        index.get_entry(STORE).await?;
        let doc = scratch
            .get_store::<SettingsStore>(STORE)
            .await?
            .0
            .get_all()
            .await?;
        let actual: Fields = doc
            .iter()
            .filter_map(|(k, v)| Some((k.strip_prefix(lane)?.to_owned(), v)))
            .map(|(k, v)| Ok((k, v.as_text().context("expected settings text")?.to_owned())))
            .collect::<Result<_>>()?;
        ensure!(
            actual == row,
            "settings materialization disagrees with signed history"
        );
    }
    Ok(row)
}

pub(in crate::session) struct Execution {
    txn: Transaction,
    agent: ID,
    lane: String,
    prior: Fields,
}

impl Execution {
    pub(in crate::session) async fn begin(db: &Database, agent: &ID) -> Result<Self> {
        ensure!(
            db.current_permission().await?.can_write(),
            "Session write permission required"
        );
        let at = Box::pin(Session::history(db)).await?.snapshot().clone();
        let txn = db.new_transaction_at(&at).await?;
        let key = signer(db.auth_identity().context("missing executor")?)?;
        let lane = prefix(agent, &key);
        Box::pin(require_pin(db, &at, agent)).await?;
        let prior = Box::pin(validated(db, &at, &lane)).await?;
        Ok(Self {
            txn,
            agent: agent.clone(),
            lane,
            prior,
        })
    }

    pub(in crate::session) async fn finish(self, used: &Settings) -> Result<ID> {
        let mut changes = used.fields()?;
        changes.retain(|name, value| self.prior.get(name) != Some(value));
        if !changes.is_empty() {
            let store = self.txn.get_store::<SettingsStore>(STORE).await?;
            for (name, text) in changes {
                store.0.set(format!("{}{name}", self.lane), text).await?;
            }
        }
        stage_result(&self.txn, &self.agent).await?;
        Ok(self.txn.commit().await?)
    }
}

async fn stage_result(txn: &Transaction, agent: &ID) -> Result<()> {
    let result = atom::encode(&(agent, uuid::Uuid::new_v4().to_string()))?;
    txn.get_store::<Results>(RESULTS)
        .await?
        .0
        .set(atom::key(&result), result)
        .await?;
    Ok(())
}

pub(in crate::session) async fn read_result(
    db: &Database,
    id: &ID,
    agent: &ID,
) -> Result<(PublicKey, Settings)> {
    let at = Snapshot::from([id.clone()]);
    Box::pin(Session::history_at(db, &at)).await?;
    let (root, key) = source(db, &db.get_entry(id).await?).await?;
    ensure!(root == *agent, "wrong Agent result");
    let row = Box::pin(validated(db, &at, &prefix(agent, &key))).await?;
    Ok((key, Settings::decode(&row)?))
}

#[tokio::test]
async fn rejects_missing_foreign_and_standalone_sources() -> Result<()> {
    use crate::{
        agent_db::create_agent_db, session::test_helpers::test_session_db, types::ConversationId,
    };
    use std::sync::Arc;
    use tokio::sync::Mutex;

    let (_instance, mut user, db) = test_session_db().await;
    let (agent, _) = create_agent_db(
        &mut user,
        "fixture",
        &Default::default(),
        &Default::default(),
    )
    .await?;
    let session = Session::try_new(ConversationId("fixture".into()), db.clone()).await?;
    Session::fixture_join_agent(&Arc::new(Mutex::new(session)), &agent).await?;
    let agent = agent.id();
    let empty = db.snapshot().await?;
    let used = Settings {
        candidate_id: "o".into(),
        requested_model: "model".into(),
        reasoning: None,
        output: None,
        window: None,
        context_ceiling: 200_000,
        output_reserve: 4000,
        cache: CacheOptions::default(),
    };
    let execution = Execution::begin(&db, &agent).await?;
    let lane = execution.lane.clone();
    let good = execution.finish(&used).await?;
    let base = Snapshot::from([good.clone()]);
    let foreign = prefix(&agent, &eidetica::auth::crypto::generate_keypair().1);
    for (cut, address, marker, value, expected) in [
        (&empty, &lane, true, "null", "incomplete"),
        (
            &base,
            &foreign,
            true,
            r#"{"object":"none"}"#,
            "foreign settings lane",
        ),
        (
            &base,
            &lane,
            false,
            r#"{"object":"none"}"#,
            "standalone settings",
        ),
        (&base, &lane, true, "42", "invalid type"),
    ] {
        let txn = db.new_transaction_at(cut).await?;
        let store = txn.get_store::<SettingsStore>(STORE).await?;
        if cut == &empty {
            // All required fields except an optional one: absence must not
            // silently turn into a recorded omission.
            for (name, text) in used.fields()? {
                if name != "reasoning" {
                    store.0.set(format!("{lane}{name}"), text).await?;
                }
            }
        } else {
            store.0.set(format!("{address}reasoning"), value).await?;
        }
        if marker {
            stage_result(&txn, &agent).await?;
        }
        let bad = txn.commit().await?;
        let txn = db.new_transaction_at(&Snapshot::from([bad])).await?;
        stage_result(&txn, &agent).await?;
        let descendant = txn.commit().await?;
        let error = read_result(&db, &descendant, &agent).await.unwrap_err();
        assert!(error.to_string().contains(expected), "{error:#}");
    }
    assert!(read_result(&db, &good, db.root_id()).await.is_err());
    assert_eq!(read_result(&db, &good, &agent).await?.1, used);
    assert!(Execution::begin(&db, &agent).await.is_err());
    Ok(())
}
