//! Operator-only, non-executing definitions. Native history retains revisions;
//! neither the entity marker nor the account key label contains instructions.

use crate::db_kind::{DISPLAY_NAME_KEY, KIND_KEY, KIND_ROLE, META_STORE};
use anyhow::{Result, ensure};
use eidetica::{
    AccountSession, Database, PublicKey, Snapshot, Transaction, crdt::Doc, entry::ID,
    store::DocStore,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

const STORE: &str = "role";
const VALUE: &str = "value";

pub struct RoleDb(Database);

/// Exact native reader selection, never a grant or a copy of the instructions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RolePin {
    pub role_id: String,
    pub revision: String,
    pub reader_key: String,
}

impl<'de> Deserialize<'de> for RolePin {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            role_id: String,
            revision: String,
            reader_key: String,
        }
        struct Named;
        impl<'de> serde::de::Visitor<'de> for Named {
            type Value = RolePin;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a named Role pin")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(self, map: M) -> Result<RolePin, M::Error> {
                let fields =
                    Fields::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                let pin = RolePin {
                    role_id: fields.role_id,
                    revision: fields.revision,
                    reader_key: fields.reader_key,
                };
                pin.identity().map_err(serde::de::Error::custom)?;
                Ok(pin)
            }
        }
        d.deserialize_map(Named)
    }
}

impl RolePin {
    pub(crate) fn identity(&self) -> Result<(ID, PublicKey)> {
        let root = ID::parse(&self.role_id)?;
        let key = PublicKey::from_prefixed_string(&self.reader_key)?;
        ensure!(
            !root.is_empty()
                && root.to_string() == self.role_id
                && key.to_string() == self.reader_key,
            "invalid Role identity"
        );
        ensure!(
            self.revision.len() == 64
                && self
                    .revision
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "invalid Role revision"
        );
        Ok((root, key))
    }
}

/// One adopted revision. Routing consent is independent of direct dispatch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "version", deny_unknown_fields)]
pub enum RoleBinding {
    #[serde(rename = "v1")]
    V1 {
        pin: RolePin,
        #[serde(default)]
        routing: bool,
    },
}

impl RoleBinding {
    pub fn pin(&self) -> &RolePin {
        let Self::V1 { pin, .. } = self;
        pin
    }
}

pub(crate) fn present_binding<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<RoleBinding>, D::Error> {
    // Absence is the only unbound representation; explicit null is corruption.
    RoleBinding::deserialize(d).map(Some)
}

/// Explicit disclosure to an authorized reader. Deliberately not Debug.
pub struct RoleRevision {
    pub display_name: String,
    pub revision: String,
    pub instructions: String,
    pub current: String,
    pub retired: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    schema_version: u32,
    display_name: String,
    current: String,
    instructions: String,
    retired: bool,
}

fn revision(text: &str) -> Result<String> {
    ensure!(!text.trim().is_empty(), "empty Role instructions");
    Ok(blake3::hash(text.as_bytes()).to_hex().to_string())
}

impl State {
    async fn load(tx: &Transaction) -> Result<Self> {
        let meta = tx.get_store::<DocStore>(META_STORE).await?;
        ensure!(
            meta.get_string(KIND_KEY).await? == KIND_ROLE,
            "not a Role DB"
        );
        let raw = tx
            .get_store::<DocStore>(STORE)
            .await?
            .get_string(VALUE)
            .await?;
        // Serde's struct reader also accepts positional arrays. Require an
        // object, but parse it directly so duplicate fields are still rejected.
        ensure!(raw.trim_start().starts_with('{'), "invalid Role record");
        // Parser diagnostics can quote input, including untrusted field names.
        let state: Self =
            serde_json::from_str(&raw).map_err(|_| anyhow::anyhow!("invalid Role record"))?;
        ensure!(state.schema_version == 1, "unsupported Role version");
        ensure!(
            !state.display_name.trim().is_empty()
                && meta.get_string(DISPLAY_NAME_KEY).await? == state.display_name,
            "invalid Role name"
        );
        ensure!(
            state.current == revision(&state.instructions)?,
            "invalid Role revision"
        );
        Ok(state)
    }
}

impl RoleDb {
    pub async fn create(
        account: &mut AccountSession,
        name: &str,
        text: &str,
    ) -> Result<(Self, PublicKey)> {
        ensure!(!name.trim().is_empty(), "empty Role name");
        let json = serde_json::to_string(&State {
            schema_version: 1,
            display_name: name.into(),
            current: revision(text)?,
            instructions: text.into(),
            retired: false,
        })?;
        let label = format!("role:{name}");
        let key = account.add_private_key(Some(&label)).await?;
        let mut settings = Doc::new();
        settings.set("name", label);
        let db = account
            .create_database_with_init(settings, &key, async |tx| {
                let meta = tx.get_store::<DocStore>(META_STORE).await?;
                meta.set_string(KIND_KEY, KIND_ROLE).await?;
                meta.set_string(DISPLAY_NAME_KEY, name).await?;
                tx.get_store::<DocStore>(STORE)
                    .await?
                    .set_string(VALUE, json)
                    .await
            })
            .await?;
        Ok((Self(db), key))
    }

    /// Never search other account keys, even when the selected signer is denied.
    pub async fn open(account: &AccountSession, root: &ID, key: &PublicKey) -> Result<Self> {
        ensure!(!root.is_empty(), "empty Role root");
        let role = Self(account.open_database_with_key(root, key).await?);
        ensure!(role.id() == root, "Role root mismatch");
        role.history(false).await?;
        Ok(role)
    }

    pub fn id(&self) -> &ID {
        self.0.root_id()
    }

    /// None explicitly requests current. Missing pins never fall back to current.
    pub async fn read(&self, pin: Option<&str>) -> Result<RoleRevision> {
        let (_, history) = self.history(false).await?;
        let head = &history[0];
        let target = pin.unwrap_or(&head.current);
        let selected = history
            .iter()
            .find(|s| s.current == target)
            .ok_or_else(|| anyhow::anyhow!("unknown Role revision"))?;
        Ok(RoleRevision {
            display_name: head.display_name.clone(),
            revision: selected.current.clone(),
            instructions: selected.instructions.clone(),
            current: head.current.clone(),
            retired: head.retired,
        })
    }

    pub async fn publish(&self, expected: &str, text: &str) -> Result<String> {
        self.update(expected, Some(text)).await
    }

    pub async fn retire(&self, expected: &str) -> Result<()> {
        self.update(expected, None).await?;
        Ok(())
    }

    async fn update(&self, expected: &str, text: Option<&str>) -> Result<String> {
        // Native commits can branch, not compare-and-swap. Serialize local
        // operator edits; independent peers are checked at the frontier below.
        static EDIT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _guard = EDIT.lock().await;
        let (at, mut history) = self.history(true).await?;
        let mut head = history.remove(0);
        ensure!(!head.retired, "Role retired");
        ensure!(head.current == expected, "stale Role revision");
        if let Some(text) = text {
            let next = revision(text)?;
            ensure!(
                next != head.current && history.iter().all(|s| s.current != next),
                "duplicate Role revision"
            );
            head.current = next;
            head.instructions = text.into();
        } else {
            head.retired = true;
        }
        let tx = self.0.new_transaction_at(&at).await?;
        tx.get_store::<DocStore>(STORE)
            .await?
            .set_string(VALUE, serde_json::to_string(&head)?)
            .await?;
        ensure!(self.0.snapshot().await? == at, "Role changed during update");
        let committed = tx.commit().await?;
        ensure!(
            self.0.snapshot().await?.tips() == [committed],
            "conflicting Role update"
        );
        Ok(head.current)
    }

    // Validate the entire verified lineage, newest first. A settings-only entry
    // can repeat a state. Never let a CRDT merge hide a fork or resurrect a Role.
    async fn history(&self, write: bool) -> Result<(Snapshot, Vec<State>)> {
        let at = self.0.snapshot().await?;
        let permission = self.0.current_permission().await?;
        ensure!(!write || permission.can_write(), "Role Write required");
        let [tip] = at.tips() else {
            anyhow::bail!("conflicting Role tips")
        };
        let mut id = tip.clone();
        let mut history: Vec<State> = Vec::new();
        let mut seen = HashSet::new();
        loop {
            let tx = self
                .0
                .new_transaction_at(&Snapshot::new(vec![id.clone()]))
                .await?;
            let state = State::load(&tx).await?;
            if let Some(newer) = history.last() {
                ensure!(
                    state.display_name == newer.display_name,
                    "Role name changed"
                );
                if state.current == newer.current {
                    ensure!(
                        state.instructions == newer.instructions
                            && (!state.retired || newer.retired),
                        "invalid Role transition"
                    );
                } else {
                    ensure!(!state.retired && !newer.retired, "invalid Role publication");
                }
            }
            if history
                .last()
                .is_none_or(|s| s.current != state.current || s.retired != state.retired)
            {
                if history.last().is_none_or(|s| s.current != state.current) {
                    ensure!(seen.insert(state.current.clone()), "reused Role revision");
                }
                history.push(state);
            }
            if &id == self.id() {
                break;
            }
            let parents = self.0.get_entry(id).await?.parents()?;
            let [parent] = parents.as_slice() else {
                anyhow::bail!("nonlinear Role history")
            };
            id = parent.clone();
        }
        ensure!(
            !history.last().is_some_and(|s| s.retired),
            "retired Role genesis"
        );
        ensure!(self.0.snapshot().await? == at, "Role changed during read");
        Ok((at, history))
    }
}
