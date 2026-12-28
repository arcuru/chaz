//! Extension lifecycle types: scope, instantiation context, and instance trait.
//!
//! Extensions are instantiable at a declared [`Scope`]. The host fires
//! lifecycle events (peer up / session opened / agent loaded), each
//! event constructs or makes available the instances for that scope.
//! The hub drains Global tools, commands, hooks, and routine handlers
//! at install time. Context assembly consults typed endpoints on live
//! instances, with scope and activation rules specific to each path.

use crate::extension::ExtensionCommand;
use crate::extension::caps::{
    ContextTail, MemoryAccess, Messenger, PromptAugmentation, StatusSegment,
};
use crate::extension::handler::{
    HookHandlerAgentEnd, HookHandlerBeforeAgentStart, HookHandlerSessionShutdown,
    HookHandlerSessionStart, HookHandlerToolCall, HookHandlerToolResult, RoutineHandler,
};
use crate::extension::manifest::ExtensionManifest;
use crate::extension::projection::ContextProjector;
use crate::tool::{Tool, ToolRegistry};
use eidetica::Database;
use std::collections::HashMap;
use std::sync::Arc;

/// Where an extension lives and how long an instance survives.
///
/// | Scope         | Instances per peer       | Lifetime              |
/// |---------------|--------------------------|-----------------------|
/// | `Global`      | 1                        | peer up → peer down   |
/// | `PerAgent`    | 1 per loaded agent       | agent loaded → unloaded |
/// | `PerSession`  | 1 per opened session     | session opened → closed |
///
/// State lives in the instance for as long as the scope is alive. State
/// that needs to persist across the scope (e.g. memory entries, settings)
/// keeps living in eidetica DBs — the instance is a runtime view, not a
/// store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope {
    Global,
    PerAgent,
    PerSession,
}

/// Handles every instance can reach for at instantiate time. The set
/// every extension uses on startup today (registry, hosted indices,
/// embedder, secrets) — bundled here so a single `ScopeCtx` carries
/// everything regardless of scope.
///
/// This is the moral equivalent of pi's `ExtensionContext`: the
/// peer-level bag that an extension closes over on construction.
pub struct PeerHandles {
    pub registry: Arc<crate::session::SessionRegistry>,
    pub agent_index: crate::hosted_index::HostedIndex,
    pub memory_bank_index: crate::hosted_index::HostedIndex,
    pub skill_bank_index: crate::hosted_index::HostedIndex,
    pub embedder: Option<Arc<dyn crate::embedding::Embedder>>,
    pub secrets: Option<Arc<crate::security::SecretStore>>,
    /// Replaceable server slot. Cleared during teardown before a service
    /// reconnect installs a fresh application runtime.
    pub server_slot: crate::instance::ServerSlot,
    /// Per-process directory of started MCP servers. Populated by
    /// [`crate::extensions::mcp::McpExtension::instantiate`] at
    /// install time and exposed to readers (TUI Peer→MCP settings)
    /// via [`crate::server::Server::mcp_registry`]. Shared `Arc` —
    /// one registry instance is wired into both the peer handles and
    /// the running `Server`.
    pub mcp_registry: Arc<crate::mcp::McpRegistry>,
    /// Operator-configured `agent_state` allowlist, keyed by extension
    /// name. Mirrors the field on the hub — instances that build a
    /// `ScopedAgentStateAdmin` apply this map themselves rather than
    /// using the hub's agent-state accessor.
    pub agent_state_allowlist: HashMap<String, Vec<String>>,
    /// Shared `ToolRegistry` used by extensions (e.g., MCP) that register
    /// tools asynchronously after the critical-path build is complete.
    /// Thread-safe via internal `RwLock`.
    pub tool_registry: Arc<ToolRegistry>,
}

/// Context handed to [`crate::extension::Extension::instantiate`]. The
/// variant matches the scope being instantiated and gives the
/// instance scope-specific borrows it needs (the agent name for
/// `PerAgent`, the session DB for `PerSession`).
///
/// All variants carry [`PeerHandles`] — even `PerSession` instances
/// often need the registry or hosted index, and copying handles per
/// variant adds noise without value.
pub enum ScopeCtx<'a> {
    Global {
        peer: &'a PeerHandles,
    },
    Agent {
        peer: &'a PeerHandles,
        agent_name: &'a str,
        agent_db: &'a Database,
    },
    Session {
        peer: &'a PeerHandles,
        session_db_id: &'a str,
        session_db: &'a Database,
    },
}

impl ScopeCtx<'_> {
    pub fn scope(&self) -> Scope {
        match self {
            Self::Global { .. } => Scope::Global,
            Self::Agent { .. } => Scope::PerAgent,
            Self::Session { .. } => Scope::PerSession,
        }
    }

    pub fn peer(&self) -> &PeerHandles {
        match self {
            Self::Global { peer } => peer,
            Self::Agent { peer, .. } => peer,
            Self::Session { peer, .. } => peer,
        }
    }
}

/// What an instantiated extension exposes back to the host. Each
/// optional endpoint corresponds to one cap or hook moment; an instance
/// overrides only the endpoints it actually provides.
///
/// The defaults are deliberately empty so an extension that contributes
/// nothing at a given scope can return a no-op instance from
/// `instantiate` (see [`LegacyInstance`]).
pub trait ExtensionInstance: Send + Sync + 'static {
    fn manifest(&self) -> &ExtensionManifest;

    // ── Lifecycle ──────────────────────────────────────────────────

    /// Called before the host drops this instance. Async so flush /
    /// teardown can complete. Default: no-op.
    fn shutdown(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }

    // ── Per-turn endpoints (formerly caps) ─────────────────────────

    fn prompt_augmentation(&self) -> Option<Arc<dyn PromptAugmentation>> {
        None
    }
    fn context_tail(&self) -> Option<Arc<dyn ContextTail>> {
        None
    }
    fn status_segment(&self) -> Option<Arc<dyn StatusSegment>> {
        None
    }

    /// Per-model-call context projection. Invoked only when the manifest
    /// provides [`crate::extension::caps::CapabilityKind::ContextProjection`],
    /// the operator granted this extension in `context_projection`, and the
    /// extension is active for the session and agent at that call.
    fn context_projector(&self) -> Option<Arc<dyn ContextProjector>> {
        None
    }

    /// Intentional durable text/state, committed by the scoped host before assembly.
    /// Requires a current operator `durable_context` grant and activation.
    fn durable_context_contributor(
        &self,
    ) -> Option<Arc<dyn super::durable_context::DurableContextContributor>> {
        None
    }

    fn context_strategy(&self) -> Option<Arc<dyn super::context_strategy::ContextStrategy>> {
        None
    }

    /// Memory service endpoint; no runtime dispatch path calls it.
    fn memory_access(&self) -> Option<Arc<dyn MemoryAccess>> {
        None
    }

    /// Messaging service endpoint; bridge routing does not use it.
    fn messenger(&self) -> Option<Arc<dyn Messenger>> {
        None
    }

    // ── Tools + commands ───────────────────────────────────────────
    //
    // The host drains these at instance construction time. For Global
    // instances that's the tail of `install_all` (so tools flow into
    // the runtime ToolRegistry and commands into the hub's command
    // map). Per-session/per-agent tool & command scopes will land
    // alongside the dispatch-time scoping work — today, only Global
    // instances may publish tools/commands.

    /// Tools this instance publishes. Drained once after instantiation.
    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        Vec::new()
    }

    /// Slash commands as `(name, handler)`. Drained once after
    /// instantiation; collisions follow the hub's first-write-wins
    /// policy (built-in reservations win over extension registrations).
    fn commands(&self) -> Vec<(String, Arc<dyn ExtensionCommand>)> {
        Vec::new()
    }

    // ── Hook endpoints ─────────────────────────────────────────────
    //
    // Each endpoint publishes the per-kind handler trait from
    // [`crate::extension::handler`] as an `Arc` so the instance can
    // keep ownership and the host clones the handle into its fire
    // path.
    //
    // For Global instances the hub drains the returned handles at
    // install_all into its owner-tagged, per-kind vectors, which the
    // `fire_*` paths iterate directly.

    fn before_agent_start_hook(&self) -> Option<Arc<dyn HookHandlerBeforeAgentStart>> {
        None
    }
    fn tool_call_hook(&self) -> Option<Arc<dyn HookHandlerToolCall>> {
        None
    }
    fn tool_result_hook(&self) -> Option<Arc<dyn HookHandlerToolResult>> {
        None
    }
    fn agent_end_hook(&self) -> Option<Arc<dyn HookHandlerAgentEnd>> {
        None
    }
    fn turn_complete_hook(&self) -> Option<Arc<dyn super::turn::TurnComplete>> {
        None
    }
    fn session_start_hook(&self) -> Option<Arc<dyn HookHandlerSessionStart>> {
        None
    }
    fn session_shutdown_hook(&self) -> Option<Arc<dyn HookHandlerSessionShutdown>> {
        None
    }

    /// Routine engine dispatch endpoint. Returned handles flow into
    /// `installed[name].routine_handler`, where `ExtensionHub::
    /// dispatch_routine` looks them up. Only Global instances are
    /// drained for routine handlers — per-session/per-agent routine
    /// fires aren't supported yet.
    fn routine_handler(&self) -> Option<Arc<dyn RoutineHandler>> {
        None
    }
}

/// Boxed-future return type for [`crate::extension::Extension::instantiate`].
/// Aliased so the trait signature reads cleanly instead of leaking the
/// full `Pin<Box<dyn Future<...>>>` shape.
pub type InstantiateFuture<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = anyhow::Result<Arc<dyn ExtensionInstance>>> + Send + 'a>,
>;

/// No-op instance returned by the default `Extension::instantiate`.
/// An extension that contributes nothing at a scope (or a test
/// fixture that only needs to be registered) gets this — it satisfies
/// the trait surface with every endpoint defaulting to empty.
pub(crate) struct LegacyInstance {
    manifest: ExtensionManifest,
}

impl LegacyInstance {
    pub(crate) fn new(manifest: ExtensionManifest) -> Self {
        Self { manifest }
    }
}

impl ExtensionInstance for LegacyInstance {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }
}
