//! Extension/hook framework for chaz.
//!
//! Extensions are compile-time Rust types registered with an [`ExtensionHub`]
//! during startup. They can:
//! - Contribute tools to the [`ToolRegistry`] before it is shared.
//! - Install hook handlers that fire at well-known points in the agent loop
//!   (`before_agent_start`, `tool_call`, `tool_result`, `agent_end`,
//!   `session_start`, `session_shutdown`).
//! - Register slash commands.
//!
//! Modeled after pi's `ExtensionAPI` (TypeScript). Hot reload / WASM-loaded
//! extensions are deliberately out of scope for v1 — see `extension_api_version`.
//!
//! Panic safety: notification hook polling panics are logged and use a
//! per-hook default (empty injection list, untransformed tool result, etc.).
//! A `tool_call` decision hook panic, during construction or polling, instead
//! blocks that call and skips subsequent decision hooks. It cannot authorize
//! execution with partially mutated arguments or tear down the agent turn.

pub mod agent_state;
pub mod caps;
pub mod composer;
pub mod context_strategy;
pub mod durable_context;
pub mod handler;
pub mod history;
pub(crate) mod hook_bridge;
pub mod hooks;
pub mod instance;
pub mod manifest;
pub mod projection;
mod settings;
pub mod turn;

pub use settings::{
    RegisteredSettingFields, SettingEdit, SettingField, SettingKind, SettingLayer, SettingRow,
    SettingTargets, migrate_settings, read_agent_settings, read_settings, read_settings_checked,
    write_settings,
};
pub(crate) use settings::{agent_layer, overlay, patch_settings, update_settings};

#[allow(unused_imports)]
pub use instance::{CapResolver, ExtensionInstance, PeerHandles, Scope, ScopeCtx, TurnCtx};

use crate::hosted_index::HostedIndex;
use crate::native_doc::{decode_field_key, field_key};
use crate::routine::RoutineScope;
use crate::runtime::RuntimeMessage;
use crate::session::{Session, SessionRegistry};
use crate::tool::Tool;
use anyhow::Context;
use chrono::{DateTime, Utc};
use eidetica::Database;
use eidetica::crdt::{Doc, doc::Value as NativeValue};
use eidetica::store::{DocStore, Table};
use futures::FutureExt;
use futures::future::join_all;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::warn;

/// One kind of hook the framework can fire.
///
/// Every hook handler an extension registers is tagged with its kind, and
/// every extension must declare via [`Extension::supported_hooks`] which
/// kinds it intends to handle. The hub validates declarations match
/// registrations at startup — a registration for a kind the extension
/// didn't declare is a programming error.
///
/// Declaration serves three purposes:
/// 1. **Security**: only handlers whose extension declared the kind run.
///    For future WASM/sandboxed extensions this becomes the manifest.
/// 2. **Efficiency**: the hub can skip extensions that don't handle a
///    given kind without invoking them.
/// 3. **Inspection**: `/extensions list -v` and similar surfaces use the
///    declared sets to describe what each extension does.
///
/// Every variant fires through a `fire_<kind>` method on
/// [`ExtensionHub`] (for hook kinds) or surfaces through the
/// tool/command registries (for `Tool` / `Command`). Scheduled work no
/// longer flows through hooks — it goes through the
/// [`crate::routine::RoutineEngine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookKind {
    BeforeAgentStart,
    ToolCall,
    ToolResult,
    AgentEnd,
    /// Read-only final model context with scoped host operations.
    TurnComplete,
    SessionStart,
    SessionShutdown,
    /// Extension provides one or more named tools (via
    /// [`ExtensionHub::register_tool`]).
    Tool,
    /// Extension provides one or more slash commands (via
    /// [`ExtensionHub::register_command`]).
    Command,
}

/// Eidetica store name where per-session extension activation/deactivation
/// events are recorded. Lives on the session DB (not the peer DB) so the
/// provenance travels with the session via sync.
pub const EXTENSIONS_STORE: &str = "extensions";

/// Per-session native extension settings. Retained formats in the old store
/// remain read-only until explicit coordinated offline conversion.
pub const EXTENSION_SETTINGS_STORE: &str = "extension_settings_v2";

/// Store name for extension-published outputs on the session DB. Keys are
/// extension names; values are versioned atomic Docs (or retained JSON Text).
/// The read-direction twin of [`EXTENSION_SETTINGS_STORE`]: the daemon
/// writes, frontends read. Lives on the session DB so a split
/// (out-of-process) frontend that already holds the session open consumes
/// it with no extra transport.
pub const EXTENSION_OUTPUTS_STORE: &str = "extension_outputs";

/// One extension's **presentation** outputs, materialized into the session
/// DB so a frontend — the in-process TUI today, an out-of-process bridge
/// later — can render them. Pure data; no UI component crosses the boundary.
///
/// # Presentation vs context outputs
///
/// This struct is deliberately the *presentation subset* of everything an
/// extension can emit: data a frontend renders. Presentation outputs are
/// **always materialized to the store** because the renderer may live in
/// another process whose only channel to the daemon is the session DB.
///
/// The other extension output family — *context/pull* outputs
/// ([`caps::PromptAugmentation`], [`caps::ContextTail`]) — is consumed
/// in-process by the agent loop at turn time and is **never routed through
/// this struct or persisted to the DB**. It is transient context, not
/// renderable state. The two families share the uniform capability
/// declaration convention but diverge here, at the materialization
/// boundary.
///
/// Every field is therefore a presentation kind. Context outputs must
/// never be added here.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtensionOutput {
    /// Status-bar segments keyed by a short label; rendered in key order.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub status: BTreeMap<String, String>,
}

impl ExtensionOutput {
    fn to_native(&self) -> Doc {
        let mut status = Doc::new();
        for (label, text) in &self.status {
            status.set(field_key(label), text.clone());
        }
        // A publication replaces the whole output, including omitted labels.
        let mut record = Doc::atomic();
        record.set("version", 1_i64);
        record.set("status", status);
        record
    }

    fn from_stored(value: &NativeValue) -> anyhow::Result<Self> {
        if let NativeValue::Text(json) = value {
            return Ok(serde_json::from_str(json)?);
        }
        let record = value
            .as_doc()
            .context("expected an extension output record")?;
        anyhow::ensure!(
            record.is_atomic() && record.len() == 2 && record.get_as::<i64>("version") == Some(1),
            "invalid or unsupported extension output record"
        );
        let status = record
            .get("status")
            .and_then(NativeValue::as_doc)
            .context("expected a status document")?;
        Ok(Self {
            status: status
                .iter()
                .map(|(label, text)| {
                    let text = text.as_text().context("expected status text")?;
                    Ok((decode_field_key(label)?, text.to_owned()))
                })
                .collect::<anyhow::Result<_>>()?,
        })
    }
}

async fn load_extension_outputs(session_db: &Database) -> anyhow::Result<Doc> {
    extension_outputs_in(&session_db.new_transaction().await?).await
}

async fn extension_outputs_in(txn: &eidetica::Transaction) -> anyhow::Result<Doc> {
    Ok(txn
        .get_store::<DocStore>(EXTENSION_OUTPUTS_STORE)
        .await?
        .get_all()
        .await?)
}

/// Read the available outputs, skipping malformed records. A failed store
/// read returns an empty map; use the fallible API to detect either failure.
pub async fn read_extension_outputs(session_db: &Database) -> BTreeMap<String, ExtensionOutput> {
    let Ok(doc) = load_extension_outputs(session_db).await else {
        return BTreeMap::new();
    };
    doc.iter()
        .filter_map(|(ext, value)| Some((ext.clone(), ExtensionOutput::from_stored(value).ok()?)))
        .collect()
}

/// Fallible presentation read: missing outputs are empty, backend/parse errors
/// are not. A frontend can retain its last-good strip on a failed refresh.
pub async fn try_read_extension_outputs(
    session_db: &Database,
) -> anyhow::Result<BTreeMap<String, ExtensionOutput>> {
    decode_extension_outputs(load_extension_outputs(session_db).await?)
}

/// Read published status from the same frontier as the session view.
pub async fn try_read_extension_outputs_at(
    session_db: &Database,
    snapshot: &eidetica::Snapshot,
) -> anyhow::Result<BTreeMap<String, ExtensionOutput>> {
    let txn = session_db.new_transaction_at(snapshot).await?;
    decode_extension_outputs(extension_outputs_in(&txn).await?)
}

fn decode_extension_outputs(doc: Doc) -> anyhow::Result<BTreeMap<String, ExtensionOutput>> {
    doc.iter()
        .map(|(ext, value)| {
            let output = ExtensionOutput::from_stored(value)
                .with_context(|| format!("invalid published output for extension '{ext}'"))?;
            Ok((ext.clone(), output))
        })
        .collect()
}

/// Publish changed outputs and remove vanished ones in one transaction. An
/// unchanged turn appends no entry, even if the retained records are JSON Text.
pub async fn write_extension_outputs(
    session_db: &Database,
    fresh: &BTreeMap<String, ExtensionOutput>,
) -> anyhow::Result<()> {
    let txn = session_db.new_transaction().await?;
    let store = txn.get_store::<DocStore>(EXTENSION_OUTPUTS_STORE).await?;
    let doc = store.get_all().await?;
    let current: BTreeMap<_, _> = doc
        .iter()
        .filter_map(|(ext, value)| Some((ext, ExtensionOutput::from_stored(value).ok()?)))
        .collect();
    let mut changed = false;
    for (ext, output) in fresh {
        if current.get(ext) != Some(output) {
            store.set_node(ext, output.to_native()).await?;
            changed = true;
        }
    }
    // As before, don't infer a vanished publisher from an unreadable record.
    for ext in current.into_keys() {
        if !fresh.contains_key(ext) {
            changed |= store.delete(ext).await?;
        }
    }
    if changed {
        txn.commit().await?;
    }
    Ok(())
}

pub use hooks::{
    HookAgentEnd, HookBeforeAgentStart, HookSessionShutdown, HookSessionStart, HookToolCall,
    HookToolResult,
};

/// Persistent identifier for an extension instance.
///
/// Designed to be written into a session's eidetica DB so the active
/// extension set can be reconstructed when the session is re-opened on
/// another peer or replayed later. Each variant chooses the addressing
/// scheme that fits where the extension's code actually lives:
///
/// - `Builtin` — compiled into the chaz binary; `chaz_version` carries the
///   `CARGO_PKG_VERSION` of the binary that registered it.
/// - `Eidetica` — loaded out of an eidetica DB (think Memory-Bank for
///   extensions). `db_id` is the root entry id; `version` is a content
///   hash or eidetica-supplied identifier.
/// - `Ipld` — content-addressed via IPLD/IPFS. The CID *is* the version.
/// - `Git` — pinned to a git commit on a remote source repo. The SHA *is*
///   the version. Useful for out-of-tree extensions.
///
/// Only `Builtin` is produced today; the other variants are placeholders
/// for the loader paths that will land alongside dynamic extension support.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExtensionRef {
    Builtin {
        name: String,
        chaz_version: String,
    },
    Eidetica {
        name: String,
        db_id: String,
        version: String,
    },
    Ipld {
        name: String,
        cid: String,
    },
    Git {
        name: String,
        repo: String,
        sha: String,
    },
}

impl ExtensionRef {
    /// Construct a `Builtin` ref tagged with the current chaz binary
    /// version. This is the default for every extension compiled into the
    /// chaz binary.
    pub fn builtin(name: &str) -> Self {
        ExtensionRef::Builtin {
            name: name.to_string(),
            chaz_version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    /// Extension name, regardless of variant.
    pub fn name(&self) -> &str {
        match self {
            ExtensionRef::Builtin { name, .. }
            | ExtensionRef::Eidetica { name, .. }
            | ExtensionRef::Ipld { name, .. }
            | ExtensionRef::Git { name, .. } => name,
        }
    }

    /// Content-addressing token (binary version / DB content hash / CID /
    /// git SHA). Combined with `name`, uniquely identifies the code the
    /// session was running.
    pub fn version(&self) -> &str {
        match self {
            ExtensionRef::Builtin { chaz_version, .. } => chaz_version,
            ExtensionRef::Eidetica { version, .. } => version,
            ExtensionRef::Ipld { cid, .. } => cid,
            ExtensionRef::Git { sha, .. } => sha,
        }
    }
}

/// One activation or deactivation of an extension on a session.
///
/// Stored as rows in the session's `extensions` table (see [`EXTENSIONS_STORE`]).
/// Each row is a discrete event keyed only implicitly — eidetica's CRDT
/// merges rows from different peers without coordination. Current state is
/// derived by folding events: per `name`, the latest event by `timestamp`
/// wins (Activated → in the active set; Deactivated → not).
///
/// Provenance (which peer wrote this event) is carried by eidetica's entry
/// signing metadata, not duplicated in the row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExtensionEvent {
    Activated {
        name: String,
        extension_ref: ExtensionRef,
        timestamp: DateTime<Utc>,
    },
    Deactivated {
        name: String,
        timestamp: DateTime<Utc>,
    },
}

impl ExtensionEvent {
    pub fn name(&self) -> &str {
        match self {
            ExtensionEvent::Activated { name, .. } | ExtensionEvent::Deactivated { name, .. } => {
                name
            }
        }
    }

    pub fn timestamp(&self) -> DateTime<Utc> {
        match self {
            ExtensionEvent::Activated { timestamp, .. }
            | ExtensionEvent::Deactivated { timestamp, .. } => *timestamp,
        }
    }
}

/// Read every event in the session's extension log. Order is *not*
/// guaranteed by storage — callers that care about ordering must sort by
/// [`ExtensionEvent::timestamp`].
pub async fn list_events(session_db: &Database) -> anyhow::Result<Vec<ExtensionEvent>> {
    let txn = session_db.new_transaction().await?;
    let store = txn
        .get_store::<Table<ExtensionEvent>>(EXTENSIONS_STORE)
        .await?;
    let rows = store.search(|_| true).await?;
    Ok(rows.into_iter().map(|(_, e)| e).collect())
}

/// Fold the event log into the current active-extension set.
///
/// Per extension `name`, the latest event by timestamp determines membership:
/// `Activated` keeps it in; `Deactivated` drops it. The result is sorted by
/// name for stable callers.
///
/// Public for the upcoming `/extensions` reader and replay path; tests
/// exercise it directly.
pub async fn read_active(session_db: &Database) -> anyhow::Result<Vec<ExtensionRef>> {
    let mut events = list_events(session_db).await?;
    events.sort_by_key(|e| e.timestamp());
    let mut latest: HashMap<String, ExtensionEvent> = HashMap::new();
    for e in events {
        latest.insert(e.name().to_string(), e);
    }
    let mut active: Vec<ExtensionRef> = latest
        .into_values()
        .filter_map(|e| match e {
            ExtensionEvent::Activated { extension_ref, .. } => Some(extension_ref),
            ExtensionEvent::Deactivated { .. } => None,
        })
        .collect();
    active.sort_by(|a, b| a.name().cmp(b.name()));
    Ok(active)
}

/// Fold an extension event log into the set of names whose latest
/// event is `Deactivated`.
///
/// Where [`read_active`] expects a *comprehensive* log (the session
/// path writes an `Activated` for every extension at `session_start`),
/// this expects a *sparse* log: the per-agent extension log only
/// records explicit opt-outs/opt-ins, so absence of an event means
/// "no opinion → allowed". An extension is disabled for this scope iff
/// its latest event is `Deactivated`.
///
/// Used to build the per-agent narrowing filter: an agent can only
/// remove extensions from the session's active set, never add — so the
/// dispatch path computes `session_active − read_disabled(agent_db)`.
pub async fn read_disabled(db: &Database) -> anyhow::Result<HashSet<String>> {
    let mut events = list_events(db).await?;
    events.sort_by_key(|e| e.timestamp());
    let mut latest: HashMap<String, ExtensionEvent> = HashMap::new();
    for e in events {
        latest.insert(e.name().to_string(), e);
    }
    Ok(latest
        .into_iter()
        .filter_map(|(name, e)| matches!(e, ExtensionEvent::Deactivated { .. }).then_some(name))
        .collect())
}

/// Append a single event to an extension log (session or agent DB).
///
/// Used by the runtime remove API (writes a `Deactivated`) and tests;
/// the session activation path goes through
/// [`ExtensionHub::record_active`] which batches writes.
pub async fn append_event(session_db: &Database, event: ExtensionEvent) -> anyhow::Result<()> {
    let txn = session_db.new_transaction().await?;
    let store = txn
        .get_store::<Table<ExtensionEvent>>(EXTENSIONS_STORE)
        .await?;
    store.insert(event).await?;
    txn.commit().await?;
    Ok(())
}

/// Recheck current revocations without expanding the originating turn's authority.
async fn attenuate_active_extensions(
    agent_name: &str,
    session_db: Option<&Database>,
    turn_active: &HashSet<String>,
    server: Option<&crate::server::Server>,
) -> HashSet<String> {
    let mut active = turn_active.clone();
    if let Some(db) = session_db {
        match read_active(db).await {
            Ok(refs) => {
                let session_active: HashSet<_> =
                    refs.into_iter().map(|r| r.name().to_string()).collect();
                active.retain(|name| session_active.contains(name));
            }
            Err(error) => {
                warn!(%error, "Could not read active extensions; no extension is active");
                active.clear();
            }
        }
    }
    if let Some(server) = server {
        let disabled = server.agent_disabled_extensions(agent_name).await;
        active.retain(|name| !disabled.contains(name));
    }
    active
}

/// Decision returned from a `tool_call` hook.
#[derive(Debug)]
pub enum ToolCallDecision {
    /// Continue execution. Args may have been mutated in place.
    Continue,
    /// Skip the tool call; synthesize a result with this reason.
    Block { reason: String },
}

/// Lightweight context handed to hook implementations.
///
/// Deliberately narrower than `ToolContext` — extensions should not be
/// mutating tool scopes, grants, or hosts. Session access is exposed so
/// extensions can read history or append entries via the existing
/// `Session` API.
///
/// `active_extensions` carries the per-session active-extension set. The
/// hub's `fire_<kind>` methods use it to skip handlers whose owner isn't
/// active for this session, so a `/extensions remove memory` immediately
/// stops the memory extension's hooks from firing on subsequent turns.
pub struct HookContext {
    pub agent_name: String,
    pub model: Option<String>,
    pub call_depth: usize,
    pub session: Arc<Mutex<Session>>,
    pub active_extensions: HashSet<String>,
    /// Handle to the running `RoutineEngine`, threaded from `Server` at
    /// context construction. Scheduling extensions resync the live heap
    /// through this after a committed schedule mutation. `None` under
    /// `--print` (no engine running) and in tests.
    pub routine_engine: Option<Arc<crate::routine::RoutineEngine>>,
}

impl HookContext {
    /// Read the settings JSON for the named extension off the current
    /// session's DB. Returns `json!({})` if no override is stored —
    /// callers typically fall back to the extension's own
    /// [`Extension::default_settings`] when keys are missing.
    pub async fn get_settings(&self, ext_name: &str) -> serde_json::Value {
        let session = self.session.lock().await;
        read_settings(session.database(), ext_name).await
    }

    /// Edit settings from one transaction, persisting only changed fields.
    pub(crate) async fn update_settings<R>(
        &self,
        ext_name: &str,
        edit: impl FnOnce(&mut serde_json::Value) -> anyhow::Result<R>,
    ) -> anyhow::Result<R> {
        let db = self.session.lock().await.database().clone();
        update_settings(&db, ext_name, false, edit).await
    }

    /// Persist a new settings value for the named extension on this
    /// session's DB. Overwrites any prior value.
    pub async fn set_settings(
        &self,
        ext_name: &str,
        value: serde_json::Value,
    ) -> anyhow::Result<()> {
        let session = self.session.lock().await;
        write_settings(session.database(), ext_name, value).await
    }
}

/// Outcome of an extension-registered slash command.
///
/// Mirrors `commands::CommandOutcome::Text`/`Error` — extensions can't
/// produce session switches or session lists, which are bridge-coupled.
pub enum ExtensionCommandOutcome {
    Text(String),
    Error(String),
}

/// Handler for a slash command registered by an extension.
pub trait ExtensionCommand: Send + Sync {
    fn description(&self) -> &'static str;

    /// Invoke the command. `args` is everything after the command name,
    /// trimmed. `ctx` carries the same session/agent info as a hook.
    fn invoke<'a>(
        &'a self,
        args: &'a str,
        ctx: &'a HookContext,
    ) -> Pin<Box<dyn Future<Output = ExtensionCommandOutcome> + Send + 'a>>;
}

/// An extension is a compile-time Rust type that hooks into the agent
/// runtime. Tools, slash commands, lifecycle hooks and public settings
/// declarations all flow through [`ExtensionHub`].
/// Implementations are registered in
/// `src/extensions/mod.rs::register_builtins`.
pub trait Extension: Send + Sync {
    fn name(&self) -> &'static str;

    /// Persistent identifier for this extension instance, serialized into
    /// the session DB so the active-extension set can be reconstructed
    /// later. Defaults to a `Builtin` ref carrying the chaz binary version
    /// — override for extensions loaded from non-binary sources (eidetica
    /// DB, IPLD, git repo).
    fn extension_ref(&self) -> ExtensionRef {
        ExtensionRef::builtin(self.name())
    }

    /// Declare every hook kind this extension intends to handle. Used
    /// at runtime for inspection / future sandboxing surfaces.
    ///
    /// Tools and commands count: an extension that registers any tool
    /// must include [`HookKind::Tool`]; any command requires
    /// [`HookKind::Command`].
    fn supported_hooks(&self) -> &[HookKind];

    /// Hook ABI version. Bumped when the hook interface changes shape in
    /// a backwards-incompatible way. Orthogonal to [`extension_ref`] —
    /// `extension_ref` identifies *which* extension is loaded;
    /// `extension_api_version` identifies *which hook contract* it expects.
    fn extension_api_version(&self) -> u32 {
        1
    }

    /// Defaults for the extension's settings, including every declared field.
    /// This does not seed a settings document or alter raw settings reads.
    fn default_settings(&self) -> serde_json::Value {
        serde_json::json!({})
    }

    /// Public preferences, independent of activation or instantiation.
    /// Undeclared keys are not exposed through the generic field editor.
    fn setting_fields(&self) -> &'static [SettingField] {
        &[]
    }

    /// Optional pure TUI declaration, discovered without a runtime instance.
    fn composer_ui(&self) -> Option<&'static composer::ComposerUi> {
        None
    }

    // ---- Cap-based install path -----------------------------------------
    //
    // These methods drive the cap-based install flow. Extensions that
    // register nothing get sensible defaults (manifest derived from
    // name + ref + supported_hooks, no providers, empty install).

    /// Static contract the extension publishes. The default derives
    /// from [`Self::name`] + [`Self::extension_ref`] + [`Self::supported_hooks`]
    /// and declares no caps in any direction. Extensions migrating to
    /// the cap surface override this to declare their required /
    /// requested / provided capabilities.
    fn manifest(&self) -> manifest::ExtensionManifest {
        manifest::ExtensionManifest {
            name: self.name().to_string(),
            extension_ref: self.extension_ref(),
            supported_hooks: self.supported_hooks().to_vec(),
            required_capabilities: Vec::new(),
            requested_capabilities: Vec::new(),
            provides_capabilities: Vec::new(),
        }
    }

    // ---- Lifecycle (per-scope) ------------------------------------------
    //
    // Extensions declare the scopes they live at and the host
    // instantiates them at each scope's lifecycle event (peer start
    // / session open / agent load). Each instance publishes its
    // tools / commands / hook handlers / cap impls through typed
    // endpoints on [`ExtensionInstance`].

    /// Where this extension lives. Default: `&[Scope::Global]` — one
    /// instance per peer for the binary's lifetime.
    ///
    /// Extensions that contribute at multiple lifecycle scopes return
    /// each scope in the slice. The host instantiates them once per
    /// scope; each `instantiate()` call's `ScopeCtx` variant matches
    /// the scope being constructed. `memory` and `skills` use this
    /// to expose Global tools/commands plus per-session caps from one
    /// extension type.
    fn scopes(&self) -> &[instance::Scope] {
        &[instance::Scope::Global]
    }

    /// Construct a runtime instance of this extension at the given
    /// scope. The host calls this at the scope's lifecycle event
    /// (e.g. `session_start` for `Scope::PerSession`) and holds the
    /// returned instance until the matching teardown.
    ///
    /// Default: return a no-op [`instance::LegacyInstance`] — useful
    /// for tests that only need a registered Extension without any
    /// runtime contribution.
    fn instantiate<'a>(
        &'a self,
        _scope_ctx: instance::ScopeCtx<'a>,
    ) -> instance::InstantiateFuture<'a> {
        let manifest = self.manifest();
        Box::pin(async move {
            Ok(Arc::new(instance::LegacyInstance::new(manifest))
                as Arc<dyn instance::ExtensionInstance>)
        })
    }
}

/// Internal wrapper that tags a hook handler with the extension that
/// registered it. Owner attribution is the foundation for per-session
/// enforcement, inspection, and (eventually) sandboxing.
struct RegisteredHook<T: ?Sized> {
    // Read by the per-session filter that lands in the next step; the
    // attribution is laid down here so the wrapper shape is stable.
    #[allow(dead_code)]
    owner: &'static str,
    hook: Box<T>,
}

/// Internal wrapper that tags an extension slash command with its owner.
///
/// `Arc` (not `Box`) so the same handler can flow in from either the
/// legacy install path (which produces `Box<dyn ExtensionCommand>`,
/// converted via `Arc::from`) or an `ExtensionInstance::commands()`
/// drain (which already produces `Arc<dyn ExtensionCommand>`).
struct RegisteredCommand {
    owner: &'static str,
    handler: Arc<dyn ExtensionCommand>,
}

/// Internal wrapper that tags a registered tool with its owner.
struct RegisteredTool {
    owner: &'static str,
    tool: Arc<dyn Tool>,
}

/// Record that an extension hook handler panicked. Called from the
/// `Err` arm of every fire_* `catch_unwind` site. Free function (rather
/// than a closure) so the same shape is reused across all six hook
/// kinds; the payload is dropped (the unwinding allocator is fine to
/// release it here) to keep the fire path `Send`.
fn log_hook_panic(owner: &'static str, hook: &'static str) {
    tracing::error!(
        extension = owner,
        hook = hook,
        "extension hook handler panicked; continuing with default"
    );
}

/// One Global-scope extension whose `instantiate` returned `Err` or
/// panicked at install time. Mirrors [`crate::mcp::McpRegistryEntry`]'s
/// `Failed` status for the non-MCP path: queryable after the fact so a
/// degraded peer can be surfaced without reading logs.
#[derive(Clone, Debug)]
pub struct ExtensionInstallFailure {
    pub name: String,
    pub error: String,
}

/// Central registry for hook handlers, extension commands, and the
/// extensions themselves. Held on `Server` as `Arc<ExtensionHub>`.
pub struct ExtensionHub {
    extensions: Vec<Arc<dyn Extension>>,
    setting_fields: HashMap<&'static str, Option<RegisteredSettingFields>>,
    before_agent_start: Vec<RegisteredHook<dyn HookBeforeAgentStart>>,
    tool_call: Vec<RegisteredHook<dyn HookToolCall>>,
    tool_result: Vec<RegisteredHook<dyn HookToolResult>>,
    agent_end: Vec<RegisteredHook<dyn HookAgentEnd>>,
    session_start: Vec<RegisteredHook<dyn HookSessionStart>>,
    session_shutdown: Vec<RegisteredHook<dyn HookSessionShutdown>>,
    commands: HashMap<String, RegisteredCommand>,
    /// Tools registered by extensions, indexed by descriptor name.
    tools: HashMap<String, RegisteredTool>,
    /// Names reserved by built-in slash commands; extensions cannot register
    /// these. Populated by [`ExtensionHub::reserve_builtin_commands`] during
    /// hub construction.
    reserved_command_names: HashSet<String>,

    /// Reverse index: which hook kinds did each extension actually register
    /// a handler for? Populated incrementally by every `on_<kind>` call and
    /// validated against `supported_hooks()` when the extension finishes
    /// registering. Subset of declared kinds — an extension can declare a
    /// kind and not register one (legal; the slot is just empty).
    hooks_by_extension: HashMap<&'static str, HashSet<HookKind>>,
    /// Reverse index: which slash commands did each extension register?
    /// Built alongside the per-name command map for inspection.
    commands_by_extension: HashMap<&'static str, HashSet<String>>,
    /// Reverse index: which tools did each extension register?
    tools_by_extension: HashMap<&'static str, HashSet<String>>,

    /// Per-extension routine handlers, keyed by extension name. The
    /// only surviving slot on [`handler::InstalledExtension`] —
    /// populated by `drain_global_instance` from each Global
    /// instance's `routine_handler()` endpoint and consulted by
    /// [`Self::dispatch_routine`].
    installed: HashMap<String, handler::InstalledExtension>,
    /// Global-scope extensions whose `instantiate` returned `Err` or
    /// panicked at install time, keyed by extension name and holding
    /// the error message. Populated by `install_all` and queryable via
    /// [`Self::install_failures`] — the non-MCP mirror of
    /// `McpRegistry`'s `Failed` entries.
    install_failures: HashMap<String, String>,
    /// Interned extension-name strings — the per-kind hook vectors
    /// store `owner: &'static str`, so names flowing in as `String`
    /// (from manifests) get leaked once here. Bounded (<< 100 names).
    name_intern: HashSet<&'static str>,
    /// Session registry handle the hub uses to resolve session-scoped
    /// routine fires into a `(ConversationId, Database)` so it can
    /// build per-session caps (SessionRead/Write/Settings). `None` in
    /// tests that exercise the hub in isolation; production builds set
    /// it via [`Self::set_session_registry`] after both the hub and
    /// the registry are constructed.
    session_registry: Option<Arc<SessionRegistry>>,
    /// Hosted index — the hub uses this (together with
    /// `session_registry`) to build scoped `AgentStateAdmin` handles
    /// for extensions that declare the cap. `None` until
    /// [`Self::set_hosted_index`] is called during bootstrap.
    hosted_index: Option<HostedIndex>,
    /// Per-extension agent allowlist sourced from
    /// `Config::agent_state_allowlist`. Maps extension name → allowed
    /// agent display names. An absent entry means unrestricted.
    agent_state_allowlist: HashMap<String, Vec<String>>,
    /// Operator `context_projection` grants, held in invocation order
    /// (conversation phase, then full-context phase, list order within).
    context_projection: Vec<projection::ContextProjectionGrant>,
    pub(crate) context_strategy: Option<context_strategy::ContextStrategyGrant>,
    durable_context: Vec<durable_context::DurableContextGrant>,

    // ---- Lifecycle instance bookkeeping -----------------------------------
    //
    // The new extension model (see `instance.rs`) instantiates extensions
    // at their declared scope and holds the resulting `ExtensionInstance`
    // until the corresponding teardown. These maps are populated lazily —
    // on session_start for `PerSession`, on agent load for `PerAgent`,
    // and at the end of `install_all` for `Global`. Empty until at least
    // one extension migrates off the legacy install path.
    /// Global-scope instances: one per extension, keyed by extension
    /// name. Populated at the end of `install_all` for every extension
    /// whose `scope()` returns `Scope::Global` — that's the default,
    /// so this map ends up holding a `LegacyInstance` per extension
    /// during the migration window.
    global_instances: HashMap<String, Arc<dyn instance::ExtensionInstance>>,

    /// Per-agent instances, keyed by `(agent_db_id, extension_name)`.
    /// Empty until per-agent extensions land. RwLock so the lazy
    /// agent-load path can populate from a `&self` dispatch point;
    /// reads dominate.
    agent_instances: tokio::sync::RwLock<
        HashMap<(eidetica::entry::ID, String), Arc<dyn instance::ExtensionInstance>>,
    >,

    /// Per-session instances, keyed by `(session_db_id, extension_name)`.
    /// Populated lazily on first dispatch for a session (the
    /// session_start hook surface is the future eager trigger). RwLock
    /// so context-tail / prompt-augmentation dispatch can populate
    /// from `&self`.
    session_instances:
        tokio::sync::RwLock<HashMap<(String, String), Arc<dyn instance::ExtensionInstance>>>,

    /// Peer-handle bag built from the same deps `install_all` uses,
    /// stored so per-session/per-agent instantiation can hand it to
    /// `ScopeCtx` without rebuilding from scratch on every event.
    /// `None` until the host wires it via [`Self::set_peer_handles`].
    peer_handles: Option<Arc<instance::PeerHandles>>,
    turn_complete_tasks: Mutex<turn::TurnCompleteTasks>,
}

impl Default for ExtensionHub {
    fn default() -> Self {
        Self::new()
    }
}

impl ExtensionHub {
    pub fn new() -> Self {
        Self {
            extensions: Vec::new(),
            setting_fields: HashMap::new(),
            before_agent_start: Vec::new(),
            tool_call: Vec::new(),
            tool_result: Vec::new(),
            agent_end: Vec::new(),
            session_start: Vec::new(),
            session_shutdown: Vec::new(),
            commands: HashMap::new(),
            tools: HashMap::new(),
            reserved_command_names: HashSet::new(),
            hooks_by_extension: HashMap::new(),
            commands_by_extension: HashMap::new(),
            tools_by_extension: HashMap::new(),
            installed: HashMap::new(),
            install_failures: HashMap::new(),
            name_intern: HashSet::new(),
            session_registry: None,
            hosted_index: None,
            agent_state_allowlist: HashMap::new(),
            context_projection: Vec::new(),
            context_strategy: None,
            durable_context: Vec::new(),
            global_instances: HashMap::new(),
            agent_instances: tokio::sync::RwLock::new(HashMap::new()),
            session_instances: tokio::sync::RwLock::new(HashMap::new()),
            peer_handles: None,
            turn_complete_tasks: Mutex::new(turn::TurnCompleteTasks::default()),
        }
    }

    /// Install the peer-handle bag used to construct
    /// [`instance::ScopeCtx`] for lifecycle instantiation. Must be set
    /// before any per-session / per-agent extension instantiates.
    /// Idempotent.
    pub fn set_peer_handles(&mut self, handles: Arc<instance::PeerHandles>) {
        self.peer_handles = Some(handles);
    }

    /// Compose the live instance set for one turn:
    /// `global ∪ agent ∪ session`. Per-session overrides per-agent
    /// overrides global when an extension is present at multiple
    /// scopes (today this can't happen, but the precedence is part of
    /// the contract for when it will).
    ///
    /// `agent_db_id` is the agent's database ID (for the per-agent
    /// lookup); `session_db_id` is the session DB's root ID string.
    /// Either may produce no matches — global-only extensions still
    /// fire.
    pub async fn instances_for_turn(
        &self,
        agent_db_id: Option<&eidetica::entry::ID>,
        session_db_id: Option<&str>,
    ) -> Vec<Arc<dyn instance::ExtensionInstance>> {
        // Walk global, then agent, then session, deduping by extension
        // name. Later wins so per-session > per-agent > global.
        let mut by_name: HashMap<String, Arc<dyn instance::ExtensionInstance>> = HashMap::new();
        for (name, inst) in &self.global_instances {
            by_name.insert(name.clone(), inst.clone());
        }
        if let Some(agent_id) = agent_db_id {
            let agents = self.agent_instances.read().await;
            for ((id, name), inst) in agents.iter() {
                if id == agent_id {
                    by_name.insert(name.clone(), inst.clone());
                }
            }
        }
        if let Some(session_id) = session_db_id {
            let sessions = self.session_instances.read().await;
            for ((id, name), inst) in sessions.iter() {
                if id == session_id {
                    by_name.insert(name.clone(), inst.clone());
                }
            }
        }
        by_name.into_values().collect()
    }

    /// Lazily instantiate every `Scope::PerSession` extension for the
    /// given session DB if not already cached. Idempotent — subsequent
    /// calls for the same session are cheap no-ops. Returns the set of
    /// instances for the session (cloned `Arc`s).
    ///
    /// Called by the dispatch path before iterating per-session
    /// endpoints. The session_start hook surface will eventually drive
    /// eager instantiation, but lazy is good enough for the first
    /// migration: the cost is a single read-then-maybe-write the first
    /// time a session is dispatched, and zero on every subsequent
    /// dispatch.
    pub async fn ensure_session_instances(
        &self,
        session_db: &eidetica::Database,
    ) -> Vec<Arc<dyn instance::ExtensionInstance>> {
        let session_id = session_db.root_id().to_string();
        // Fast path: already populated for this session.
        {
            let read = self.session_instances.read().await;
            let existing: Vec<_> = read
                .iter()
                .filter(|((sid, _), _)| sid == &session_id)
                .map(|(_, inst)| inst.clone())
                .collect();
            if !existing.is_empty() {
                return existing;
            }
        }

        // Need to populate. We can only build instances if
        // `peer_handles` has been wired by the host. Without it, fall
        // back to "no per-session instances" — extensions stay on the
        // legacy path.
        let Some(peer) = self.peer_handles.clone() else {
            return Vec::new();
        };

        let mut built: Vec<(String, Arc<dyn instance::ExtensionInstance>)> = Vec::new();
        for ext in &self.extensions {
            if !ext.scopes().contains(&instance::Scope::PerSession) {
                continue;
            }
            let scope_ctx = instance::ScopeCtx::Session {
                peer: &peer,
                session_db_id: &session_id,
                session_db,
            };
            match ext.instantiate(scope_ctx).await {
                Ok(inst) => {
                    let name = inst.manifest().name.clone();
                    built.push((name, inst));
                }
                Err(e) => {
                    warn!(
                        extension = %ext.manifest().name,
                        session = %session_id,
                        error = %e,
                        "Per-session instantiate failed; extension inactive for this session"
                    );
                }
            }
        }

        let mut write = self.session_instances.write().await;
        let mut out = Vec::with_capacity(built.len());
        for (name, inst) in built {
            // Another concurrent caller may have populated since the
            // read above — first-write-wins to keep instance identity
            // stable across a session.
            let entry = write
                .entry((session_id.clone(), name))
                .or_insert_with(|| inst.clone());
            out.push(entry.clone());
        }
        out
    }

    /// True if any registered extension declares [`Scope::PerAgent`].
    /// The per-agent lifecycle is zero-cost until at least one extension
    /// opts in: the dispatch path skips agent-DB resolution entirely
    /// when this returns false.
    fn has_per_agent_extensions(&self) -> bool {
        self.extensions
            .iter()
            .any(|e| e.scopes().contains(&instance::Scope::PerAgent))
    }

    /// Lazily instantiate every [`Scope::PerAgent`] extension for the
    /// given agent DB if not already cached. Idempotent; the mirror of
    /// [`Self::ensure_session_instances`], keyed by the agent DB's root
    /// ID so two sessions driven by the same agent share one instance.
    ///
    /// Like the session path, instantiation needs `peer_handles`; without
    /// it (isolated tests) this is a no-op and the agent contributes no
    /// per-agent instances.
    pub async fn ensure_agent_instances(
        &self,
        agent_name: &str,
        agent_db: &eidetica::Database,
    ) -> Vec<Arc<dyn instance::ExtensionInstance>> {
        let agent_id = agent_db.root_id().clone();
        // Fast path: already populated for this agent.
        {
            let read = self.agent_instances.read().await;
            let existing: Vec<_> = read
                .iter()
                .filter(|((aid, _), _)| aid == &agent_id)
                .map(|(_, inst)| inst.clone())
                .collect();
            if !existing.is_empty() {
                return existing;
            }
        }

        let Some(peer) = self.peer_handles.clone() else {
            return Vec::new();
        };

        let mut built: Vec<(String, Arc<dyn instance::ExtensionInstance>)> = Vec::new();
        for ext in &self.extensions {
            if !ext.scopes().contains(&instance::Scope::PerAgent) {
                continue;
            }
            let scope_ctx = instance::ScopeCtx::Agent {
                peer: &peer,
                agent_name,
                agent_db,
            };
            match ext.instantiate(scope_ctx).await {
                Ok(inst) => {
                    let name = inst.manifest().name.clone();
                    built.push((name, inst));
                }
                Err(e) => {
                    warn!(
                        extension = %ext.manifest().name,
                        agent = %agent_name,
                        error = %e,
                        "Per-agent instantiate failed; extension inactive for this agent"
                    );
                }
            }
        }

        let mut write = self.agent_instances.write().await;
        let mut out = Vec::with_capacity(built.len());
        for (name, inst) in built {
            let entry = write
                .entry((agent_id.clone(), name))
                .or_insert_with(|| inst.clone());
            out.push(entry.clone());
        }
        out
    }

    /// Resolve and ensure per-agent instances by agent display name.
    ///
    /// Opens the agent's Living Agent DB through the running server
    /// (reached via `peer_handles.server_slot`) and delegates to
    /// [`Self::ensure_agent_instances`]. Returns empty when no extension
    /// declares [`Scope::PerAgent`], when the server isn't wired yet
    /// (isolated tests), or when the agent isn't hosted by this peer.
    async fn ensure_agent_instances_for_name(
        &self,
        agent_name: &str,
    ) -> Vec<Arc<dyn instance::ExtensionInstance>> {
        if !self.has_per_agent_extensions() {
            return Vec::new();
        }
        let Some(peer) = self.peer_handles.as_ref() else {
            return Vec::new();
        };
        let Some(server) = peer.server_slot.get() else {
            return Vec::new();
        };
        let Some(adb) = server.open_agent_db_by_name(agent_name).await else {
            return Vec::new();
        };
        self.ensure_agent_instances(agent_name, adb.database())
            .await
    }

    /// Compose the per-turn instance set that contributes to LLM context
    /// (prompt augmentation, context tails): per-session ∪ per-agent,
    /// deduped by extension name with per-session winning. Global
    /// instances are intentionally excluded here — they don't carry the
    /// session/agent context those endpoints need, and never have.
    async fn context_instances(
        &self,
        agent_name: &str,
        session_db: Option<&Database>,
    ) -> Vec<Arc<dyn instance::ExtensionInstance>> {
        // Stable prefix bytes across turns; session instances still win by name.
        let mut by_name: BTreeMap<String, Arc<dyn instance::ExtensionInstance>> = BTreeMap::new();
        // Agent first, so a same-named per-session instance overwrites it.
        for inst in self.ensure_agent_instances_for_name(agent_name).await {
            by_name.insert(inst.manifest().name.clone(), inst);
        }
        if let Some(db) = session_db {
            for inst in self.ensure_session_instances(db).await {
                by_name.insert(inst.manifest().name.clone(), inst);
            }
        }
        by_name.into_values().collect()
    }

    /// Install the session registry the hub uses to resolve session-
    /// scoped routine fires into per-session caps. Called once at
    /// startup from chaz's main, after both [`Self::new`] and
    /// [`SessionRegistry::new`]. Idempotent — later calls overwrite.
    pub fn set_session_registry(&mut self, registry: Arc<SessionRegistry>) {
        self.session_registry = Some(registry);
    }

    /// Install the hosted index the hub uses to build scoped
    /// `AgentStateAdmin` handles. Called once at startup from chaz's
    /// main. Must be set before `install_all`.
    pub fn set_hosted_index(&mut self, index: HostedIndex) {
        self.hosted_index = Some(index);
    }

    /// Install the per-extension agent allowlist sourced from
    /// `Config::agent_state_allowlist`. Called once at startup from
    /// chaz's main. Must be set before `install_all`.
    pub fn set_agent_state_allowlist(&mut self, allowlist: HashMap<String, Vec<String>>) {
        self.agent_state_allowlist = allowlist;
    }

    /// Install the operator's `context_projection` grants. Rejects a list
    /// the runtime could not apply unambiguously (blank or repeated names).
    pub fn set_context_projection_grants(
        &mut self,
        grants: &[projection::ContextProjectionGrant],
    ) -> Result<(), String> {
        projection::validate_grants(grants)?;
        self.context_projection = projection::invocation_order(grants);
        Ok(())
    }

    /// Whether any context projector is granted. When false the runtime
    /// sends every model call's baseline untouched.
    pub fn has_context_projection(&self) -> bool {
        !self.context_projection.is_empty()
    }

    pub(crate) fn check_prompt_only_compatible(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.context_projection.iter().any(|grant| grant.required)
                && !self.durable_context.iter().any(|grant| grant.required),
            "prompt-only job conflicts with required ambient context extensions"
        );
        Ok(())
    }

    /// Resolve the context projectors eligible for one model call.
    ///
    /// Eligible = granted ∩ instantiated for this agent/session (session
    /// over agent over global by name) ∩ active for the turn (session set
    /// minus agent opt-outs) ∩ still active in the session's extension log
    /// at this call ∩ manifest provides `context_projection` ∩ endpoint
    /// present. A required grant that fails any check refuses the call; an
    /// optional one is skipped without being invoked. Current agent opt-outs
    /// also attenuate the turn's active set at this boundary.
    pub(crate) async fn resolve_context_projectors(
        &self,
        agent_name: &str,
        session_db: Option<&Database>,
        turn_active: &HashSet<String>,
    ) -> Result<Vec<projection::ResolvedProjector>, projection::ProjectionError> {
        if self.context_projection.is_empty() {
            return Ok(Vec::new());
        }
        let active = self
            .active_extensions_for_call(agent_name, session_db, turn_active)
            .await;
        let instances = self.scoped_instances(agent_name, session_db).await;
        let mut resolved = Vec::new();
        for grant in &self.context_projection {
            let name = grant.extension.as_str();
            let projector = match instances.get(name) {
                None => Err("no instance exists for this agent or session"),
                Some(_) if !active.contains(name) => {
                    Err("it is not active for this session and agent")
                }
                Some(inst)
                    if !inst
                        .manifest()
                        .provides_capabilities
                        .contains(&caps::CapabilityKind::ContextProjection) =>
                {
                    Err("its manifest does not provide context_projection")
                }
                Some(inst) => inst
                    .context_projector()
                    .ok_or("it publishes no context projector"),
            };
            match projector {
                Ok(projector) => resolved.push(projection::ResolvedProjector {
                    extension: grant.extension.clone(),
                    authority: grant.authority,
                    required: grant.required,
                    projector,
                }),
                Err(reason) if grant.required => {
                    return Err(projection::ProjectionError::RequiredUnavailable {
                        extension: grant.extension.clone(),
                        reason: reason.to_string(),
                    });
                }
                Err(reason) => {
                    tracing::debug!(
                        extension = name,
                        reason,
                        "Optional context projector skipped"
                    );
                }
            }
        }
        Ok(resolved)
    }

    /// Attenuate the turn's active set with current session/agent revocations.
    /// Used at both model-call and actual tool-execution boundaries; never
    /// enables an extension that was absent from the turn's authority.
    pub(crate) async fn active_extensions_for_call(
        &self,
        agent_name: &str,
        session_db: Option<&Database>,
        turn_active: &HashSet<String>,
    ) -> HashSet<String> {
        let server = self
            .peer_handles
            .as_ref()
            .and_then(|peer| peer.server_slot.get());
        attenuate_active_extensions(agent_name, session_db, turn_active, server.as_deref()).await
    }

    /// Every instance reachable for `(agent, session)`, keyed by extension
    /// name with per-session over per-agent over global precedence.
    async fn scoped_instances(
        &self,
        agent_name: &str,
        session_db: Option<&Database>,
    ) -> HashMap<String, Arc<dyn instance::ExtensionInstance>> {
        let mut instances: HashMap<String, Arc<dyn instance::ExtensionInstance>> = self
            .global_instances
            .iter()
            .map(|(name, inst)| (name.clone(), inst.clone()))
            .collect();
        for inst in self.context_instances(agent_name, session_db).await {
            instances.insert(inst.manifest().name.clone(), inst);
        }
        instances
    }

    /// Snapshot of `InstalledExtension` for a registered extension.
    /// Returns `None` for extensions with no routine handler.
    pub fn installed_for(&self, name: &str) -> Option<&handler::InstalledExtension> {
        self.installed.get(name)
    }

    /// Dispatch one routine fire to the named extension's routine
    /// handler.
    ///
    /// `scope` is recorded for tracing; the routine handler reads the
    /// session/agent it targets out of its own opaque payload, not from
    /// the dispatch call.
    ///
    /// Returns `Ok(())` if dispatch succeeded (the handler returned
    /// `Ok`); `Err(...)` if the handler errored, the extension isn't
    /// installed, or the installed extension didn't register a routine
    /// handler. The engine's failure-handling pass uses the `Err` path
    /// to drive `consecutive_failures` / auto-disable.
    pub async fn dispatch_routine(
        &self,
        extension: &str,
        scope: &RoutineScope,
        payload: serde_json::Value,
    ) -> anyhow::Result<()> {
        let installed = self.installed.get(extension).ok_or_else(|| {
            anyhow::anyhow!("no installed extension named '{extension}' to dispatch routine to")
        })?;
        let handler = installed.routine_handler.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "extension '{extension}' has no routine_handler — declare it in install()"
            )
        })?;
        tracing::debug!(extension, ?scope, "dispatching routine fire");
        handler.on_fire(payload).await
    }

    /// Build a turn-scoped [`HubCapResolver`] that walks
    /// `instances_for_turn(agent_db_id, session_db_id)`.
    ///
    /// One per turn — cheap to build (snapshots `Arc`s out of the live
    /// instance map) and small enough to live on the stack of the
    /// caller. The resolver is `Send + Sync + 'static` so endpoints
    /// can shove it across `.await` points without lifetime
    /// gymnastics.
    pub async fn cap_resolver_for_turn(
        &self,
        agent_db_id: Option<&eidetica::entry::ID>,
        session_db_id: Option<&str>,
    ) -> HubCapResolver {
        // Lazy session-instance population — same trigger as the
        // augment_system_prompt / context_tails paths.
        if let Some(session_id) = session_db_id
            && let Some(reg) = self.session_registry.as_ref()
            && let Ok((_conv_id, session_db)) = reg.open_session(session_id).await
        {
            let _ = self.ensure_session_instances(&session_db).await;
        }
        let instances = self.instances_for_turn(agent_db_id, session_db_id).await;
        HubCapResolver::snapshot(instances)
    }

    /// Reserve built-in slash command names so extensions can't shadow them.
    pub fn reserve_builtin_commands<I, S>(&mut self, names: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.reserved_command_names
            .extend(names.into_iter().map(Into::into));
    }

    pub fn extension_names(&self) -> Vec<&'static str> {
        self.extensions.iter().map(|e| e.name()).collect()
    }

    /// Validated public preferences for a registered extension, if any.
    pub fn registered_setting_fields(&self, name: &str) -> Option<&RegisteredSettingFields> {
        self.setting_fields.get(name).and_then(Option::as_ref)
    }

    /// Snapshot of every Global-scope extension whose `instantiate`
    /// failed or panicked during [`Self::install_all`], sorted by name. Empty when
    /// every Global extension installed cleanly. Queryable after the
    /// fact so callers (e.g. `/extensions list`) can surface a
    /// degraded peer without reading logs — the non-MCP mirror of
    /// [`crate::mcp::McpRegistry::snapshot`]'s `Failed` entries.
    pub fn install_failures(&self) -> Vec<ExtensionInstallFailure> {
        let mut out: Vec<_> = self
            .install_failures
            .iter()
            .map(|(name, error)| ExtensionInstallFailure {
                name: name.clone(),
                error: error.clone(),
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Hook kinds an extension actually registered a handler for. Always
    /// a subset of [`Extension::supported_hooks`]. Empty for unknown
    /// extension names.
    pub fn hooks_for(&self, name: &str) -> HashSet<HookKind> {
        self.hooks_by_extension
            .get(name)
            .cloned()
            .unwrap_or_default()
    }

    /// Extensions (by name) that have a handler registered for `kind`.
    /// Order matches registration order; useful for iterating dispatch
    /// candidates with deterministic precedence.
    pub fn extensions_for_kind(&self, kind: HookKind) -> Vec<&'static str> {
        self.extensions
            .iter()
            .map(|e| e.name())
            .filter(|n| {
                self.hooks_by_extension
                    .get(n)
                    .map(|s| s.contains(&kind))
                    .unwrap_or(false)
            })
            .collect()
    }

    /// Slash commands registered by each extension. Empty for unknown
    /// extension names.
    pub fn commands_for(&self, name: &str) -> HashSet<String> {
        self.commands_by_extension
            .get(name)
            .cloned()
            .unwrap_or_default()
    }

    /// Tools registered by each extension. Empty for unknown names.
    pub fn tools_for(&self, name: &str) -> HashSet<String> {
        self.tools_by_extension
            .get(name)
            .cloned()
            .unwrap_or_default()
    }

    /// Iterate every registered tool as `(owner, name, Arc<dyn Tool>)`.
    /// Used by `main.rs` to populate the legacy [`crate::tool::ToolRegistry`]
    /// from the hub's hook-registered tools, attributed for per-session
    /// active-set filtering.
    pub fn tools_for_registry(&self) -> Vec<(&'static str, String, Arc<dyn Tool>)> {
        self.tools
            .iter()
            .map(|(name, reg)| (reg.owner, name.clone(), reg.tool.clone()))
            .collect()
    }

    /// Owner extension of a given tool, or `None` for unknown names.
    pub fn tool_owner(&self, name: &str) -> Option<&'static str> {
        self.tools.get(name).map(|r| r.owner)
    }

    /// Snapshot the persistent identifier of every registered extension.
    /// Intended for writing into a session's DB at `session_start` so the
    /// active-extension set can be reproduced later.
    pub fn extension_refs(&self) -> Vec<ExtensionRef> {
        self.extensions.iter().map(|e| e.extension_ref()).collect()
    }

    /// Write `Activated` events for the current extension set into the
    /// session DB's `extensions` table, skipping any whose latest event
    /// already records the same [`ExtensionRef`] as Activated. Idempotent
    /// across session re-starts when the extension set is unchanged;
    /// captures genuine adds (no prior event, or previously Deactivated)
    /// and version bumps (different `version()` on the same name).
    ///
    /// Deactivations are not synthesized here — those come from a future
    /// runtime remove API, which writes a `Deactivated` event directly.
    pub async fn record_active(&self, session_db: &Database) -> anyhow::Result<()> {
        let current = self.extension_refs();
        let existing = list_events(session_db).await?;

        let mut latest_by_name: HashMap<String, ExtensionEvent> = HashMap::new();
        let mut sorted = existing;
        sorted.sort_by_key(|e| e.timestamp());
        for e in sorted {
            latest_by_name.insert(e.name().to_string(), e);
        }

        // Force monotonicity over the observed log so a newly written event
        // strictly post-dates anything already in the table. Without this,
        // an event synced in from a peer with a skewed clock (or a test
        // that wrote a future-dated event) could end up "older" than what
        // we just appended, and the fold would silently discard our write.
        let max_seen = latest_by_name
            .values()
            .map(|e| e.timestamp())
            .max()
            .unwrap_or(DateTime::<Utc>::MIN_UTC);
        let timestamp = std::cmp::max(Utc::now(), max_seen + chrono::Duration::milliseconds(1));

        let to_write: Vec<ExtensionEvent> = current
            .into_iter()
            .filter_map(|r| {
                let name = r.name().to_string();
                let needs_write = match latest_by_name.get(&name) {
                    Some(ExtensionEvent::Activated { extension_ref, .. }) => extension_ref != &r,
                    // Respect explicit removal: `/extensions remove X`
                    // wrote a Deactivated and that decision persists across
                    // restarts. Re-activation is a deliberate user action,
                    // not something `record_active` should synthesize.
                    Some(ExtensionEvent::Deactivated { .. }) => false,
                    // No prior event for this name — extension is new (or
                    // this is a brand-new session). Default-include.
                    None => true,
                };
                if needs_write {
                    Some(ExtensionEvent::Activated {
                        name,
                        extension_ref: r,
                        timestamp,
                    })
                } else {
                    None
                }
            })
            .collect();

        if to_write.is_empty() {
            return Ok(());
        }
        let txn = session_db.new_transaction().await?;
        let store = txn
            .get_store::<Table<ExtensionEvent>>(EXTENSIONS_STORE)
            .await?;
        for event in to_write {
            store.insert(event).await?;
        }
        txn.commit().await?;
        Ok(())
    }

    /// Record that `owner` has a handler for `kind` in the reverse
    /// index. Called by the install_all drain helpers
    /// ([`Self::register_tool_attributed`] /
    /// [`Self::register_command_attributed`]) and the hook-bridge wiring.
    fn note_hook(&mut self, owner: &'static str, kind: HookKind) {
        self.hooks_by_extension
            .entry(owner)
            .or_default()
            .insert(kind);
    }

    pub fn has_command(&self, name: &str) -> bool {
        self.commands.contains_key(name)
    }

    pub fn list_commands(&self) -> Vec<(&str, &'static str)> {
        self.commands
            .iter()
            .map(|(name, reg)| (name.as_str(), reg.handler.description()))
            .collect()
    }

    /// Owner extension of a given slash command, or `None` for unknown
    /// names. Useful for the upcoming per-session command-dispatch filter.
    pub fn command_owner(&self, name: &str) -> Option<&'static str> {
        self.commands.get(name).map(|r| r.owner)
    }

    // --- hook dispatch ---
    //
    // Every fire_* method filters by `ctx.active_extensions` — a handler
    // whose owner extension isn't in the session's active set is skipped.
    // The active set is computed from the session's `extensions` event log
    // and cached on `Server`; see `Server::active_extensions`.
    //
    // Notification hook polling panics use a per-hook default. A failed
    // tool_call decision blocks the call, including construction-time panic.

    /// Fire `before_agent_start` for every active handler. Each handler
    /// may append messages, which are flattened into a single vector
    /// preserving registration order.
    pub async fn fire_before_agent_start(&self, ctx: &HookContext) -> Vec<RuntimeMessage> {
        let mut out = Vec::new();
        for reg in &self.before_agent_start {
            if !ctx.active_extensions.contains(reg.owner) {
                continue;
            }
            let fut = AssertUnwindSafe(reg.hook.on_before_agent_start(ctx));
            match fut.catch_unwind().await {
                Ok(msgs) => out.extend(msgs),
                Err(_) => log_hook_panic(reg.owner, "before_agent_start"),
            }
        }
        out
    }

    /// Fire `tool_call` for every active handler. Args are mutated in
    /// place. First `Block` or panic short-circuits the rest.
    pub async fn fire_tool_call(
        &self,
        ctx: &HookContext,
        tool_name: &str,
        args: &mut serde_json::Value,
    ) -> ToolCallDecision {
        for reg in &self.tool_call {
            if !ctx.active_extensions.contains(reg.owner) {
                continue;
            }
            // Construct inside the caught future so synchronous handler
            // failures have the same blocked outcome as polling failures.
            let fut = AssertUnwindSafe(async { reg.hook.on_tool_call(ctx, tool_name, args).await });
            match fut.catch_unwind().await {
                Ok(ToolCallDecision::Continue) => {}
                Ok(ToolCallDecision::Block { reason }) => {
                    return ToolCallDecision::Block { reason };
                }
                Err(_) => {
                    warn!(
                        extension = reg.owner,
                        hook = "tool_call",
                        "extension decision hook panicked; blocking tool call"
                    );
                    return ToolCallDecision::Block {
                        reason: format!("Extension '{}' tool_call hook panicked", reg.owner),
                    };
                }
            }
        }
        ToolCallDecision::Continue
    }

    /// Fire `tool_result`. Active handlers run in registration order;
    /// each receives the (possibly transformed) result from the previous.
    pub async fn fire_tool_result(
        &self,
        ctx: &HookContext,
        tool_name: &str,
        result: String,
    ) -> String {
        let mut acc = result;
        for reg in &self.tool_result {
            if !ctx.active_extensions.contains(reg.owner) {
                continue;
            }
            // Clone for the call so a panic leaves the prior `acc`
            // intact (the input was moved into the future).
            let prev = acc.clone();
            let fut = AssertUnwindSafe(reg.hook.on_tool_result(ctx, tool_name, acc));
            acc = match fut.catch_unwind().await {
                Ok(s) => s,
                Err(_) => {
                    log_hook_panic(reg.owner, "tool_result");
                    prev
                }
            };
        }
        acc
    }

    /// Enqueue successful-turn observation without waiting for auxiliary work.
    /// Resolve scoped endpoints now; the task owns only this turn's public data
    /// and scoped host handles, never the hub itself.
    pub async fn fire_turn_complete(
        &self,
        ctx: &HookContext,
        messages: impl FnOnce() -> Vec<RuntimeMessage> + Send,
        tools: &[crate::tool::ToolDefinition],
        backend: &crate::backends::BackendManager,
        security: &crate::security::SecurityContext,
        cancel: Option<&crate::runtime::TurnCancel>,
    ) {
        self.fire_turn_complete_for((ctx, None), messages, tools, backend, security, cancel)
            .await;
    }

    pub(crate) async fn fire_turn_complete_for(
        &self,
        (ctx, agent): (&HookContext, Option<&crate::hosted_index::DbEntry>),
        messages: impl FnOnce() -> Vec<RuntimeMessage> + Send,
        tools: &[crate::tool::ToolDefinition],
        backend: &crate::backends::BackendManager,
        security: &crate::security::SecurityContext,
        cancel: Option<&crate::runtime::TurnCancel>,
    ) {
        let Some(registry) = self.session_registry.as_ref() else {
            return;
        };
        // The turn's authority is an upper bound: no later session/agent
        // change can activate an observer absent here. Include scoped factories,
        // whose instances may not exist yet, rather than the Global hook index.
        if !self.extensions.iter().any(|extension| {
            let manifest = extension.manifest();
            ctx.active_extensions.contains(&manifest.name)
                && manifest.supported_hooks.contains(&HookKind::TurnComplete)
        }) {
            return;
        }
        let db = ctx.session.lock().await.database().clone();
        let id = db.root_id().to_string();
        // The caller must hold a session this peer can open with its keys.
        if registry.open_session(&id).await.is_err() {
            return;
        }
        let mut instances: Vec<_> = self
            .scoped_instances(&ctx.agent_name, Some(&db))
            .await
            .into_iter()
            .collect();
        let active = self
            .active_extensions_for_call(&ctx.agent_name, Some(&db), &ctx.active_extensions)
            .await;
        instances.sort_by(|a, b| a.0.cmp(&b.0));
        let endpoints: Vec<_> = instances
            .into_iter()
            .filter(|(name, instance)| {
                active.contains(name)
                    && instance
                        .manifest()
                        .supported_hooks
                        .contains(&HookKind::TurnComplete)
            })
            .filter_map(|(name, instance)| {
                let endpoint = instance.turn_complete_hook()?;
                let declaration = self.registered_setting_fields(&name).cloned();
                Some((name, endpoint, declaration))
            })
            .collect();
        if endpoints.is_empty() {
            return;
        }
        let messages = messages();
        let registry = registry.clone();
        let backend = backend.clone();
        let security = security.clone();
        let agent_name = ctx.agent_name.clone();
        let model = ctx.model.clone();
        let call_depth = ctx.call_depth;
        // Never keep the owning hub/server alive through queued work.
        let server = self
            .peer_handles
            .as_ref()
            .and_then(|peer| peer.server_slot.get())
            .map(|server| Arc::downgrade(&server));
        let tools = tools.to_vec();
        // Use the identity bound at turn start, not a display-name lookup
        // that could find a different Agent DB by the time the turn ends.
        let agent = agent.cloned();
        let work = async move {
            for (name, endpoint, declaration) in endpoints {
                let fut = AssertUnwindSafe(async {
                    // Queueing must not extend authority past a later revocation.
                    if registry
                        .open_session(&db.root_id().to_string())
                        .await
                        .is_err()
                    {
                        return Ok(());
                    }
                    let active = attenuate_active_extensions(
                        &agent_name,
                        Some(&db),
                        &active,
                        server
                            .as_ref()
                            .and_then(std::sync::Weak::upgrade)
                            .as_deref(),
                    )
                    .await;
                    if !active.contains(&name) {
                        return Ok(());
                    }
                    let agent_settings = match &declaration {
                        Some(_) => agent_layer(Some(&registry), agent.as_ref(), &name).await?,
                        None => serde_json::json!({}),
                    };
                    let turn = turn::TurnCompleteContext {
                        agent_name: &agent_name,
                        model: model.as_deref(),
                        call_depth,
                        messages: &messages,
                        tools: &tools,
                        extension: &name,
                        declaration: declaration.as_ref(),
                        agent_settings,
                        db: &db,
                        registry: &registry,
                        backend: &backend,
                        security: &security,
                        completion_used: std::sync::atomic::AtomicBool::new(false),
                    };
                    endpoint.on_turn_complete(&turn).await
                });
                match tokio::time::timeout(std::time::Duration::from_secs(15), fut.catch_unwind())
                    .await
                {
                    Ok(Ok(Ok(()))) => {}
                    Ok(Ok(Err(error))) => {
                        warn!(extension = %name, %error, "Turn-complete extension failed; preserving user turn")
                    }
                    Ok(Err(_)) => {
                        warn!(extension = %name, "Turn-complete extension panicked; preserving user turn")
                    }
                    Err(_) => {
                        warn!(extension = %name, "Turn-complete extension timed out; preserving user turn")
                    }
                }
            }
        };
        self.turn_complete_tasks
            .lock()
            .await
            .spawn(id, cancel.cloned(), work);
    }

    /// Run `session_naming`'s on-demand generation for `agent_name` in this
    /// session, outside any turn. `messages` is the conversation to name.
    /// It requires the extension to be registered and active for the session
    /// and agent, but not `enabled`: automatic calls stay off. Settings
    /// resolve exactly as for a turn (session pin, agent default, extension
    /// default), and the session's observation lock orders it after any
    /// automatic attempt already queued.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn generate_session_metadata(
        &self,
        agent_name: &str,
        model: Option<&str>,
        db: &Database,
        messages: &[RuntimeMessage],
        backend: &crate::backends::BackendManager,
        security: &crate::security::SecurityContext,
    ) -> anyhow::Result<crate::extensions::session_naming::Generated> {
        const NAME: &str = "session_naming";
        let registry = self
            .session_registry
            .as_ref()
            .context("session registry is unavailable")?;
        anyhow::ensure!(
            self.extensions.iter().any(|e| e.name() == NAME),
            "session_naming is not installed on the executing peer"
        );
        let active = self
            .active_extensions_for_call(agent_name, Some(db), &HashSet::from([NAME.to_owned()]))
            .await;
        anyhow::ensure!(
            active.contains(NAME),
            "session_naming is not active for this session and agent"
        );
        let declaration = self.registered_setting_fields(NAME);
        let agent = self
            .peer_handles
            .as_ref()
            .and_then(|peer| peer.agent_index.find_by_name(agent_name));
        let agent_settings = agent_layer(Some(registry), agent.as_ref(), NAME).await?;
        let serial = self
            .turn_complete_tasks
            .lock()
            .await
            .serial(&db.root_id().to_string());
        let _guard = serial.lock().await;
        let ctx = turn::TurnCompleteContext {
            agent_name,
            model,
            call_depth: 0,
            messages,
            tools: &[],
            extension: NAME,
            declaration,
            agent_settings,
            db,
            registry,
            backend,
            security,
            completion_used: std::sync::atomic::AtomicBool::new(false),
        };
        crate::extensions::session_naming::generate_now(&ctx).await
    }

    pub(crate) async fn stop_session_turn_complete(&self, id: &str) {
        self.turn_complete_tasks.lock().await.stop_session(id).await;
    }

    /// Cancel and join auxiliary observations before this server generation ends.
    pub(crate) async fn shutdown_turn_complete(&self) {
        self.turn_complete_tasks.lock().await.shutdown().await;
    }

    #[cfg(test)]
    pub(crate) async fn drain_turn_complete(&self) {
        self.turn_complete_tasks.lock().await.drain().await;
    }

    pub async fn fire_agent_end(&self, ctx: &HookContext) {
        for reg in &self.agent_end {
            if !ctx.active_extensions.contains(reg.owner) {
                continue;
            }
            let fut = AssertUnwindSafe(reg.hook.on_agent_end(ctx));
            if fut.catch_unwind().await.is_err() {
                log_hook_panic(reg.owner, "agent_end");
            }
        }
    }

    pub async fn fire_session_start(&self, ctx: &HookContext) {
        let id = ctx.session.lock().await.database().root_id().to_string();
        self.turn_complete_tasks.lock().await.start_session(&id);
        for reg in &self.session_start {
            if !ctx.active_extensions.contains(reg.owner) {
                continue;
            }
            let fut = AssertUnwindSafe(reg.hook.on_session_start(ctx));
            if fut.catch_unwind().await.is_err() {
                log_hook_panic(reg.owner, "session_start");
            }
        }
    }

    pub(crate) fn has_session_shutdown_hooks(&self) -> bool {
        !self.session_shutdown.is_empty()
    }

    pub async fn fire_session_shutdown(&self, ctx: &HookContext) {
        let id = ctx.session.lock().await.database().root_id().to_string();
        self.stop_session_turn_complete(&id).await;
        for reg in &self.session_shutdown {
            if !ctx.active_extensions.contains(reg.owner) {
                continue;
            }
            let fut = AssertUnwindSafe(reg.hook.on_session_shutdown(ctx));
            if fut.catch_unwind().await.is_err() {
                log_hook_panic(reg.owner, "session_shutdown");
            }
        }
    }

    /// Look up and invoke an extension command by name. Returns `None`
    /// if no extension registered this name OR if the owner extension is
    /// not in the calling context's active set (per-session enforcement).
    pub async fn try_dispatch_command(
        &self,
        name: &str,
        args: &str,
        ctx: &HookContext,
    ) -> Option<ExtensionCommandOutcome> {
        let reg = self.commands.get(name)?;
        if !ctx.active_extensions.contains(reg.owner) {
            return None;
        }
        Some(reg.handler.invoke(args, ctx).await)
    }

    // -----------------------------------------------------------------
    // install_all — instance-only lifecycle
    // -----------------------------------------------------------------

    /// Register every extension in `extensions` with the hub:
    ///
    /// 1. Collect manifests and run per-manifest validation.
    /// 2. For each extension whose declared scope set includes
    ///    `Scope::Global`, instantiate now (via `Extension::instantiate`)
    ///    and drain the instance's tools / commands / hook handlers
    ///    into the hub's runtime registries. Per-session and per-agent
    ///    extensions instantiate lazily at their lifecycle event
    ///    (`ensure_session_instances`, etc.) — they're only registered
    ///    here, not instantiated.
    ///
    /// Idempotent across calls: an extension already present in
    /// `global_instances` is skipped. Deduplicated within a call too —
    /// if two extensions in `extensions` share a manifest name, only
    /// the first is instantiated, so a name maps to exactly one Global
    /// instance and one set of drained hooks.
    ///
    /// Fail-open on instantiation: a Global `instantiate` that returns
    /// `Err` or panics is logged at warn level and skipped, and
    /// `install_all` still returns `Ok(())` — one broken extension must
    /// not stop the rest of the peer from booting. Either failure is
    /// also recorded in [`Self::install_failures`] so callers (e.g.
    /// `/extensions list`) can surface a degraded peer without reading
    /// logs — the non-MCP mirror of `McpRegistry::insert_failed`. The
    /// extension stays registered and, if it also declares a non-Global
    /// scope, still instantiates at that scope's lifecycle event.
    ///
    /// Without `peer_handles` set, the Global instantiation phase is a
    /// no-op (extensions are recorded but their tools/commands/hooks
    /// don't surface). The host wires `peer_handles` after constructing
    /// the hub but before opening any session.
    pub async fn install_all(&mut self, extensions: Vec<Arc<dyn Extension>>) -> anyhow::Result<()> {
        self.install(extensions, false).await
    }

    /// Register the same extension catalog, but instantiate only global command
    /// providers for a non-executing frontend. Tools, hooks and routine handlers
    /// belong to the executor; command registration keeps its normal validation
    /// and attribution. Runtime-only extensions remain discoverable by name.
    pub async fn install_commands(
        &mut self,
        extensions: Vec<Arc<dyn Extension>>,
    ) -> anyhow::Result<()> {
        self.install(extensions, true).await
    }

    async fn install(
        &mut self,
        extensions: Vec<Arc<dyn Extension>>,
        commands_only: bool,
    ) -> anyhow::Result<()> {
        let mut declarations = HashMap::new();
        for ext in &extensions {
            ext.manifest().validate()?;
            let name = ext.name();
            let declaration = RegisteredSettingFields::validate(ext.as_ref())
                .with_context(|| format!("invalid setting declaration for extension '{name}'"))?;
            // Repeated installs are supported, but one registered name cannot
            // mean two different setting contracts.
            if let Some(previous) = declarations
                .get(name)
                .or_else(|| self.setting_fields.get(name))
            {
                anyhow::ensure!(
                    *previous == declaration,
                    "conflicting setting declarations for extension '{name}'"
                );
            } else {
                declarations.insert(name, declaration);
            }
        }
        self.setting_fields.extend(declarations);
        self.extensions.extend(extensions.iter().cloned());

        let Some(peer) = self.peer_handles.clone() else {
            return Ok(());
        };

        // Collect Global-scope extensions that need instantiation:
        // not already in the cache from an earlier call, and only the
        // first occurrence of any name within this call. Run all
        // instantiations concurrently so N MCP servers start in
        // parallel — turns sum(servers) into max(server).
        let mut seen: HashSet<String> = HashSet::new();
        let to_instantiate: Vec<(String, Arc<dyn Extension>)> = extensions
            .iter()
            .filter_map(|ext| {
                if !ext.scopes().contains(&instance::Scope::Global) {
                    return None;
                }
                if commands_only && !ext.supported_hooks().contains(&HookKind::Command) {
                    return None;
                }
                let name = ext.manifest().name;
                if self.global_instances.contains_key(&name) || !seen.insert(name.clone()) {
                    return None;
                }
                Some((name, ext.clone()))
            })
            .collect();

        let futures: Vec<_> = to_instantiate
            .into_iter()
            .map(|(name, ext)| {
                let peer = peer.clone();
                async move {
                    let scope_ctx = instance::ScopeCtx::Global { peer: &peer };
                    let result = AssertUnwindSafe(ext.instantiate(scope_ctx))
                        .catch_unwind()
                        .await;
                    (name, result)
                }
            })
            .collect();

        let results = join_all(futures).await;

        for (name, result) in results {
            match result {
                Ok(Ok(inst)) => {
                    if commands_only {
                        for (command, handler) in inst.commands() {
                            self.register_command_attributed_arc(&name, command, handler);
                        }
                    } else {
                        self.drain_global_instance(&name, &inst);
                    }
                    self.install_failures.remove(&name);
                    self.global_instances.insert(name, inst);
                }
                Ok(Err(e)) => {
                    warn!(
                        extension = %name,
                        error = %e,
                        "Global instantiation failed; extension contributes no global tools/commands/hooks"
                    );
                    self.install_failures.insert(name, e.to_string());
                }
                Err(_) => {
                    warn!(
                        extension = %name,
                        "Global instantiation panicked; extension contributes no global tools/commands/hooks"
                    );
                    self.install_failures
                        .insert(name, "Global instantiation panicked".to_string());
                }
            }
        }

        Ok(())
    }

    /// Drain one Global instance's tools / commands / hook handlers
    /// into the legacy registries, so the existing `fire_*` paths and
    /// the [`crate::tool::ToolRegistry`] keep working unchanged.
    ///
    /// Called from [`Self::install_all`] right after a Global instance
    /// is built. Migrated extensions return real values here; legacy
    /// extensions (default `LegacyInstance`) return everything empty
    /// and the drain is a no-op for them.
    fn drain_global_instance(&mut self, owner: &str, inst: &Arc<dyn instance::ExtensionInstance>) {
        for tool in inst.tools() {
            self.register_tool_attributed(owner, tool);
        }
        for (name, handler) in inst.commands() {
            self.register_command_attributed_arc(owner, name, handler);
        }
        let owner_static = self.intern_name(owner);
        if inst.turn_complete_hook().is_some()
            && inst
                .manifest()
                .supported_hooks
                .contains(&HookKind::TurnComplete)
        {
            self.note_hook(owner_static, HookKind::TurnComplete);
        }
        if let Some(h) = inst.before_agent_start_hook() {
            self.hooks_by_extension
                .entry(owner_static)
                .or_default()
                .insert(HookKind::BeforeAgentStart);
            self.before_agent_start.push(RegisteredHook {
                owner: owner_static,
                hook: Box::new(hook_bridge::BeforeAgentStartAdapter::new(Box::new(h))),
            });
        }
        if let Some(h) = inst.tool_call_hook() {
            self.hooks_by_extension
                .entry(owner_static)
                .or_default()
                .insert(HookKind::ToolCall);
            self.tool_call.push(RegisteredHook {
                owner: owner_static,
                hook: Box::new(hook_bridge::ToolCallAdapter::new(Box::new(h))),
            });
        }
        if let Some(h) = inst.tool_result_hook() {
            self.hooks_by_extension
                .entry(owner_static)
                .or_default()
                .insert(HookKind::ToolResult);
            self.tool_result.push(RegisteredHook {
                owner: owner_static,
                hook: Box::new(hook_bridge::ToolResultAdapter::new(Box::new(h))),
            });
        }
        if let Some(h) = inst.agent_end_hook() {
            self.hooks_by_extension
                .entry(owner_static)
                .or_default()
                .insert(HookKind::AgentEnd);
            self.agent_end.push(RegisteredHook {
                owner: owner_static,
                hook: Box::new(hook_bridge::AgentEndAdapter::new(Box::new(h))),
            });
        }
        if let Some(h) = inst.session_start_hook() {
            self.hooks_by_extension
                .entry(owner_static)
                .or_default()
                .insert(HookKind::SessionStart);
            self.session_start.push(RegisteredHook {
                owner: owner_static,
                hook: Box::new(hook_bridge::SessionStartAdapter::new(Box::new(h))),
            });
        }
        if let Some(h) = inst.session_shutdown_hook() {
            self.hooks_by_extension
                .entry(owner_static)
                .or_default()
                .insert(HookKind::SessionShutdown);
            self.session_shutdown.push(RegisteredHook {
                owner: owner_static,
                hook: Box::new(hook_bridge::SessionShutdownAdapter::new(Box::new(h))),
            });
        }
        if let Some(h) = inst.routine_handler() {
            // dispatch_routine consults `installed[name].routine_handler`.
            self.installed
                .entry(owner.to_string())
                .or_insert_with(handler::InstalledExtension::empty)
                .routine_handler = Some(Box::new(h));
        }
    }

    /// Collect system prompt augmentations from all installed extensions
    /// that provide the PromptAugmentation cap.
    ///
    /// Iterates installed extensions, calls each PromptAugmentation provider,
    /// concatenates non-empty results with blank-line separators.
    /// Per-session extension filtering: if active_extensions is Some, only
    /// extensions in that set participate.
    pub async fn augment_system_prompt(
        &self,
        agent_name: &str,
        recent_message_text: &[String],
        available_tool_names: &[String],
        active_extensions: Option<&[String]>,
        session_db: Option<&Database>,
    ) -> String {
        let mut parts: Vec<String> = Vec::new();

        for inst in self.context_instances(agent_name, session_db).await {
            let name = inst.manifest().name.clone();
            if let Some(active) = active_extensions
                && !active.iter().any(|a| a == name.as_str())
            {
                continue;
            }
            if let Some(pa) = inst.prompt_augmentation()
                && let Ok(Some(text)) = pa
                    .augment_system_prompt(agent_name, recent_message_text, available_tool_names)
                    .await
                && !text.trim().is_empty()
            {
                parts.push(text);
            }
        }
        parts.join("\n\n")
    }

    /// Collect context tail augmentations from all per-session instances
    /// that publish a `ContextTail` endpoint.
    ///
    /// Mirrors [`Self::augment_system_prompt`] but fires at the end of
    /// context assembly — appended after the conversation messages.
    /// Per-session instances are lazily instantiated via
    /// [`Self::ensure_session_instances`]; per-session extension
    /// filtering applies (`active_extensions`).
    pub async fn context_tails(
        &self,
        agent_name: &str,
        recent_message_text: &[String],
        active_extensions: Option<&[String]>,
        session_db: Option<&Database>,
    ) -> String {
        let active = match active_extensions {
            Some(names) => names.iter().cloned().collect(),
            None => self
                .extension_names()
                .into_iter()
                .map(String::from)
                .collect(),
        };
        self.context_tails_for_call(
            &caps::ContextTailCall {
                agent_name,
                agent_identity: None,
                recent_message_text,
                session_db_id: session_db.map(|db| db.root_id().to_string()),
                request_id: None,
            },
            &active,
            session_db,
        )
        .await
    }

    /// Typed production invocation: current activation/agent opt-outs attenuate
    /// the turn, and an optional recall error/panic/timeout cannot erase selection.
    pub async fn context_tails_for_call(
        &self,
        call: &caps::ContextTailCall<'_>,
        turn_active: &HashSet<String>,
        db: Option<&Database>,
    ) -> String {
        let active = self
            .active_extensions_for_call(call.agent_name, db, turn_active)
            .await;
        let mut parts = Vec::new();
        for inst in self.context_instances(call.agent_name, db).await {
            if !active.contains(&inst.manifest().name)
                || !inst
                    .manifest()
                    .provides_capabilities
                    .contains(&caps::CapabilityKind::ContextTail)
            {
                continue;
            }
            if let Some(endpoint) = inst.context_tail() {
                let result = tokio::time::timeout(
                    projection::PROJECTOR_TIMEOUT,
                    AssertUnwindSafe(async { endpoint.context_tail(call).await }).catch_unwind(),
                )
                .await;
                match result {
                    Ok(Ok(Ok(Some(text)))) if !text.trim().is_empty() => parts.push(text),
                    Ok(Ok(Ok(_))) => {}
                    _ => {
                        warn!(extension = %inst.manifest().name, "Optional context tail failed; retaining required selection")
                    }
                }
            }
        }
        parts.join("\n\n")
    }

    /// Collect status segments from every live instance that publishes a
    /// [`caps::StatusSegment`] endpoint and materialize them into the
    /// session DB's `extension_outputs` store. Fires at the turn boundary
    /// (beside [`Self::context_tails`]); a frontend reads the store back
    /// to render the status strip.
    ///
    /// The hub is the sole writer — each extension's doc is built only
    /// from that extension's own returned segments, so a provider can
    /// neither forge nor clobber another's keys. Write-on-change keeps an
    /// unchanged turn from growing the session DAG.
    pub async fn refresh_status_outputs(&self, agent_name: &str, session_db: &Database) {
        // Global instances (e.g. `core`) plus the turn's lazily-ensured
        // agent/session instances; per-session/agent win on name collision.
        let instances = self.scoped_instances(agent_name, Some(session_db)).await;

        let mut outputs: BTreeMap<String, ExtensionOutput> = BTreeMap::new();
        for inst in instances.into_values() {
            // coding: status providers await inline on the turn-assembly
            // path (same contract as context_tails) — keep them cheap.
            if let Some(ss) = inst.status_segment()
                && let Ok(status) = ss.status_segments(agent_name).await
                && !status.is_empty()
            {
                outputs.insert(inst.manifest().name.clone(), ExtensionOutput { status });
            }
        }
        if let Err(e) = write_extension_outputs(session_db, &outputs).await {
            tracing::warn!(agent = %agent_name, "Failed to persist extension status outputs: {e}");
        }
    }
} // impl ExtensionHub

impl ExtensionHub {
    /// Intern a `String` extension name into a `&'static str`. Required
    /// for the legacy `RegisteredHook<...>::owner: &'static str` field
    /// the existing fire paths consult. Box-leaks once per unique name;
    /// safe under the chaz invariant that the hub lives for the whole
    /// process and extension names are bounded (<< 100).
    fn intern_name(&mut self, name: &str) -> &'static str {
        if let Some(existing) = self.name_intern.iter().find(|n| **n == name) {
            return existing;
        }
        let leaked: &'static str = Box::leak(name.to_string().into_boxed_str());
        self.name_intern.insert(leaked);
        leaked
    }

    /// Internal: register a tool against an explicit owner name. Used
    /// to drain the install_all pending queues, applying first-write-wins
    /// collision handling plus the reverse-index bookkeeping.
    fn register_tool_attributed(&mut self, owner: &str, tool: Arc<dyn Tool>) {
        let owner_static = self.intern_name(owner);
        let name = tool.descriptor().name;
        if self.tools.contains_key(&name) {
            warn!(
                tool = %name,
                extension = %owner_static,
                "Duplicate tool registration; keeping first registration"
            );
            return;
        }
        self.note_hook(owner_static, HookKind::Tool);
        self.tools_by_extension
            .entry(owner_static)
            .or_default()
            .insert(name.clone());
        self.tools.insert(
            name,
            RegisteredTool {
                owner: owner_static,
                tool,
            },
        );
    }

    /// Internal: register a slash command against an explicit owner,
    /// applying the first-write-wins + built-in-name reservation policy.
    /// Used by the [`ExtensionInstance`] drain path where commands
    /// arrive as `Arc<dyn ExtensionCommand>`.
    fn register_command_attributed_arc(
        &mut self,
        owner: &str,
        name: String,
        handler: Arc<dyn ExtensionCommand>,
    ) {
        let owner_static = self.intern_name(owner);
        if self.reserved_command_names.contains(&name) {
            warn!(
                command = %name,
                extension = %owner_static,
                "Extension command shadows a built-in; ignoring registration"
            );
            return;
        }
        if self.commands.contains_key(&name) {
            warn!(
                command = %name,
                extension = %owner_static,
                "Duplicate extension command registration; keeping first registration"
            );
            return;
        }
        self.note_hook(owner_static, HookKind::Command);
        self.commands_by_extension
            .entry(owner_static)
            .or_default()
            .insert(name.clone());
        self.commands.insert(
            name,
            RegisteredCommand {
                owner: owner_static,
                handler,
            },
        );
    }
}

/// Turn-scoped cap lookup that walks the live [`ExtensionInstance`]
/// set composed for the current turn. Built once per turn by
/// [`ExtensionHub::cap_resolver_for_turn`] and dropped after.
///
/// The instance set is already deduped by
/// [`ExtensionHub::instances_for_turn`] — session > agent > global
/// precedence is baked in (later wins for same-name extensions). For
/// caps with multiple providers the first instance reporting `Some`
/// from its endpoint wins; iteration order matches `HashMap`'s, which
/// is non-deterministic but irrelevant today since no two extensions
/// publish the same cap on the instance side. Once that stops being
/// true the resolver should grow explicit precedence — likely
/// last-installed-wins to match the `RoutineEngine` schedule rules.
///
/// This is the forward resolution surface for extension-to-extension
/// caps ([`caps::Messenger`] / [`caps::MemoryAccess`]) and the contract
/// [`instance::TurnCtx`] hands to endpoints. It has no production
/// consumer yet — context assembly resolves [`caps::PromptAugmentation`]
/// / [`caps::ContextTail`] by iterating instances directly (see
/// `context_instances`), and the memory/messenger caps are published
/// but not yet consumed. Kept (not deleted with the old `ExtensionCaps`
/// bundle) because it's the instance-based resolver the WASM host
/// boundary will bind against. `allow(dead_code)` until a consumer
/// wires it.
#[allow(dead_code)]
pub struct HubCapResolver {
    instances: Vec<Arc<dyn instance::ExtensionInstance>>,
}

impl HubCapResolver {
    fn snapshot(instances: Vec<Arc<dyn instance::ExtensionInstance>>) -> Self {
        Self { instances }
    }
}

impl instance::CapResolver for HubCapResolver {
    fn memory(&self) -> Option<Arc<dyn caps::MemoryAccess>> {
        self.instances.iter().find_map(|inst| inst.memory_access())
    }

    fn messenger(&self) -> Option<Arc<dyn caps::Messenger>> {
        self.instances.iter().find_map(|inst| inst.messenger())
    }

    fn context_tail(&self) -> Option<Arc<dyn caps::ContextTail>> {
        self.instances.iter().find_map(|inst| inst.context_tail())
    }

    fn prompt_augmentation(&self) -> Option<Arc<dyn caps::PromptAugmentation>> {
        self.instances
            .iter()
            .find_map(|inst| inst.prompt_augmentation())
    }

    fn extension_cap_by_id(
        &self,
        type_id: std::any::TypeId,
    ) -> Option<Arc<dyn std::any::Any + Send + Sync>> {
        self.instances
            .iter()
            .find_map(|inst| inst.extension_cap(type_id))
    }
}

#[cfg(test)]
mod test_doubles;
#[cfg(test)]
pub(crate) use test_doubles::counting_ext;

#[cfg(test)]
mod tests;
