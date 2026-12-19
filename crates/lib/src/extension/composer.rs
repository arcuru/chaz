//! Local composer contributions from the native extension catalog, not runtime instances.
use super::{ExtensionHub, ExtensionRef, read_active, read_disabled, settings::stored};
use crate::{native_doc::field_key, server::Server, session::SessionRegistry};
use anyhow::{Context, Result, ensure};
use eidetica::{Database, crdt::doc::Value as NativeValue, store::DocStore};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, panic::AssertUnwindSafe, path::PathBuf};

mod lock;

const MAX_STATE_BYTES: usize = 4096;
const MAX_TEXT_BYTES: usize = 4096;

/// A native declaration. Callbacks must be fast, deterministic, and side-effect free.
/// They get no session handles, ambient context, or runtime capabilities.
pub struct ComposerUi {
    pub state_version: u32,
    pub initial_state: fn() -> Value,
    pub validate_state: fn(&Value) -> bool,
    pub project: fn(&Value) -> Result<ComposerText>,
    pub shortcuts: &'static [ComposerShortcut],
}

pub struct ComposerShortcut {
    /// Bare function key number. The TUI reserves F1/F2 and accepts only F3–F12.
    pub function_key: u8,
    pub reduce: fn(&Value) -> Result<Value>,
}

/// At most one plain-text row per slot per owner. `None` removes that row.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ComposerText {
    pub above: Option<String>,
    pub below: Option<String>,
}

/// Host snapshot. Unavailable owners are omitted without affecting their peers.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ComposerView {
    pub rows: BTreeMap<&'static str, ComposerText>,
    pub shortcuts: BTreeMap<u8, &'static str>,
    pub diagnostics: Vec<String>,
}

type Providers = BTreeMap<&'static str, &'static ComposerUi>;

impl ExtensionHub {
    fn composer_providers(&self) -> Providers {
        let mut providers = Providers::new();
        let mut seen = std::collections::HashSet::new();
        for ext in &self.extensions {
            let owner = ext.name();
            if !seen.insert(owner)
                || self.install_failures.contains_key(owner)
                || !matches!(ext.extension_ref(), ExtensionRef::Builtin { .. })
            {
                continue;
            }
            if let Ok(Some(ui)) = pure(owner, || Ok(ext.composer_ui())) {
                providers.insert(owner, ui);
            }
        }
        providers
    }
}

impl Server {
    /// Resolve the responding agent exactly as the TUI does, using native writer
    /// keys first, then the session preference and the local default.
    pub fn frontend_agent(
        &self,
        meta: &crate::session::SessionMeta,
        keys: &[eidetica::auth::crypto::PublicKey],
    ) -> (String, Option<crate::hosted_index::DbEntry>) {
        let index = self.agent_index();
        let agents = self.agents();
        if let Some(entry) = keys
            .iter()
            .filter_map(|key| index.find_by_pubkey(key))
            .find(|entry| agents.get(&entry.display_name).is_some())
        {
            return (entry.display_name.clone(), Some(entry));
        }
        let name = meta
            .agent_name
            .as_deref()
            .and_then(|name| agents.get(name))
            .or_else(|| agents.default_agent())
            .map(|agent| agent.name)
            .unwrap_or_default();
        let entry = index.find_by_name(&name);
        (name, entry)
    }

    fn local_composer_providers(&self) -> Providers {
        self.extensions().composer_providers()
    }

    pub fn has_composer_ui(&self) -> bool {
        !self.local_composer_providers().is_empty()
    }

    async fn active_composer(
        &self,
        db: &Database,
        agent: &str,
        mut providers: Providers,
    ) -> Result<Providers> {
        crate::session::jobs::require_observer_write(db).await?;
        let tips = db.snapshot().await?;
        let meta = crate::session::try_read_meta_at(db, &tips).await?;
        let keys = SessionRegistry::direct_writer_keys_at(db, &tips).await?;
        let (name, entry) = self.frontend_agent(&meta, &keys);
        ensure!(name == agent, "composer agent changed");
        let entry = entry.context("composer agent is unavailable on this peer")?;
        let adb = self
            .registry()
            .open_agent_db(&entry.db_id, Some(&entry.pubkey))
            .await?
            .context("composer agent database is unavailable")?;
        let (active, disabled) = tokio::try_join!(read_active(db), read_disabled(adb.database()))?;
        providers.retain(|name, _| {
            active
                .iter()
                .any(|r| matches!(r, ExtensionRef::Builtin { name: n, .. } if n == name))
                && !disabled.contains(*name)
        });
        Ok(providers)
    }

    /// Refresh frontend-local UI without turning on any executor lifecycle.
    pub async fn composer_view(&self, db: &Database, agent: &str) -> Result<ComposerView> {
        let providers = self.local_composer_providers();
        if providers.is_empty() {
            return Ok(ComposerView::default());
        }
        let providers = self.active_composer(db, agent, providers).await?;
        let peer = self.registry().chaz_peer();
        let root = db.root_id().to_string();
        let (mut shortcuts, diagnostics) = bindings(&providers);
        let mut rows = BTreeMap::new();
        for (owner, ui) in providers {
            let result = async {
                let txn = peer.new_transaction().await?;
                let store = txn.get_store::<DocStore>(&store_name(owner)).await?;
                let state = load(&store, &root, owner, ui).await?;
                project(owner, ui, &state)
            }
            .await;
            match result {
                Ok(text) => {
                    rows.insert(owner, text);
                }
                Err(error) => {
                    tracing::debug!(extension = owner, %error, "Composer UI unavailable");
                    shortcuts.retain(|_, claimed| *claimed != owner);
                }
            }
        }
        Ok(ComposerView {
            rows,
            shortcuts,
            diagnostics,
        })
    }

    /// Apply a previously displayed shortcut to the exact DB handle. The
    /// frontend supplies a guard retired on navigation/obstruction. Activation,
    /// binding uniqueness and native authority are checked again before commit.
    pub async fn apply_composer_key(
        &self,
        db: &Database,
        agent: &str,
        owner: &'static str,
        key: u8,
        current: impl Fn() -> bool + Send + Sync,
    ) -> Result<()> {
        self.apply_composer_key_in(db, agent, owner, key, current, lock::directory)
            .await
    }

    async fn apply_composer_key_in(
        &self,
        db: &Database,
        agent: &str,
        owner: &'static str,
        key: u8,
        current: impl Fn() -> bool + Send + Sync,
        lock_dir: impl FnOnce() -> Result<PathBuf> + Send + 'static,
    ) -> Result<()> {
        let peer = self.registry().chaz_peer();
        let peer_root = peer.root_id().to_string();
        // No transaction (including its snapshot) may start before we own
        // the lane shared by every local TUI using this bookkeeping root.
        let _lane =
            tokio::task::spawn_blocking(move || lock::acquire(lock_dir()?, &peer_root)).await??;
        let resolve = || async {
            ensure!(current(), "composer target retired");
            let providers = self
                .active_composer(db, agent, self.local_composer_providers())
                .await?;
            ensure!(
                bindings(&providers).0.get(&key) == Some(&owner),
                "composer shortcut unavailable"
            );
            crate::session::jobs::require_observer_write(db).await?;
            Ok::<_, anyhow::Error>(providers[owner])
        };
        let ui = resolve().await?;
        let txn = peer.new_transaction().await?;
        let store = txn.get_store::<DocStore>(&store_name(owner)).await?;
        let root = db.root_id().to_string();
        let state = load(&store, &root, owner, ui).await?;
        project(owner, ui, &state)?;
        let shortcut = ui
            .shortcuts
            .iter()
            .find(|entry| entry.function_key == key)
            .unwrap();
        ensure!(current(), "composer target retired");
        let next = pure(owner, || (shortcut.reduce)(&state))?;
        let encoded = encode(owner, ui, &next)?;
        project(owner, ui, &next)?;
        if next != state {
            store.set_string(field_key(&root), encoded).await?;
            resolve().await?;
            // The last check follows all fallible staging/authority reads.
            ensure!(current(), "composer target retired");
            txn.commit().await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

fn bindings(providers: &Providers) -> (BTreeMap<u8, &'static str>, Vec<String>) {
    let mut claims = BTreeMap::<u8, Vec<&str>>::new();
    let mut diagnostics = Vec::new();
    for (&owner, ui) in providers {
        for shortcut in ui.shortcuts {
            let key = shortcut.function_key;
            if (3..=12).contains(&key) {
                claims.entry(key).or_default().push(owner);
            } else {
                diagnostics.push(format!("{owner}: F{key} is not an assignable composer key"));
            }
        }
    }
    let bindings = claims
        .into_iter()
        .filter_map(|(key, owners)| match owners.as_slice() {
            [owner] => Some((key, *owner)),
            _ => {
                diagnostics.push(format!(
                    "F{key}: conflicting composer shortcuts ({})",
                    owners.join(", ")
                ));
                None
            }
        })
        .collect();
    (bindings, diagnostics)
}

fn store_name(owner: &str) -> String {
    format!("composer_ui:{owner}")
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State<T> {
    version: u32,
    value: T,
}

fn pure<T>(owner: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
    std::panic::catch_unwind(AssertUnwindSafe(f))
        .map_err(|_| anyhow::anyhow!("composer callback panicked: {owner}"))?
}

fn encode(owner: &str, ui: &ComposerUi, state: &Value) -> Result<String> {
    ensure!(ui.state_version > 0, "invalid composer state version");
    ensure!(
        pure(owner, || Ok((ui.validate_state)(state)))?,
        "invalid composer state"
    );
    let raw = serde_json::to_string(&State {
        version: ui.state_version,
        value: state,
    })?;
    ensure!(
        raw.len() <= MAX_STATE_BYTES,
        "composer state exceeds size limit"
    );
    Ok(raw)
}

async fn load(store: &DocStore, root: &str, owner: &str, ui: &ComposerUi) -> Result<Value> {
    let state = match stored(store, &field_key(root)).await? {
        None => pure(owner, || Ok((ui.initial_state)()))?,
        Some(NativeValue::Text(raw)) => {
            ensure!(
                raw.len() <= MAX_STATE_BYTES,
                "composer state exceeds size limit"
            );
            let state: State<Value> = serde_json::from_str(&raw)?;
            ensure!(
                state.version == ui.state_version,
                "unsupported composer state version"
            );
            state.value
        }
        Some(_) => anyhow::bail!("invalid persisted composer state type"),
    };
    encode(owner, ui, &state)?;
    Ok(state)
}

fn project(owner: &str, ui: &ComposerUi, state: &Value) -> Result<ComposerText> {
    let text = pure(owner, || (ui.project)(state))?;
    for line in [&text.above, &text.below].into_iter().flatten() {
        ensure!(
            line.len() <= MAX_TEXT_BYTES,
            "composer row exceeds size limit"
        );
    }
    Ok(text)
}
