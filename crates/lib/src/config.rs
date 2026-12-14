use crate::tool::PresentationMode;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Configuration for the chaz bot
#[derive(Debug, Deserialize, Clone, Default)]
pub struct Config {
    /// Allow list of which accounts a transport bridge responds to. Read by
    /// the standalone bridge binaries as the global fallback when a login
    /// declares no per-login `allow_list`.
    pub allow_list: Option<String>,
    /// Per-account message limit while a bridge is running.
    pub message_limit: Option<u64>,
    /// Room size limit a bridge will respond in (global fallback).
    pub room_size_limit: Option<usize>,
    /// Set the state directory for chaz
    pub state_dir: Option<String>,
    /// Peer-local writable operator agent folders. Executables default this
    /// to the user's Chaz config area; library callers must inject a root.
    pub agent_config_dir: Option<String>,
    /// Connection and login settings for this process's Eidetica instance.
    /// Startup callers opt into the shared connector explicitly; legacy
    /// callers continue to use `state_dir` until their migration slice.
    pub eidetica: Option<EideticaConfig>,
    /// Whether this process may execute agents or acts only as a client.
    pub execution: Option<ExecutionRole>,
    /// Model to use for summarizing chats
    pub chat_summary_model: Option<String>,
    /// Backend configuration
    pub backends: Option<Vec<Backend>>,
    /// Legacy agent definitions. Agents live only in their hosted Agent DBs;
    /// a non-empty block refuses startup with migration guidance
    /// ([`reject_legacy_agents`]) instead of being silently ignored.
    pub agents: Option<Vec<AgentConfig>>,
    /// Names of agents auto-attached to every freshly-created session, in
    /// order. Names resolve against this peer's hosted Agent DBs; a name with
    /// no hosted agent is skipped with a startup warning. Absent or empty
    /// falls back to attaching the first hosted agent by name. The first entry effectively becomes the
    /// routing host — when an incoming message has no `@mention` and no
    /// explicit `host_agent_db_id`, resolution picks the first authorized
    /// agent on the session, which is whichever appears first here.
    pub default_agents: Option<Vec<String>>,
    /// Named alternatives to `default_agents`, selectable when a session is
    /// created (`/new <group>`). Each value is an ordered list of agent
    /// names with the same semantics as `default_agents` — names resolve
    /// against hosted Agent DBs, and the first entry effectively
    /// becomes the routing host. A group named in `/new` replaces
    /// `default_agents` for that session; it is not merged with it.
    pub agent_groups: Option<HashMap<String, Vec<String>>>,
    /// Security settings
    pub security: Option<SecurityConfig>,
    /// Tool-approval settings. Shared with the bridge binaries, which read the
    /// same block out of the same file.
    pub approvals: Option<crate::bridge::ApprovalsConfig>,
    /// One independently pinned Matrix history binding for an explicitly
    /// provisioned direct root. Never inferred from a session or login.
    pub matrix_history: Option<crate::session::fixed_call::Binding>,
    pub matrix_image: Option<crate::bridge::matrix_image::MatrixImageConfig>,
    /// Scheduled tasks
    pub schedules: Option<Vec<ScheduleConfig>>,
    /// MCP (Model Context Protocol) subprocess servers
    pub mcp_servers: Option<Vec<McpServerConfig>>,
    /// Named tool profiles controlling how tool definitions are presented to the LLM
    pub tool_profiles: Option<HashMap<String, ToolProfileConfig>>,
    /// Directory to scan for MCP server manifest files (.yaml/.json).
    /// Each file should contain a single McpServerConfig object.
    /// Merged with inline `mcp_servers` entries; name collisions are logged and skipped.
    pub mcp_server_dir: Option<String>,
    /// Context window management settings
    pub context: Option<ContextConfig>,
    /// Web search tool configuration. If omitted, web search defaults to
    /// DuckDuckGo HTML scraping (no API key required).
    pub web_search: Option<WebSearchConfig>,
    /// Optional address:port for the eidetica sync HTTP server to bind to.
    /// When omitted (default), sync uses iroh P2P transport only (stable
    /// peer identity, no address management needed). Set to e.g.
    /// `0.0.0.0:8765` to also listen on HTTP, which allows remote peers
    /// to reach you via that address even without iroh connectivity.
    pub sync_listen: Option<String>,
    /// Embedding backend used to populate `embeddings:<model-id>` subtrees
    /// alongside memory writes. Omit to run lexical-only recall.
    pub embedding: Option<EmbeddingConfig>,
    /// Print-mode configuration (single-shot `-p` / `--print` mode)
    pub cli: Option<CliConfig>,
    /// Per-extension agent allowlists for the `AgentStateAdmin` cap.
    /// Each entry maps an extension name (e.g. `"schedule"`) to the
    /// list of agent display names that extension's tools may access.
    /// An absent entry means unrestricted (all hosted agents visible).
    /// An empty entry (`[]`) means the cap is effectively denied.
    #[serde(default)]
    pub agent_state_allowlist: HashMap<String, Vec<String>>,
    /// Operator grants for per-model-call context projection. Only listed
    /// extensions may reshape model requests, with the authority each entry
    /// names. Empty (the default) leaves every request untouched.
    #[serde(default)]
    pub context_projection: Vec<crate::extension::projection::ContextProjectionGrant>,
    /// Required context selection provider, defaulting to the built-in baseline.
    #[serde(default)]
    pub context_strategy: crate::extension::context_strategy::ContextStrategyGrant,
    /// Intentional durable context/state grants; empty by default.
    #[serde(default)]
    pub durable_context: Vec<crate::extension::durable_context::DurableContextGrant>,
    /// Multi-agent chat-room tuning. Omit to use built-in defaults.
    pub multi_agent: Option<MultiAgentConfig>,
    /// Runtime-ownership mode for this peer: who claims the right to *run*
    /// the agent (fire the `session_start` hook, drive the routine engine,
    /// publish extension status) for a session, as opposed to merely
    /// transporting its I/O. See [`RuntimeMode`]. Omit to default to
    /// [`RuntimeMode::Auto`]. A standalone transport bridge effectively runs
    /// as [`RuntimeMode::Never`] (it owns no runtime; the daemon does).
    pub runtime: Option<RuntimeMode>,
}

/// The process's authority to run agent and routine work.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ExecutionRole {
    /// Install and run agent execution and autonomous routines.
    Executor,
    /// Observe and mutate application state without executing agents.
    Client,
}

/// Eidetica connection settings shared by every Chaz executable.
#[derive(Deserialize, Clone)]
pub struct EideticaConfig {
    /// Native Eidetica connection URL (`sqlite:`, `postgres:`, `memory:`, or
    /// `unix:`). Eidetica validates the scheme and compiled feature support.
    /// Debug redacts password-bearing userinfo and `user`, `password`, and
    /// `sslpassword` query values without changing the connection string.
    pub connection: String,
    /// Existing Eidetica user to log in as. Connecting never provisions it.
    pub login: EideticaLoginConfig,
    /// Direct-owner sync setup. Service clients must omit this block because
    /// the daemon owns transports, peers, and bootstrap.
    pub sync: Option<EideticaSyncConfig>,
}

impl std::fmt::Debug for EideticaConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EideticaConfig")
            .field("connection", &redact_connection_url(&self.connection))
            .field("login", &self.login)
            .field("sync", &self.sync)
            .finish()
    }
}

fn redact_connection_url(connection: &str) -> String {
    let Some((scheme, rest)) = connection.split_once("://") else {
        return connection.to_string();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, suffix) = rest.split_at(authority_end);
    // The last authority `@` handles raw password `@` without treating path,
    // query, or fragment characters as userinfo delimiters.
    let redacted = match authority.rsplit_once('@') {
        Some((userinfo, endpoint)) if userinfo.contains(':') => {
            format!("{scheme}://<redacted>@{endpoint}{suffix}")
        }
        _ => connection.to_string(),
    };
    // Inspect only the query, not the fragment, and preserve non-credential
    // parameters verbatim. SQLx decodes query keys before matching them.
    let fragment_start = redacted.find('#').unwrap_or(redacted.len());
    let (before_fragment, fragment) = redacted.split_at(fragment_start);
    let Some((base, query)) = before_fragment.split_once('?') else {
        return redacted;
    };
    let query = query
        .split('&')
        .map(|parameter| {
            let credential = url::form_urlencoded::parse(parameter.as_bytes())
                .any(|(key, _)| matches!(key.as_ref(), "password" | "sslpassword" | "user"));
            if credential {
                let key = parameter.split_once('=').map_or(parameter, |(key, _)| key);
                format!("{key}=<redacted>")
            } else {
                parameter.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("&");
    format!("{base}?{query}{fragment}")
}

/// Login credentials for an existing Eidetica user.
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct EideticaLoginConfig {
    pub username: String,
    /// Non-empty native password, required by the connector. Secret-reference
    /// infrastructure is deliberately outside this connector slice.
    pub password: Option<String>,
}

impl std::fmt::Debug for EideticaLoginConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EideticaLoginConfig")
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Native sync concepts configured on an embedded Eidetica owner.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct EideticaSyncConfig {
    /// Register the persisted native Iroh transport.
    #[serde(default)]
    pub iroh: bool,
    /// Register an HTTP transport listening on this address.
    pub http_listen: Option<String>,
    /// Native Eidetica database tickets to reconcile at startup.
    #[serde(default)]
    pub tickets: Vec<String>,
}

/// Who claims the right to *run* the agent for a session.
///
/// `register_session` splits into transport (`watch_session`, any client) and
/// runtime (`claim_runtime`, single owner). This knob picks how a client
/// acquires the runtime claim — the in-process analogue of a lease acquire
/// mode (Track D swaps the local guard for a real eidetica lease without
/// changing these semantics).
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeMode {
    /// Claim-or-error: take runtime ownership on connect; error if another
    /// owner already holds it. For a client that *must* be the runtime.
    Always,
    /// Claim-if-free: take ownership when the session is unclaimed; skip
    /// gracefully if already owned. The default for frontends (TUI/CLI) and
    /// the agent-running daemon.
    #[default]
    Auto,
    /// Never claim: pure transport. The mode for bridges (Matrix, Discord) —
    /// they expose the session and let the daemon run it.
    Never,
}

/// One login on some transport, owned by exactly one agent (`login → agent`
/// is a function); an agent may own several logins (one per transport), but no
/// login is ever shared. Declared in a standalone bridge binary's own config
/// (`chaz-matrix-bridge`'s `logins:` list) and discriminated by `type`, the
/// same way `backends:` and `web_search.backends:` are — so adding a transport
/// is a new [`TransportConfig`] variant + bridge impl, never a config schema
/// change. Lives in chaz-core because the bridge config reuses it verbatim.
#[derive(Debug, Deserialize, Clone)]
pub struct LoginConfig {
    /// Stable id for this login — the `login_id` routing dimension and the
    /// per-login state-dir name. Defaults to a transport-specific value
    /// (the MXID for Matrix) when unset; keep it stable across restarts.
    pub id: Option<String>,
    /// Explicit override for this login's transport-client state directory.
    /// When unset, the spawn loop derives `{base}/{transport}/{login_id}`.
    pub state_dir: Option<String>,
    /// Transport-specific connection config, tagged by `type:`.
    #[serde(flatten)]
    pub transport: TransportConfig,
}

/// Transport-specific connection config for a [`LoginConfig`], selected by
/// the `type:` field. Matrix is the only transport implemented today;
/// Discord / email / Slack / etc. land as additional variants.
#[derive(Debug, Deserialize, Clone)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum TransportConfig {
    Matrix(MatrixLogin),
}

/// Matrix-transport credentials + per-login overrides.
///
/// `Debug` is hand-written to redact `password` — deriving it would let any
/// `{:?}` of a containing config (`LoginConfig`, `Config`) print the secret.
#[derive(Deserialize, Clone)]
pub struct MatrixLogin {
    /// Matrix homeserver URL.
    pub homeserver_url: String,
    /// Matrix username / MXID to log in as.
    pub username: String,
    /// Password. Prompted on the command line when omitted.
    pub password: Option<String>,
    /// Per-login allow list. Falls back to the top-level `allow_list`.
    pub allow_list: Option<String>,
    /// Per-login room size limit. Falls back to top-level `room_size_limit`.
    pub room_size_limit: Option<usize>,
    /// Exact MXID allowed to manage this login's personal Matrix workspace
    /// (`!chaz workspace …` / `!chaz chat …`). Unset disables the workspace
    /// commands. Being on `allow_list` alone never grants management.
    #[serde(default)]
    pub workspace_manager: Option<String>,
}

impl std::fmt::Debug for MatrixLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MatrixLogin")
            .field("homeserver_url", &self.homeserver_url)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("allow_list", &self.allow_list)
            .field("room_size_limit", &self.room_size_limit)
            .field("workspace_manager", &self.workspace_manager)
            .finish()
    }
}

impl LoginConfig {
    /// The transport tag used in `(transport, login_id, channel)` keys.
    pub fn transport_kind(&self) -> &'static str {
        match self.transport {
            TransportConfig::Matrix(_) => "matrix",
        }
    }

    /// Stable identifier for this login: explicit `id`, else a
    /// transport-specific default (the MXID for Matrix).
    pub fn login_id(&self) -> &str {
        self.id.as_deref().unwrap_or_else(|| match &self.transport {
            TransportConfig::Matrix(m) => &m.username,
        })
    }

    /// The secret credential for this login, if any (the Matrix password,
    /// etc.). Seeded into the owning agent's encrypted login-secrets store;
    /// never persisted in the clear. May still be a `${VAR}` reference at this
    /// point — resolve via [`SecretStore::resolve_env`](crate::security::SecretStore::resolve_env)
    /// before storing.
    pub fn secret(&self) -> Option<&str> {
        match &self.transport {
            TransportConfig::Matrix(m) => m.password.as_deref(),
        }
    }
}

/// Tuning for multi-agent chat-room sessions (see
/// `docs/src/design/autonomous_agents.md`).
#[derive(Debug, Deserialize, Clone)]
pub struct MultiAgentConfig {
    /// Maximum length of an agent→agent "burst" — the run of
    /// consecutive agent-authored messages since the last human message
    /// or `Directive`. Once the trailing burst reaches this, further
    /// mention-chained agent wakes are suppressed until a human (or a
    /// schedule) speaks again. This is the runaway backstop. Default 6.
    #[serde(default = "default_burst_budget")]
    pub burst_budget: usize,
}

pub(crate) fn default_burst_budget() -> usize {
    6
}

/// CLI-specific configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CliConfig {
    /// Tools to auto-approve in CLI mode (no interactive approval possible).
    /// Default: shell, write_file
    #[serde(default = "default_cli_auto_approved")]
    pub auto_approved_tools: Vec<String>,
}

pub fn default_cli_auto_approved() -> Vec<String> {
    vec!["shell".into(), "write_file".into()]
}

/// Configuration for the embedding backend that powers semantic recall.
///
/// Example:
/// ```yaml
/// embedding:
///   backend: openai
///   model: text-embedding-3-small
///   api_base: https://api.openai.com/v1
///   api_key: "${OPENAI_API_KEY}"
/// ```
///
/// Each memory write embeds `key + " " + value` and stores the vector
/// under `embeddings:<provider>/<model>` on the same DB, syncing with
/// the memory data. Multiple model subtrees coexist — switching models
/// later just leaves the old subtree dormant until reindexed.
/// `Debug` is hand-written to redact `api_key`; it holds a plaintext key
/// between config load and the startup extraction that clears it.
#[derive(Deserialize, Clone)]
pub struct EmbeddingConfig {
    /// Provider kind. Currently only `openai` (any OpenAI-compatible
    /// `/v1/embeddings` endpoint).
    #[serde(default)]
    pub backend: EmbeddingBackend,
    /// Model name as the API expects (e.g. `text-embedding-3-small`).
    pub model: String,
    /// Tag used to namespace this model in the subtree name —
    /// `embeddings:<provider>/<model>`. Defaults to `openai`.
    pub provider: Option<String>,
    /// Optional override for the `/v1` base URL.
    pub api_base: Option<String>,
    /// Raw API key from config (extracted into SecretStore at startup,
    /// then cleared). Supports `${VAR}` env references.
    pub api_key: Option<String>,
    /// Opaque reference into SecretStore (set after api_key is extracted).
    #[serde(skip)]
    pub api_key_ref: Option<String>,
}

impl std::fmt::Debug for EmbeddingConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbeddingConfig")
            .field("backend", &self.backend)
            .field("model", &self.model)
            .field("provider", &self.provider)
            .field("api_base", &self.api_base)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("api_key_ref", &self.api_key_ref)
            .finish()
    }
}

#[derive(Debug, Deserialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum EmbeddingBackend {
    #[default]
    OpenAI,
}

impl EmbeddingConfig {
    pub fn secret_key(&self) -> String {
        format!("embedding:{}/{}", self.provider_or_default(), self.model)
    }

    pub fn provider_or_default(&self) -> String {
        self.provider.clone().unwrap_or_else(|| match self.backend {
            EmbeddingBackend::OpenAI => "openai".to_string(),
        })
    }
}

/// Configuration for the `web_search` tool. Holds an ordered list of
/// backends; the tool tries them in order and falls through to the next on
/// any error. The last entry is the final answer.
///
/// Example:
/// ```yaml
/// web_search:
///   backends:
///     - type: tavily
///       api_key: "${TAVILY_API_KEY}"
///     - type: duckduckgo
/// ```
///
/// Omit the whole section to use the keyless DuckDuckGo fallback alone.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct WebSearchConfig {
    /// Ordered preference list. Empty or missing → `[duckduckgo]`.
    #[serde(default)]
    pub backends: Vec<WebSearchBackendEntry>,
}

/// One entry in `web_search.backends`. The required `type` selects the
/// provider; `api_key` / `url` are keyed by the provider's needs (Kagi/
/// Tavily/Brave/Serper need `api_key`; SearxNG needs `url`; DuckDuckGo
/// needs neither).
/// `Debug` is hand-written to redact `api_key`; it holds a plaintext key
/// between config load and the startup extraction that clears it.
#[derive(Deserialize, Clone)]
pub struct WebSearchBackendEntry {
    #[serde(rename = "type")]
    pub kind: WebSearchBackendKind,
    /// Raw API key from config (extracted into SecretStore at startup, then cleared).
    /// Supports `${VAR}`/`$VAR` env references.
    pub api_key: Option<String>,
    /// Opaque reference ID into SecretStore (set after api_key is extracted).
    #[serde(skip)]
    pub api_key_ref: Option<String>,
    /// Base URL for self-hosted backends (SearxNG). Ignored for other kinds.
    pub url: Option<String>,
}

impl std::fmt::Debug for WebSearchBackendEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebSearchBackendEntry")
            .field("kind", &self.kind)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("api_key_ref", &self.api_key_ref)
            .field("url", &self.url)
            .finish()
    }
}

#[derive(Debug, Deserialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum WebSearchBackendKind {
    Kagi,
    Tavily,
    Brave,
    Serper,
    /// SearxNG instance — self-hosted or public. Requires `url:` on the entry.
    #[serde(alias = "searx")]
    Searxng,
    #[default]
    DuckDuckGo,
}

/// Configuration for an agent.
///
/// An **Agent** is a first-class entity (Chaz, Scout) — it has keys,
/// persistent identity, sessions, schedules, memory bank attachments,
/// and a list of Worker templates it can invoke. Workers are configured
/// one-shot LLM calls; they have no identity of their own and are
/// declared per-Agent in [`AgentConfig::workers`].
///
/// Part of the four-tier Peer / Agent / Worker / Resource model.
#[derive(Debug, Deserialize, Clone)]
pub struct AgentConfig {
    /// Name of the agent
    pub name: String,
    /// System prompt string. The resolved text that becomes the LLM's
    /// system message. When combined with system_prompt_files, the
    /// files are concatenated first, then this string's content appended.
    pub system_prompt: Option<String>,
    /// Paths to files whose content is concatenated into the system prompt.
    pub system_prompt_files: Option<Vec<String>>,
    /// Default model for this agent
    pub model: Option<String>,
    /// List of tool names this agent is allowed to use (None = all tools)
    pub tools: Option<Vec<String>>,
    /// Worker templates this Agent can invoke via `spawn_worker`. Lookup
    /// is per-Agent — Chaz's `researcher` is distinct from Scout's
    /// `researcher`. A Worker is a configured one-shot LLM call with no
    /// identity of its own; entries it writes are signed by this Agent's key.
    pub workers: Option<Vec<WorkerConfig>>,
    /// Maximum nested spawn depth (default: 10). Does not
    /// bound the ReAct loop, which runs until the model stops calling tools.
    pub max_spawn_depth: Option<u32>,
    /// Whether this agent can run without user input (scheduled/schedule)
    #[serde(default)]
    pub autonomous: bool,
    /// Named override bundles for spawn-time configuration
    pub presets: Option<HashMap<String, AgentPreset>>,
    /// Tool profile name (references a key in top-level tool_profiles)
    pub tool_profile: Option<String>,
    /// Override context token limit for this agent
    pub max_context_tokens: Option<usize>,
    /// Agent-wide capability ceiling. Attenuates *every* tool call this
    /// agent makes, regardless of which tool reaches the resource — the
    /// chokepoint for "this agent has no network" / "no fs-write" profiles.
    /// Intersected with the config grants and any per-tool override
    /// (most-restrictive-wins; see `Grants::attenuate`). Absent = no ceiling.
    pub capabilities: Option<crate::grants::Grants>,
    /// Per-tool grant overrides for this agent. Attenuate
    /// `security.tool_policies.<tool>.grants` and the agent-wide
    /// `capabilities` — each layer can only subtract authority, never widen
    /// it (most-restrictive-wins; see `Grants::attenuate`).
    pub grants: Option<HashMap<String, crate::grants::Grants>>,
    /// Memory banks to auto-attach at agent bootstrap. Each name must
    /// match a bank created via `/memory new` or listed in the hosted
    /// index. Missing banks are logged at warn and skipped — a typo in
    /// config doesn't fail startup.
    pub default_memory_banks: Option<Vec<String>>,
    /// Skill banks to auto-attach at agent bootstrap. Mirrors
    /// `default_memory_banks` — missing banks are logged at warn and
    /// skipped, auto-created on first reference if appropriate.
    pub default_skill_banks: Option<Vec<String>>,
}

/// Configuration for a Worker template under an Agent.
///
/// A **Worker** is a configured one-shot LLM call — a tool, from the
/// perspective of the Agent that invokes it. Workers have no identity,
/// no keys, and no persistent state of their own; entries written
/// during a Worker invocation are signed by the parent Agent's key.
///
/// Workers are declared per-Agent under [`AgentConfig::workers`]. Lookup
/// is scoped to the calling Agent — there is no global Worker registry.
/// To invoke a Worker, the calling Agent uses the `spawn_worker` tool
/// with the Worker's `name`.
///
/// All optional override fields fall back to the parent Agent's defaults
/// when unset. `tools`, when set, must be a subset of the parent Agent's
/// tool list (intersection enforced at spawn time).
#[derive(Debug, Deserialize, Clone)]
pub struct WorkerConfig {
    /// Name of the Worker template. Unique within the parent Agent's
    /// `workers:` list. This is the name used as `spawn_worker(name=…)`.
    pub name: String,
    /// System prompt string for this Worker's one-shot invocation.
    pub system_prompt: Option<String>,
    /// Paths to files whose content is concatenated into the system prompt.
    pub system_prompt_files: Option<Vec<String>>,
    /// Override the model for this Worker. Falls back to the parent
    /// Agent's `model` when unset.
    pub model: Option<String>,
    /// Tool names this Worker may use. Narrows the parent Agent's tool
    /// list (intersection). May include other Workers; recursion is
    /// bounded by the spawn-depth ceiling.
    pub tools: Option<Vec<String>>,
    /// Maximum nested spawn depth for this Worker's child session.
    /// Does not bound the Worker's ReAct loop.
    pub max_spawn_depth: Option<u32>,
    /// Named override bundles selectable at spawn time via the `preset`
    /// argument of `spawn_worker`.
    pub presets: Option<HashMap<String, AgentPreset>>,
}

/// A named bundle of overrides that can be selected at spawn time.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct AgentPreset {
    /// Override the model
    pub model: Option<String>,
    /// Override the maximum nested spawn depth
    pub max_spawn_depth: Option<u32>,
    /// Restrict tools (must be subset of agent definition's tools)
    pub tools: Option<Vec<String>>,
    /// Appended to the base system prompt
    pub role_suffix: Option<String>,
    /// Tool profile override (references a key in top-level tool_profiles)
    pub tool_profile: Option<String>,
}

/// Configuration info for a backend
///
/// `Debug` is hand-written to redact `api_key`; it holds a plaintext key
/// between config load and the startup extraction that clears it.
#[derive(Deserialize, Clone)]
pub struct Backend {
    /// Provider family, used for catalog discovery and the default request API.
    #[serde(rename = "type")]
    #[allow(dead_code)]
    pub backend_type: BackendType,
    /// Default request API. Omit to retain this backend type's existing API.
    pub api: Option<ModelApi>,
    /// The base URL for the API
    pub api_base: Option<String>,
    /// The API key from config (extracted into SecretStore at startup, then cleared).
    /// Supports env var references: `"${VAR_NAME}"` or `"$VAR_NAME"`.
    pub api_key: Option<String>,
    /// Opaque reference ID into SecretStore (set after api_key is extracted)
    #[serde(skip)]
    pub api_key_ref: Option<String>,
    /// Available models for this backend
    pub models: Option<Vec<Model>>,
    /// Name of this backend
    pub name: Option<String>,
    /// Set the config directory
    #[allow(dead_code)]
    pub config_dir: Option<String>,
    /// Timeout for LLM requests in seconds (default: 120)
    pub request_timeout: Option<u64>,
    /// Maximum retry attempts for transient LLM errors (default: 3)
    pub max_retries: Option<u32>,
    /// Maximum output tokens per response (default: 8192). Required by the
    /// Anthropic-native backend (`type: anthropic`), whose API mandates an
    /// explicit `max_tokens`. Responses sends an explicitly configured value as
    /// `max_output_tokens`; Chat Completions ignores this field.
    #[serde(default)]
    pub max_tokens: Option<u32>,
    /// Wire field for bounded Chat Completions output. Normal turns are unchanged.
    #[serde(default)]
    pub chat_token_limit: ChatTokenLimit,
}

/// Explicit Chat Completions dialect; never inferred from a URL or model name.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChatTokenLimit {
    #[default]
    MaxCompletionTokens,
    MaxTokens,
}

impl std::fmt::Debug for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Backend")
            .field("backend_type", &self.backend_type)
            .field("api", &self.api)
            .field("api_base", &self.api_base)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("api_key_ref", &self.api_key_ref)
            .field("models", &self.models)
            .field("name", &self.name)
            .field("config_dir", &self.config_dir)
            .field("request_timeout", &self.request_timeout)
            .field("max_retries", &self.max_retries)
            .field("max_tokens", &self.max_tokens)
            .field("chat_token_limit", &self.chat_token_limit)
            .finish()
    }
}

impl Backend {
    pub fn new(backend_type: BackendType) -> Self {
        Backend {
            backend_type,
            api: None,
            api_base: None,
            api_key: None,
            api_key_ref: None,
            models: None,
            name: None,
            config_dir: None,
            request_timeout: None,
            max_retries: None,
            max_tokens: None,
            chat_token_limit: ChatTokenLimit::default(),
        }
    }

    /// LLM request timeout as Duration (default: 120s).
    pub fn request_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.request_timeout.unwrap_or(120))
    }

    /// Maximum retry attempts for transient errors (default: 3).
    pub fn max_retries(&self) -> u32 {
        self.max_retries.unwrap_or(3)
    }

    /// Maximum output tokens per response (default: 8192). Used by the
    /// Anthropic-native backend, whose API requires an explicit `max_tokens`.
    pub fn max_output_tokens(&self) -> u32 {
        self.max_tokens.unwrap_or(8192)
    }

    /// Generate a SecretStore reference key for this backend's API key.
    pub fn secret_key(&self) -> String {
        format!("backend:{}", self.get_name())
    }

    /// Get the name for this backend
    pub fn get_name(&self) -> String {
        self.name.clone().unwrap_or_else(|| "openai".to_string())
    }

    /// Resolve operator intent for a raw (backend-prefix-free) model id.
    /// Catalog discovery does not choose a protocol: unconfigured, discovered,
    /// and unknown ids all inherit the backend default, without name heuristics.
    pub fn api_for_model(&self, model: &str) -> ModelApi {
        self.models
            .as_ref()
            .and_then(|models| models.iter().find(|m| m.name == model))
            .and_then(|m| m.api)
            .or(self.api)
            .unwrap_or(match self.backend_type {
                BackendType::OpenAICompatible => ModelApi::ChatCompletions,
                BackendType::Anthropic => ModelApi::AnthropicMessages,
            })
    }

    /// The reasoning control sent for a raw (backend-prefix-free) model id,
    /// resolved after its effective API. `Ok(None)` sends nothing: unlisted
    /// models, omitted `reasoning`, and native Anthropic Messages, which has
    /// no Chaz reasoning mapping. An explicit Chat-only `format` on a native
    /// API is an error, even where the wire shapes happen to coincide.
    pub fn reasoning_control(&self, model: &str) -> Result<Option<ReasoningControl>, String> {
        let Some(reasoning) = self
            .models
            .as_ref()
            .and_then(|models| models.iter().find(|m| m.name == model))
            .and_then(|m| m.reasoning.as_ref())
        else {
            return Ok(None);
        };
        let effort = reasoning.effort;
        match (self.api_for_model(model), reasoning.format) {
            (ModelApi::ChatCompletions, None | Some(ReasoningFormat::OpenRouter))
            | (ModelApi::Responses, None) => Ok(effort.map(ReasoningControl::Object)),
            (ModelApi::ChatCompletions, Some(ReasoningFormat::OpenAI)) => {
                Ok(effort.map(ReasoningControl::TopLevel))
            }
            (api, Some(format)) => Err(format!(
                "backend '{}' model '{model}': reasoning.format '{}' selects a Chat Completions field, but the model's API is '{}'. Remove reasoning.format; {}",
                self.get_name(),
                format.as_str(),
                api.as_str(),
                match api {
                    ModelApi::Responses => "Responses uses reasoning.effort",
                    _ => "Chaz sends no reasoning control on native Anthropic Messages",
                },
            )),
            (ModelApi::AnthropicMessages, None) => Ok(None),
        }
    }
}

/// What configured per-model reasoning will do, for logging at config load.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ReasoningReport {
    /// Controls Chaz sends. Sending is not evidence the provider honours them.
    pub sent: Vec<String>,
    /// Configured efforts Chaz does not send.
    pub not_sent: Vec<String>,
    /// Invalid combinations; requests to these models fail before sending.
    pub conflicts: Vec<String>,
}

/// Classify every YAML-listed model's reasoning setting.
pub fn reasoning_report(backends: &[Backend]) -> ReasoningReport {
    let mut report = ReasoningReport::default();
    for backend in backends {
        for model in backend.models.iter().flatten() {
            let Some(reasoning) = &model.reasoning else {
                continue;
            };
            let (name, api) = (backend.get_name(), backend.api_for_model(&model.name));
            match backend.reasoning_control(&model.name) {
                Ok(Some(control)) => report.sent.push(format!(
                    "backend '{name}' model '{}' ({}) sends {}={}",
                    model.name,
                    api.as_str(),
                    control.field(),
                    control.effort().as_str(),
                )),
                Ok(None) => {
                    if let Some(effort) = reasoning.effort {
                        report.not_sent.push(format!(
                            "backend '{name}' model '{}': reasoning.effort={} is not sent; Chaz has no reasoning control for the {} API, so the provider default applies",
                            model.name,
                            effort.as_str(),
                            api.as_str(),
                        ));
                    }
                }
                Err(message) => report.conflicts.push(message),
            }
        }
    }
    report
}

#[derive(Debug, Deserialize, Clone)]
pub struct Model {
    /// The name of the model
    pub name: String,
    /// Request API override for this exact model id on its backend.
    pub api: Option<ModelApi>,
    /// Reasoning effort for requests to this model. Omit to send no
    /// reasoning control and leave the provider's default unchanged.
    pub reasoning: Option<ReasoningConfig>,
    /// Input token price in USD per million tokens, if known. Surfaced in
    /// the TUI model picker; optional because backends typically don't
    /// publish pricing in a standard machine-readable form. Populate
    /// manually in YAML for backends that matter, or leave blank and let
    /// the picker enrich from the live `/models` catalog.
    #[serde(default)]
    pub price_input: Option<f64>,
    /// Output token price in USD per million tokens.
    #[serde(default)]
    pub price_output: Option<f64>,
    /// Cache-read token price in USD per million tokens (Anthropic-style
    /// prompt cache hit cost). Many backends don't report this; treated as
    /// "not applicable" rather than zero when absent.
    #[serde(default)]
    pub price_cache_read: Option<f64>,
    /// Cache-write token price in USD per million tokens, when known.
    pub price_cache_write: Option<f64>,
    /// Lifetime of the effective prompt cache on this route, when known.
    pub cache_lifetime_seconds: Option<u64>,
    /// Context window in tokens. Declare it for providers whose `/models`
    /// catalog doesn't report one (vanilla OpenAI, Ollama, …); when set it
    /// caps the per-turn context budget at this model's real limit instead
    /// of the global `max_context_tokens` default.
    #[serde(default)]
    pub context_window: Option<u32>,
}

/// Reasoning settings for one configured model.
///
/// This is deliberately model-scoped: one backend commonly serves models
/// with different reasoning defaults. The configured value applies to every
/// request for the named model; there is no per-request override.
#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
pub struct ReasoningConfig {
    /// How hard the provider should think for this model. Which values a
    /// provider accepts, and whether `none` disables thinking, depends on
    /// the model, API and provider.
    #[serde(default)]
    pub effort: Option<ReasoningEffort>,
    /// Chat Completions wire field for `effort`. Omit to keep the legacy
    /// `reasoning: {effort}` object. Only valid when the model's effective
    /// API is Chat Completions; native APIs use their own encoding.
    #[serde(default)]
    pub format: Option<ReasoningFormat>,
    /// Responses only: request a readable summary by default, or omit it with `none`.
    #[serde(default)]
    pub summary: Option<ReasoningSummary>,
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningSummary {
    Auto,
    None,
}

/// Reasoning effort levels Chaz can send. Unknown strings fail config
/// parsing. Chaz forwards the value unchanged (Responses refuses `max` before
/// sending); the provider decides what each level means for a model.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl ReasoningEffort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// Chat Completions dialect for the configured effort. Explicit only:
/// Chaz never infers it from a URL, host or model name.
#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningFormat {
    /// OpenRouter's `reasoning: {"effort": …}` object (the legacy default).
    OpenRouter,
    /// OpenAI Chat Completions' top-level `reasoning_effort` string.
    OpenAI,
}

impl ReasoningFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenRouter => "openrouter",
            Self::OpenAI => "openai",
        }
    }
}

/// The reasoning control Chaz puts on the wire for one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningControl {
    /// `reasoning: {"effort": …}` — Chat (OpenRouter format) and Responses.
    Object(ReasoningEffort),
    /// Top-level `reasoning_effort` — Chat with `format: openai`.
    TopLevel(ReasoningEffort),
}

impl ReasoningControl {
    /// Request-body field path, as written in diagnostics.
    pub fn field(self) -> &'static str {
        match self {
            Self::Object(_) => "reasoning.effort",
            Self::TopLevel(_) => "reasoning_effort",
        }
    }

    pub fn effort(self) -> ReasoningEffort {
        match self {
            Self::Object(effort) | Self::TopLevel(effort) => effort,
        }
    }

    /// Append request context to a provider-rejected request. It names what
    /// was sent without claiming the field caused the rejection.
    pub(crate) fn annotate(
        control: Option<Self>,
        backend: &str,
        model: &str,
        error: crate::error::LlmError,
    ) -> crate::error::LlmError {
        match (control, error) {
            (Some(control), crate::error::LlmError::InvalidRequest { message }) => {
                crate::error::LlmError::InvalidRequest {
                    message: format!(
                        "{message} (request to backend '{backend}' model '{model}' included {}={}; the provider did not say whether that field caused the rejection)",
                        control.field(),
                        control.effort().as_str(),
                    ),
                }
            }
            (_, error) => error,
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "lowercase")]
pub enum BackendType {
    /// OpenAI-compatible provider (`type: openaicompatible`): OpenAI,
    /// OpenRouter, DeepSeek, Ollama, … Defaults to Chat Completions.
    OpenAICompatible,
    /// Native Anthropic Messages API (`type: anthropic`, `api.anthropic.com`).
    Anthropic,
}

/// Request protocol, independent of the provider connection and model id.
/// Unknown YAML values fail deserialization rather than falling back to chat.
#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ModelApi {
    ChatCompletions,
    Responses,
    AnthropicMessages,
}

impl ModelApi {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat-completions",
            Self::Responses => "responses",
            Self::AnthropicMessages => "anthropic-messages",
        }
    }
}

/// Configuration for a scheduled task
#[derive(Debug, Deserialize, Clone)]
pub struct ScheduleConfig {
    /// Unique name for this schedule
    pub name: String,
    /// Target session identifier — session name or eidetica DB root ID.
    /// The owning agent is woken into this session (Pinned) when the
    /// schedule fires.
    pub session: String,
    /// Owning agent (display name or DB id). The schedule lives in this
    /// agent's DB and that agent is the one woken on fire. Omit to use
    /// the peer's default agent.
    #[serde(default)]
    pub agent: Option<String>,
    /// Task instructions handed to the agent as the wake prompt
    pub task: String,
    /// Cron expression (e.g., "0 9 * * *")
    pub cron: String,
    /// Whether this schedule is active (default: true)
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Optional: retire the schedule after this many fires.
    #[serde(default)]
    pub max_fires: Option<u32>,
    /// Optional: RFC 3339 timestamp after which the schedule stops
    /// firing. Whichever of `max_fires`/`expires_at` is hit first wins.
    #[serde(default)]
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

fn default_enabled() -> bool {
    true
}

/// Security configuration
#[derive(Debug, Deserialize, Clone, Default)]
pub struct SecurityConfig {
    /// Deprecated — use `tool_policies.web_fetch.grants.network.endpoints`.
    /// Still parsed for backward compatibility and migrated to grants at startup.
    pub allowed_endpoints: Option<Vec<EndpointConfig>>,
    /// Deprecated — use `tool_policies.shell.grants.shell.allow`.
    /// Still parsed for backward compatibility and migrated to grants at startup.
    pub shell_allowlist: Option<Vec<String>>,
    /// Deprecated — use `tool_policies.shell.grants.shell.deny`.
    /// Still parsed for backward compatibility and migrated to grants at startup.
    pub shell_denylist: Option<Vec<String>>,
    /// Tools that are auto-approved (skip approval for UnlessAutoApproved tools)
    pub auto_approved_tools: Option<Vec<String>>,
    /// Leak detection policy: "redact" (default) or "block"
    pub leak_policy: Option<String>,
    /// Per-tool policy overrides (risk, approval, timeout, sensitive_params, grants)
    pub tool_policies: Option<std::collections::HashMap<String, crate::tool::ToolPolicyOverride>>,
}

/// Configuration for a tool profile — controls how tool definitions are presented to the LLM.
#[derive(Debug, Deserialize, Clone)]
pub struct ToolProfileConfig {
    /// Default presentation mode for tools not explicitly listed
    pub default: Option<PresentationMode>,
    /// Per-tool presentation mode overrides (supports "namespace__*" glob patterns)
    pub tools: Option<HashMap<String, PresentationMode>>,
}

/// Configuration for an MCP server (subprocess or HTTP).
///
/// Transport is determined by which fields are set:
/// - `command` (with optional `args`, `env`): stdio subprocess transport
/// - `url`: Streamable HTTP transport (POST + SSE)
///
/// At least one of `command` or `url` must be set.
#[derive(Debug, Deserialize, Clone)]
pub struct McpServerConfig {
    /// Name used as namespace prefix for tools (e.g., "filesystem" → "filesystem__read_file")
    pub name: String,
    /// Command to spawn the MCP server subprocess (stdio transport)
    #[serde(default)]
    pub command: String,
    /// Arguments for the command (stdio transport)
    pub args: Option<Vec<String>>,
    /// Environment variables for the subprocess (stdio transport)
    pub env: Option<HashMap<String, String>>,
    /// URL for Streamable HTTP transport. When set, `command` is ignored.
    pub url: Option<String>,
    /// Default policy for all tools from this server (overrides MCP baseline)
    pub default_policy: Option<crate::tool::ToolPolicyOverride>,
    /// Seconds to allow for starting the server and discovering its tools
    /// before giving up and marking it failed. Startup runs off the boot
    /// path, so without a bound a wedged server would sit in `Starting`
    /// forever and hold the one-shot readiness wait open with it.
    /// Defaults to [`default_mcp_startup_timeout_secs`].
    #[serde(default = "default_mcp_startup_timeout_secs")]
    pub startup_timeout_secs: u64,
}

/// Thirty seconds, matching the Claude Code `MCP_TIMEOUT` default for the
/// same job. Generous for a local stdio server, and a slow remote one is
/// better reported as failed than left indefinitely pending.
pub fn default_mcp_startup_timeout_secs() -> u64 {
    30
}

/// An allowed endpoint for network policy
#[derive(Debug, Deserialize, Clone)]
pub struct EndpointConfig {
    /// Host to match (exact or wildcard like "*.example.com")
    pub host: String,
    /// Optional path prefix restriction
    pub path_prefix: Option<String>,
    /// Allowed HTTP methods (None = all)
    pub methods: Option<Vec<String>>,
}

/// Context window management configuration
#[derive(Debug, Deserialize, Clone)]
pub struct ContextConfig {
    /// Maximum tokens for the context window (default: 128000)
    #[serde(default = "default_max_context_tokens")]
    pub max_context_tokens: usize,
    /// Tokens reserved for the LLM's response (default: 4096)
    #[serde(default = "default_reserved_output_tokens")]
    pub reserved_output_tokens: usize,
}

fn default_max_context_tokens() -> usize {
    128_000
}

fn default_reserved_output_tokens() -> usize {
    4096
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            max_context_tokens: default_max_context_tokens(),
            reserved_output_tokens: default_reserved_output_tokens(),
        }
    }
}

// ---------------------------------------------------------------------------
// Unknown-key detection
// ---------------------------------------------------------------------------
//
// chaz parses the same YAML file twice (daemon Config + bridge config), and
// serde silently ignores keys it doesn't recognise. A typo or a drifted key
// (like `agents[].logins` in the daemon config) looks live but does nothing.
//
// We warn about unrecognised keys at startup by comparing the YAML key paths
// against a static registry of every field the schema knows about. The
// registry is the union of Config + MatrixBridgeConfig + DiscordBridgeConfig
// so the double-parse doesn't produce cross-noise.

/// Walk a [`serde_yaml::Value`] tree and return every dotted key path,
/// normalising array indices to `[]` wildcards.
///
/// A scalar (string, number, bool, null) contributes no path entry.
/// Maps contribute their immediate key and recurse into values.
/// Sequences contribute a `[]` marker and recurse into each element.
///
/// # Example
///
/// ```yaml
/// agents:
///   - name: foo
///     model: gpt-4
/// ```
///
/// Returns: `["agents", "agents[].name", "agents[].model"]`
fn collect_yaml_paths(value: &serde_yaml::Value) -> Vec<String> {
    let mut paths = Vec::new();
    collect_yaml_paths_impl(value, String::new(), &mut paths);
    paths
}

fn collect_yaml_paths_impl(value: &serde_yaml::Value, prefix: String, out: &mut Vec<String>) {
    match value {
        serde_yaml::Value::Mapping(map) => {
            for (k, v) in map {
                let key = k.as_str().unwrap_or_default();
                if key.is_empty() {
                    continue;
                }
                let full_key = if prefix.is_empty() {
                    key.to_string()
                } else {
                    format!("{prefix}.{key}")
                };
                out.push(full_key.clone());
                if matches!(
                    v,
                    serde_yaml::Value::Mapping(_) | serde_yaml::Value::Sequence(_)
                ) {
                    collect_yaml_paths_impl(v, full_key, out);
                }
            }
        }
        serde_yaml::Value::Sequence(seq) => {
            let array_prefix = format!("{prefix}[]");
            for item in seq {
                if matches!(
                    item,
                    serde_yaml::Value::Mapping(_) | serde_yaml::Value::Sequence(_)
                ) {
                    collect_yaml_paths_impl(item, array_prefix.clone(), out);
                }
            }
        }
        _ => {} // scalars — no path entry, their parent key already covers them
    }
}

/// Every YAML key path that `Config`, `MatrixBridgeConfig`, or
/// `DiscordBridgeConfig` recognises.  The set is deliberately the union so
/// the bridge's double-parse (`Config` + bridge config from the same bytes)
/// doesn't report the other struct's keys as unknown.
///
/// When you add a new field to any config struct, add its path here.
fn known_config_keys() -> HashSet<&'static str> {
    let mut keys = HashSet::new();

    // ── Top-level Config keys ──
    for k in [
        "allow_list",
        "message_limit",
        "room_size_limit",
        "state_dir",
        "agent_config_dir",
        "matrix_image",
        "matrix_image.handoff_dir",
        "matrix_image.generator",
        "chat_summary_model",
        "backends",
        "agents",
        "default_agents",
        "agent_groups",
        // Group names are user-chosen, so the subtree under them is dynamic.
        "agent_groups.",
        "security",
        "schedules",
        "mcp_servers",
        "tool_profiles",
        "mcp_server_dir",
        "context",
        "web_search",
        "sync_listen",
        "embedding",
        "cli",
        "agent_state_allowlist",
        "context_projection",
        "context_strategy",
        "durable_context",
        "multi_agent",
        "runtime",
        // Bridge-only top-level keys (MatrixBridgeConfig + DiscordBridgeConfig).
        // Config doesn't own these, but they're legit when the bridge
        // double-parses the same file.
        "label",
        "unlock_password",
        "logins",
        "matrix_history",
        "matrix_history.",
        "matrix_history_serving",
        "matrix_history_serving.",
    ] {
        keys.insert(k);
    }

    // ── backends[] ──
    for k in [
        "backends[].type",
        "backends[].api",
        "backends[].api_base",
        "backends[].api_key",
        "backends[].models",
        "backends[].name",
        "backends[].config_dir",
        "backends[].request_timeout",
        "backends[].max_retries",
        "backends[].max_tokens",
        "backends[].chat_token_limit",
    ] {
        keys.insert(k);
    }

    // ── backends[].models[] ──
    for k in [
        "backends[].models[].name",
        "backends[].models[].api",
        "backends[].models[].reasoning",
        "backends[].models[].reasoning.effort",
        "backends[].models[].reasoning.format",
        "backends[].models[].reasoning.summary",
        "backends[].models[].price_input",
        "backends[].models[].price_output",
        "backends[].models[].price_cache_read",
        "backends[].models[].price_cache_write",
        "backends[].models[].cache_lifetime_seconds",
        "backends[].models[].context_window",
    ] {
        keys.insert(k);
    }

    // ── agents[] ──
    for k in [
        "agents[].name",
        "agents[].system_prompt",
        "agents[].system_prompt_files",
        "agents[].model",
        "agents[].tools",
        "agents[].workers",
        "agents[].max_spawn_depth",
        "agents[].autonomous",
        "agents[].presets",
        "agents[].tool_profile",
        "agents[].max_context_tokens",
        "agents[].capabilities",
        "agents[].grants",
        "agents[].default_memory_banks",
        "agents[].default_skill_banks",
    ] {
        keys.insert(k);
    }

    // ── agents[].workers[] ──
    for k in [
        "agents[].workers[].name",
        "agents[].workers[].system_prompt",
        "agents[].workers[].system_prompt_files",
        "agents[].workers[].model",
        "agents[].workers[].tools",
        "agents[].workers[].max_spawn_depth",
        "agents[].workers[].presets",
    ] {
        keys.insert(k);
    }

    // ── agents[].presets.<name> ── (dynamic keys — any name is valid)
    keys.insert("agents[].presets.");

    // ── agents[].workers[].presets.<name> ──
    keys.insert("agents[].workers[].presets.");

    // ── agents[].capabilities.* ── (Grants — all fields are dynamic)
    keys.insert("agents[].capabilities.");

    // ── agents[].grants.<tool_name>.* ── (dynamic per-tool grants)
    keys.insert("agents[].grants.");

    // ── security ──
    for k in [
        "security.allowed_endpoints",
        "security.shell_allowlist",
        "security.shell_denylist",
        "security.leak_policy",
        "security.auto_approved_tools",
        "security.tool_policies",
    ] {
        keys.insert(k);
    }

    // ── security.allowed_endpoints[] ──
    for k in [
        "security.allowed_endpoints[].host",
        "security.allowed_endpoints[].path_prefix",
        "security.allowed_endpoints[].methods",
    ] {
        keys.insert(k);
    }

    // ── security.tool_policies.<tool_name> ── (dynamic keys)
    keys.insert("security.tool_policies.");

    // ── schedules[] ──
    for k in [
        "schedules[].name",
        "schedules[].session",
        "schedules[].agent",
        "schedules[].task",
        "schedules[].cron",
        "schedules[].enabled",
        "schedules[].max_fires",
        "schedules[].expires_at",
    ] {
        keys.insert(k);
    }

    // ── mcp_servers[] ──
    for k in [
        "mcp_servers[].name",
        "mcp_servers[].command",
        "mcp_servers[].args",
        "mcp_servers[].env",
        "mcp_servers[].url",
        "mcp_servers[].default_policy",
    ] {
        keys.insert(k);
    }

    // ── mcp_servers[].env.<var_name> ── (dynamic keys)
    keys.insert("mcp_servers[].env.");

    // ── tool_profiles.<profile_name> ── (dynamic keys)
    keys.insert("tool_profiles.");

    // ── tool_profiles.<name>.tools.<tool_name> ── (dynamic keys)
    keys.insert("tool_profiles..tools.");

    // ── context ──
    for k in [
        "context.max_context_tokens",
        "context.reserved_output_tokens",
    ] {
        keys.insert(k);
    }

    // ── web_search ──
    keys.insert("web_search.backends");

    // ── web_search.backends[] ──
    for k in [
        "web_search.backends[].type",
        "web_search.backends[].api_key",
        "web_search.backends[].url",
    ] {
        keys.insert(k);
    }

    // ── embedding ──
    for k in [
        "embedding.backend",
        "embedding.model",
        "embedding.provider",
        "embedding.api_base",
        "embedding.api_key",
    ] {
        keys.insert(k);
    }

    // ── cli ──
    keys.insert("cli.auto_approved_tools");

    // ── eidetica ──
    for k in [
        "eidetica",
        "eidetica.connection",
        "eidetica.login",
        "eidetica.login.username",
        "eidetica.login.password",
        "eidetica.sync",
        "eidetica.sync.iroh",
        "eidetica.sync.http_listen",
        "eidetica.sync.tickets",
    ] {
        keys.insert(k);
    }
    keys.insert("execution");

    // ── agent_state_allowlist.<extension_name> ── (dynamic keys)
    keys.insert("agent_state_allowlist.");

    for k in ["durable_context[].extension", "durable_context[].required"] {
        keys.insert(k);
    }

    keys.insert("context_strategy.extension");

    // ── context_projection[] ──
    for k in [
        "context_projection[].extension",
        "context_projection[].authority",
        "context_projection[].required",
    ] {
        keys.insert(k);
    }

    // ── multi_agent ──
    keys.insert("multi_agent.burst_budget");

    // ── logins[] (bridge-owned, in MatrixBridgeConfig + DiscordBridgeConfig) ──
    for k in [
        "logins[].agent",
        "logins[].ticket",
        "logins[].type",
        "logins[].homeserver_url",
        "logins[].username",
        "logins[].password",
        "logins[].allow_list",
        "logins[].room_size_limit",
        "logins[].workspace_manager",
        "logins[].id",
        "logins[].state_dir",
        "logins[].token",
    ] {
        keys.insert(k);
    }

    keys
}

/// Refuse a root config that still defines agents.
///
/// Root config holds local runner settings only; hosted Agent DBs are the
/// sole agent authority, and startup neither creates nor updates agents from
/// YAML. Ignoring the block would silently drop definitions that used to seed
/// new agents, so startup stops with the migration steps instead. Nothing has
/// been opened or written when this fails.
pub fn reject_legacy_agents(config: &Config) -> anyhow::Result<()> {
    let Some(agents) = config.agents.as_deref().filter(|agents| !agents.is_empty()) else {
        return Ok(());
    };
    let names: Vec<&str> = agents.iter().map(|agent| agent.name.as_str()).collect();
    anyhow::bail!(
        "root config defines agents ({names}), but agents now live only in their Agent DBs: \
         chaz no longer creates, updates or attaches banks to agents from root config.\n\
         Remove the `agents:` block, then for each listed agent:\n\
         - already hosted (shown by `chaz cmd '/agent hosted'`): nothing else to do; its Agent DB \
         keeps its identity, settings, prompts, sessions and memory-bank attachments.\n\
         - not hosted: create it with `chaz cmd '/agent new NAME'`, copy its settings into the \
         managed folder that `/agent hosted` lists, apply them with `chaz cmd '/agent reload NAME'`, \
         and replace each `default_memory_banks` entry with `/memory new BANK` (if needed) and \
         `/memory grant BANK NAME write`.\n\
         `default_agents` and `agent_groups` stay in root config and name hosted agents.",
        names = names.join(", ")
    )
}

/// Compare the YAML document's key paths against the known registry and
/// return unrecognised paths as a sorted, deduplicated list.  Empty when
/// every key is recognised or the document can't be parsed as YAML.
///
/// Paths are normalised to `[]` wildcards so `agents[0].logins` and
/// `agents[1].logins` both match `agents[].logins` (or not, and get reported
/// once as `agents[].logins`).
pub fn check_unknown_config_keys(yaml: &str) -> Vec<String> {
    let known = known_config_keys();
    let value: serde_yaml::Value = match serde_yaml::from_str(yaml) {
        Ok(v) => v,
        Err(_) => return Vec::new(), // let the real parse return the error
    };
    let mut paths = collect_yaml_paths(&value);
    // Filter: keep paths not in the known set.
    // Dynamic keys are flagged by a trailing `.` in the known set (e.g.
    // "tool_profiles." matches "tool_profiles.brief").
    paths.retain(|p| !path_is_known(p, &known));
    paths.sort();
    paths.dedup();
    // If a parent path is unknown, skip its children — reporting just
    // `agentz` is clearer than `agentz` + `agentz[].name` + ….
    paths = remove_descendants_of_unknown(paths);
    paths
}

/// A path is "known" if it appears literally in `known`, or if any ancestor
/// with a trailing `.` is in `known` (marking a subtree of dynamic keys).
fn path_is_known(path: &str, known: &HashSet<&str>) -> bool {
    if known.contains(path) {
        return true;
    }
    // Check dynamic-key prefixes: "tool_profiles.brief" → known if
    // "tool_profiles." is registered.
    let mut probe = String::new();
    let mut chars = path.chars();
    while let Some(ch) = chars.next() {
        if ch == '.' {
            probe.push('.');
            if known.contains(probe.as_str()) {
                return true;
            }
        } else if ch == '[' {
            probe.push_str("[]");
            // Skip past the matching ']' (and any chars inside like index digits).
            for c in chars.by_ref() {
                if c == ']' {
                    break;
                }
            }
        } else {
            probe.push(ch);
        }
    }
    false
}

/// Given a sorted list of unknown paths, drop any path that is a descendant
/// of another — reporting just `agentz` instead of `agentz` + `agentz[].name`.
fn remove_descendants_of_unknown(paths: Vec<String>) -> Vec<String> {
    let mut result: Vec<String> = Vec::new();
    for p in paths {
        let is_descendant = result.iter().any(|ancestor| {
            if !p.starts_with(ancestor.as_str()) {
                return false;
            }
            let after = &p.as_bytes()[ancestor.len()..];
            // Descendant separator is `.` or `[`
            matches!(after.first(), Some(b'.' | b'['))
        });
        if !is_descendant {
            result.push(p);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_minimal_config() {
        // Every field is optional, so an empty document parses cleanly.
        let cfg: Config = serde_yaml::from_str("").unwrap();
        assert!(cfg.allow_list.is_none());
        assert!(cfg.agents.is_none());
    }

    #[test]
    fn debug_redacts_backend_api_key() {
        // A backend carries a plaintext api_key between config load and the
        // startup extraction that clears it; Debug must never print it.
        let mut backend = Backend::new(BackendType::OpenAICompatible);
        backend.api_key = Some("sk-super-secret-key".to_string());
        backend.name = Some("openai".to_string());
        let rendered = format!("{backend:?}");
        assert!(
            !rendered.contains("super-secret"),
            "api_key leaked: {rendered}"
        );
        assert!(rendered.contains("<redacted>"));
        assert!(rendered.contains("openai")); // non-secret fields still render
    }

    #[test]
    fn parse_global_bridge_fallbacks() {
        // The global transport fallbacks a standalone bridge reads from the
        // shared config (the legacy top-level Matrix identity fields are gone).
        let yaml = r#"
allow_list: "@alice:matrix.org|@bob:matrix.org"
message_limit: 500
room_size_limit: 100
state_dir: "/var/lib/chaz"
chat_summary_model: "gpt-4"
"#;
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(
            cfg.allow_list.as_deref(),
            Some("@alice:matrix.org|@bob:matrix.org")
        );
        assert_eq!(cfg.message_limit, Some(500));
        assert_eq!(cfg.room_size_limit, Some(100));
        assert_eq!(cfg.state_dir.as_deref(), Some("/var/lib/chaz"));
    }

    #[test]
    fn parse_agents_section() {
        let yaml = r#"
agents:
  - name: researcher
    system_prompt: "You are a research analyst."
    model: gpt-4
    tools: [web_fetch, calculate]
    max_spawn_depth: 20
    autonomous: true
  - name: default
    max_spawn_depth: 5
"#;
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        let agents = cfg.agents.unwrap();
        assert_eq!(agents.len(), 2);
        assert_eq!(agents[0].name, "researcher");
        assert_eq!(
            agents[0].system_prompt.as_deref(),
            Some("You are a research analyst.")
        );
        assert_eq!(agents[0].model.as_deref(), Some("gpt-4"));
        assert_eq!(agents[0].max_spawn_depth, Some(20));
        assert!(agents[0].autonomous);
        assert_eq!(agents[0].tools.as_ref().unwrap().len(), 2);
        // `autonomous` defaults to false when unset
        assert!(!agents[1].autonomous);
    }

    #[test]
    fn spawn_depth_and_unknown_settings() {
        let yaml = r#"
agents:
  - name: chaz
    max_spawn_depth: 30
    presets:
      deep: { max_spawn_depth: 30 }
    workers:
      - name: researcher
        max_spawn_depth: 30
        presets:
          deep: { max_spawn_depth: 30 }
"#;
        for key in ["max_spawn_depth", "max_iterations", "future_setting"] {
            let yaml = yaml.replace("max_spawn_depth", key);
            let cfg: Config = serde_yaml::from_str(&yaml).unwrap();
            let agent = &cfg.agents.as_ref().unwrap()[0];
            let worker = &agent.workers.as_ref().unwrap()[0];
            let known = key == "max_spawn_depth";
            let expected = known.then_some(30);
            assert_eq!(agent.max_spawn_depth, expected);
            assert_eq!(worker.max_spawn_depth, expected);
            assert_eq!(
                agent.presets.as_ref().unwrap()["deep"].max_spawn_depth,
                expected
            );
            assert_eq!(
                worker.presets.as_ref().unwrap()["deep"].max_spawn_depth,
                expected
            );
            let unknown = check_unknown_config_keys(&yaml);
            if known {
                assert!(unknown.is_empty(), "{unknown:?}");
            } else {
                assert!(unknown.contains(&format!("agents[].{key}")));
                assert!(unknown.contains(&format!("agents[].workers[].{key}")));
            }
        }
    }

    #[test]
    fn parse_agents_with_nested_workers() {
        // New nested form: top-level agents hold a `workers:` list of
        // Worker templates. Worker fields are optional overrides of the
        // parent Agent's defaults.
        let yaml = r#"
agents:
  - name: chaz
    system_prompt: "You are Chaz."
    model: claude-opus-4-7
    tools: [web_fetch, calculate, spawn_worker]
    workers:
      - name: researcher
        system_prompt: "Cite primary sources."
        max_spawn_depth: 20
      - name: librarian
        system_prompt: "Locate references."
        model: gpt-4
        tools: [web_fetch]
  - name: scout
    system_prompt: "You are Scout."
"#;
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        let agents = cfg.agents.unwrap();
        assert_eq!(agents.len(), 2);

        let chaz = &agents[0];
        assert_eq!(chaz.name, "chaz");
        let workers = chaz.workers.as_ref().expect("chaz has workers");
        assert_eq!(workers.len(), 2);

        let researcher = &workers[0];
        assert_eq!(researcher.name, "researcher");
        assert_eq!(
            researcher.system_prompt.as_deref(),
            Some("Cite primary sources.")
        );
        assert_eq!(researcher.max_spawn_depth, Some(20));
        // Model + tools fall back to the parent Agent's defaults when unset.
        assert!(researcher.model.is_none());
        assert!(researcher.tools.is_none());

        let librarian = &workers[1];
        assert_eq!(librarian.name, "librarian");
        assert_eq!(librarian.model.as_deref(), Some("gpt-4"));
        assert_eq!(librarian.tools.as_ref().unwrap().len(), 1);

        // Chaz has no workers: deserializes as None.
        let chaz = &agents[1];
        assert!(chaz.workers.is_none());
    }

    #[test]
    fn parse_agent_without_workers_field_omits_cleanly() {
        // Agents that don't declare workers: omit the field entirely;
        // `workers` deserializes to None, not Some(vec![]).
        let yaml = r#"
agents:
  - name: chaz
    system_prompt: "no workers here"
"#;
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        let agents = cfg.agents.unwrap();
        assert!(agents[0].workers.is_none());
    }

    #[test]
    fn parse_backend_roundtrip_and_defaults() {
        let yaml = r#"
backends:
  - type: openaicompatible
    name: openrouter
    api_base: "https://openrouter.ai/api/v1"
    api_key: "${OPENROUTER_KEY}"
    models:
      - name: "gpt-4"
        reasoning:
          effort: none
      - name: "claude-3"
    request_timeout: 60
    max_retries: 5
"#;
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        let backends = cfg.backends.unwrap();
        assert_eq!(backends.len(), 1);
        let b = &backends[0];
        assert_eq!(b.get_name(), "openrouter");
        assert_eq!(b.api_base.as_deref(), Some("https://openrouter.ai/api/v1"));
        assert_eq!(b.api_key.as_deref(), Some("${OPENROUTER_KEY}"));
        assert_eq!(b.request_timeout().as_secs(), 60);
        assert_eq!(b.max_retries(), 5);
        assert_eq!(b.chat_token_limit, ChatTokenLimit::MaxCompletionTokens);
        let legacy: Backend =
            serde_yaml::from_str("type: openaicompatible\nchat_token_limit: max_tokens\n").unwrap();
        assert_eq!(legacy.chat_token_limit, ChatTokenLimit::MaxTokens);
        assert!(
            serde_yaml::from_str::<Backend>(
                "type: openaicompatible\nchat_token_limit: unsupported\n"
            )
            .is_err()
        );
        assert_eq!(b.models.as_ref().unwrap().len(), 2);
        assert_eq!(
            b.models.as_ref().unwrap()[0].reasoning,
            Some(ReasoningConfig {
                effort: Some(ReasoningEffort::None),
                format: None,
                summary: None,
            })
        );
        // secret_key scopes to backend name
        assert_eq!(b.secret_key(), "backend:openrouter");
    }

    #[test]
    fn invalid_reasoning_effort_is_rejected() {
        let yaml = r#"
backends:
  - type: openaicompatible
    name: openrouter
    api_base: "https://openrouter.ai/api/v1"
    models:
      - name: "gpt-4"
        reasoning:
          effort: turbo
"#;
        assert!(serde_yaml::from_str::<Config>(yaml).is_err());
    }

    #[test]
    fn reasoning_format_parses_and_unknown_values_fail() {
        let yaml = r#"
backends:
  - type: openaicompatible
    models:
      - name: a
        reasoning: { effort: low, format: openrouter }
      - name: b
        reasoning: { effort: high, format: openai }
      - name: c
        reasoning: { effort: high }
"#;
        assert!(check_unknown_config_keys(yaml).is_empty());
        let backends = serde_yaml::from_str::<Config>(yaml)
            .unwrap()
            .backends
            .unwrap();
        let formats: Vec<_> = backends[0]
            .models
            .iter()
            .flatten()
            .map(|m| m.reasoning.as_ref().unwrap().format)
            .collect();
        assert_eq!(
            formats,
            [
                Some(ReasoningFormat::OpenRouter),
                Some(ReasoningFormat::OpenAI),
                None
            ]
        );
        let error = serde_yaml::from_str::<Config>(
            "backends: [{type: openaicompatible, models: [{name: m, reasoning: {effort: low, format: zai}}]}]",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("unknown variant `zai`"), "{error}");
        assert!(
            error.contains("openrouter") && error.contains("openai"),
            "{error}"
        );
    }

    /// One fixture covering every effective-API/format combination, with
    /// backend-level and per-model API selection resolved before validation.
    fn reasoning_matrix() -> Vec<Backend> {
        serde_yaml::from_str::<Config>(
            r#"
backends:
  - type: openaicompatible
    name: proxy
    models:
      - { name: legacy, reasoning: { effort: high } }
      - { name: router, reasoning: { effort: high, format: openrouter } }
      - { name: openai, reasoning: { effort: none, format: openai } }
      - { name: plain }
      - { name: native, api: responses, reasoning: { effort: low } }
      - { name: native-openai, api: responses, reasoning: { effort: low, format: openai } }
      - { name: native-router, api: responses, reasoning: { effort: low, format: openrouter } }
  - type: openaicompatible
    name: resp
    api: responses
    models:
      - { name: chat-override, api: chat-completions, reasoning: { effort: medium, format: openai } }
  - type: anthropic
    name: claude
    models:
      - { name: omitted, reasoning: { effort: low } }
      - { name: explicit, reasoning: { effort: low, format: openrouter } }
"#,
        )
        .unwrap()
        .backends
        .unwrap()
    }

    #[test]
    fn reasoning_control_resolves_effective_api_before_format() {
        use ReasoningControl::{Object, TopLevel};
        let b = reasoning_matrix();
        let ok = |i: usize, m: &str| b[i].reasoning_control(m).unwrap();
        // Omitted format keeps the legacy object; explicit openrouter is the same.
        assert_eq!(ok(0, "legacy"), Some(Object(ReasoningEffort::High)));
        assert_eq!(ok(0, "router"), Some(Object(ReasoningEffort::High)));
        assert_eq!(ok(0, "openai"), Some(TopLevel(ReasoningEffort::None)));
        // Omitted reasoning and unlisted/discovered models send nothing.
        assert_eq!(ok(0, "plain"), None);
        assert_eq!(ok(0, "discovered/model"), None);
        // Native Responses keeps its own encoding when format is omitted.
        assert_eq!(ok(0, "native"), Some(Object(ReasoningEffort::Low)));
        // A per-model Chat override on a Responses backend may choose a format.
        assert_eq!(
            ok(1, "chat-override"),
            Some(TopLevel(ReasoningEffort::Medium))
        );
        // Native Anthropic has no mapping: nothing is sent.
        assert_eq!(ok(2, "omitted"), None);
        // Any explicit Chat format on a native API is refused, even `openrouter`,
        // whose object happens to look like the Responses shape.
        for (i, model, format, api) in [
            (0, "native-openai", "openai", "responses"),
            (0, "native-router", "openrouter", "responses"),
            (2, "explicit", "openrouter", "anthropic-messages"),
        ] {
            let error = b[i].reasoning_control(model).unwrap_err();
            assert!(
                error.contains(&format!("reasoning.format '{format}'"))
                    && error.contains(&format!("API is '{api}'"))
                    && error.contains("Remove reasoning.format")
                    && error.contains(&format!("model '{model}'")),
                "{error}"
            );
        }
    }

    #[test]
    fn reasoning_report_names_sent_unsent_and_conflicting_controls() {
        let report = reasoning_report(&reasoning_matrix());
        assert_eq!(
            report.sent,
            [
                "backend 'proxy' model 'legacy' (chat-completions) sends reasoning.effort=high",
                "backend 'proxy' model 'router' (chat-completions) sends reasoning.effort=high",
                "backend 'proxy' model 'openai' (chat-completions) sends reasoning_effort=none",
                "backend 'proxy' model 'native' (responses) sends reasoning.effort=low",
                "backend 'resp' model 'chat-override' (chat-completions) sends reasoning_effort=medium",
            ]
        );
        assert_eq!(
            report.not_sent,
            [
                "backend 'claude' model 'omitted': reasoning.effort=low is not sent; Chaz has no reasoning control for the anthropic-messages API, so the provider default applies"
            ]
        );
        assert_eq!(report.conflicts.len(), 3);
        assert_eq!(reasoning_report(&[]), ReasoningReport::default());
    }

    #[test]
    fn model_api_defaults_and_overrides() {
        let yaml = r#"
backends:
  - type: openaicompatible
    api: responses
    models:
      - name: inherited
      - name: overridden
        api: chat-completions
  - type: anthropic
    models:
      - name: claude
        api: anthropic-messages
"#;
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        assert!(check_unknown_config_keys(yaml).is_empty());
        let backends = cfg.backends.unwrap();
        assert_eq!(backends[0].api_for_model("inherited"), ModelApi::Responses);
        assert_eq!(
            backends[0].api_for_model("overridden"),
            ModelApi::ChatCompletions
        );
        assert_eq!(backends[0].api_for_model("unknown"), ModelApi::Responses);
        // Exact model id matching: no case folding, prefix or name heuristics.
        assert_eq!(backends[0].api_for_model("Overridden"), ModelApi::Responses);
        assert_eq!(
            backends[1].api_for_model("claude"),
            ModelApi::AnthropicMessages
        );
        assert_eq!(
            backends[1].api_for_model("unknown"),
            ModelApi::AnthropicMessages
        );
        let chat = Backend::new(BackendType::OpenAICompatible);
        assert_eq!(chat.api_for_model("gpt-6-sol"), ModelApi::ChatCompletions);
    }

    #[test]
    fn invalid_api_values_are_rejected_at_backend_and_model_scope() {
        for yaml in [
            "backends: [{type: openaicompatible, api: guessed}]",
            "backends: [{type: openaicompatible, models: [{name: m, api: guessed}]}]",
        ] {
            let error = serde_yaml::from_str::<Config>(yaml)
                .unwrap_err()
                .to_string();
            assert!(error.contains("unknown variant `guessed`"), "{error}");
            assert!(error.contains("chat-completions"), "{error}");
            assert!(error.contains("responses"), "{error}");
        }
    }

    #[test]
    fn backend_defaults_when_fields_missing() {
        let b = Backend::new(BackendType::OpenAICompatible);
        assert_eq!(b.get_name(), "openai"); // default when name is None
        assert_eq!(b.request_timeout().as_secs(), 120);
        assert_eq!(b.max_retries(), 3);
    }

    #[test]
    fn parse_schedule_defaults_enabled_to_true() {
        let yaml = r#"
schedules:
  - name: daily_report
    session: "tui"
    task: "Generate the daily report."
    cron: "0 9 * * * *"
"#;
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        let schedules = cfg.schedules.unwrap();
        assert_eq!(schedules.len(), 1);
        assert_eq!(schedules[0].name, "daily_report");
        // enabled defaults to true
        assert!(schedules[0].enabled);
    }

    #[test]
    fn parse_schedule_explicit_disabled() {
        let yaml = r#"
schedules:
  - name: paused_job
    session: "tui"
    task: "noop"
    cron: "0 0 * * * *"
    enabled: false
"#;
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        assert!(!cfg.schedules.unwrap()[0].enabled);
    }

    #[test]
    fn parse_mcp_servers_stdio_and_http() {
        let yaml = r#"
mcp_servers:
  - name: filesystem
    command: npx
    args: ["-y", "@mcp/server-filesystem", "/home"]
    env:
      NODE_ENV: production
  - name: remote
    url: "http://localhost:8080/mcp"
"#;
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        let servers = cfg.mcp_servers.unwrap();
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].name, "filesystem");
        assert_eq!(servers[0].command, "npx");
        assert_eq!(servers[0].args.as_ref().unwrap().len(), 3);
        assert_eq!(
            servers[0].env.as_ref().unwrap().get("NODE_ENV").unwrap(),
            "production"
        );
        assert_eq!(servers[1].url.as_deref(), Some("http://localhost:8080/mcp"));
        // command defaults to empty string when unset
        assert_eq!(servers[1].command, "");
    }

    #[test]
    fn parse_context_config_defaults() {
        let yaml = "context: {}";
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        let ctx = cfg.context.unwrap();
        assert_eq!(ctx.max_context_tokens, 128_000);
        assert_eq!(ctx.reserved_output_tokens, 4096);
    }

    #[test]
    fn parse_context_config_overrides() {
        let yaml = r#"
context:
  max_context_tokens: 32000
  reserved_output_tokens: 2048
"#;
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        let ctx = cfg.context.unwrap();
        assert_eq!(ctx.max_context_tokens, 32000);
        assert_eq!(ctx.reserved_output_tokens, 2048);
    }

    #[test]
    fn parse_security_with_legacy_fields() {
        // Legacy fields still deserialize — migration happens at startup.
        let yaml = r#"
security:
  shell_allowlist: ["git", "ls"]
  shell_denylist: ["rm -rf"]
  leak_policy: "block"
  auto_approved_tools: ["calculate", "get_time"]
"#;
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        let sec = cfg.security.unwrap();
        assert_eq!(sec.shell_allowlist.as_ref().unwrap().len(), 2);
        assert_eq!(sec.shell_denylist.as_ref().unwrap().len(), 1);
        assert_eq!(sec.leak_policy.as_deref(), Some("block"));
        assert_eq!(sec.auto_approved_tools.as_ref().unwrap().len(), 2);
    }

    #[test]
    fn parse_embedding_config_minimal() {
        // Minimal: backend defaults to openai, provider falls back to
        // the backend's name.
        let yaml = r#"
embedding:
  model: text-embedding-3-small
  api_key: "${OPENAI_API_KEY}"
"#;
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        let e = cfg.embedding.unwrap();
        assert_eq!(e.backend, EmbeddingBackend::OpenAI);
        assert_eq!(e.model, "text-embedding-3-small");
        assert!(e.api_base.is_none());
        assert_eq!(e.provider_or_default(), "openai");
        assert_eq!(e.secret_key(), "embedding:openai/text-embedding-3-small");
        assert_eq!(e.api_key.as_deref(), Some("${OPENAI_API_KEY}"));
    }

    #[test]
    fn parse_embedding_config_with_provider_and_base() {
        let yaml = r#"
embedding:
  backend: openai
  model: nomic-embed-text
  provider: ollama
  api_base: http://localhost:11434/v1
  api_key: "ignored-by-ollama"
"#;
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        let e = cfg.embedding.unwrap();
        assert_eq!(e.provider_or_default(), "ollama");
        assert_eq!(e.secret_key(), "embedding:ollama/nomic-embed-text");
        assert_eq!(e.api_base.as_deref(), Some("http://localhost:11434/v1"));
    }

    #[test]
    fn agent_preset_round_trip() {
        // AgentPreset is the only config type with Serialize (for storage).
        let preset = AgentPreset {
            model: Some("gpt-4".into()),
            max_spawn_depth: Some(10),
            tools: Some(vec!["shell".into()]),
            role_suffix: Some("be concise".into()),
            tool_profile: Some("brief".into()),
        };
        let yaml = serde_yaml::to_string(&preset).unwrap();
        let parsed: AgentPreset = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(parsed, preset);
    }

    #[test]
    fn agent_preset_defaults_all_none() {
        let preset = AgentPreset::default();
        assert!(preset.model.is_none());
        assert!(preset.max_spawn_depth.is_none());
        assert!(preset.tools.is_none());
    }

    #[test]
    fn parse_cli_config_defaults() {
        // When no cli section is present, Config.cli is None.
        let cfg: Config = serde_yaml::from_str("").unwrap();
        assert!(cfg.cli.is_none());
    }

    #[test]
    fn parse_cli_config_empty_section() {
        // An empty `cli:` section uses the serde default (shell + write_file).
        let yaml = "cli: {}";
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        let cli = cfg.cli.unwrap();
        assert_eq!(cli.auto_approved_tools, vec!["shell", "write_file"]);
    }

    #[test]
    fn parse_cli_config_custom_tools() {
        let yaml = r#"
cli:
  auto_approved_tools: [shell, write_file, web_fetch]
"#;
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        let cli = cfg.cli.unwrap();
        assert_eq!(
            cli.auto_approved_tools,
            vec!["shell", "write_file", "web_fetch"]
        );
    }

    #[test]
    fn login_config_parses_type_tag_and_transport_kind() {
        let yaml = r#"
type: matrix
homeserver_url: "https://s"
username: "@u:s"
"#;
        let login: LoginConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(login.transport_kind(), "matrix");
        assert_eq!(login.login_id(), "@u:s");
        let TransportConfig::Matrix(m) = &login.transport;
        assert_eq!(m.homeserver_url, "https://s");
    }

    #[test]
    fn approvals_timeout_parses_and_defaults_to_five_minutes() {
        let cfg: Config = serde_yaml::from_str("approvals:\n  timeout: 5\n").unwrap();
        assert_eq!(
            cfg.approvals.as_ref().unwrap().timeout(),
            std::time::Duration::from_secs(5)
        );

        // Present but empty, and absent entirely, both mean the default.
        let bare: Config = serde_yaml::from_str("approvals: {}\n").unwrap();
        assert_eq!(bare.approvals.unwrap().timeout, 300);
        let none: Config = serde_yaml::from_str("state_dir: /tmp\n").unwrap();
        assert!(none.approvals.is_none());
        assert_eq!(
            crate::bridge::approval_timeout_or_default(none.approvals.as_ref()),
            std::time::Duration::from_secs(300)
        );
    }

    #[test]
    fn default_cli_auto_approved_returns_shell_and_write_file() {
        let defaults = default_cli_auto_approved();
        assert!(defaults.contains(&"shell".to_string()));
        assert!(defaults.contains(&"write_file".to_string()));
        assert_eq!(defaults.len(), 2);
    }

    // ── Unknown-key detection tests ──

    #[test]
    fn collect_yaml_paths_flat() {
        let yaml = r#"
allow_list: "foo"
agents:
  - name: chaz
    model: gpt-4
"#;
        let value: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        let mut paths = collect_yaml_paths(&value);
        paths.sort();
        assert_eq!(
            paths,
            vec!["agents", "agents[].model", "agents[].name", "allow_list",]
        );
    }

    #[test]
    fn no_warning_for_known_config() {
        // A config with only recognised keys — no warnings expected.
        let yaml = r#"
allow_list: "@alice:matrix.org"
agents:
  - name: chaz
    system_prompt: "You are chaz."
    model: gpt-4
    autonomous: true
context:
  max_context_tokens: 32000
"#;
        let unknown = check_unknown_config_keys(yaml);
        assert!(
            unknown.is_empty(),
            "expected no unknown keys, got: {unknown:?}"
        );
    }

    #[test]
    fn agent_groups_and_its_group_names_are_known() {
        // Group names are chosen by the user, so the registry marks the
        // subtree dynamic — neither the block nor a name under it is a typo.
        let yaml = r#"
agent_groups:
  research: [researcher, critic]
  pair: [chaz, critic]
"#;
        assert!(
            check_unknown_config_keys(yaml).is_empty(),
            "a valid agent_groups block must not be reported as unknown"
        );
        // The dynamic subtree must not swallow a misspelling of the block.
        assert_eq!(
            check_unknown_config_keys("agent_gruops:\n  research: [a]\n"),
            vec!["agent_gruops"]
        );
    }

    #[test]
    fn warns_on_top_level_typo() {
        // `agentz` instead of `agents` — should warn.
        let yaml = r#"
allow_list: "@alice:matrix.org"
agentz:
  - name: chaz
"#;
        let unknown = check_unknown_config_keys(yaml);
        assert_eq!(unknown, vec!["agentz"]);
    }

    #[test]
    fn warns_on_nested_typo_in_agent() {
        // `modle` instead of `model` inside an agent entry.
        let yaml = r#"
agents:
  - name: chaz
    modle: gpt-4
"#;
        let unknown = check_unknown_config_keys(yaml);
        assert_eq!(unknown, vec!["agents[].modle"]);
    }

    #[test]
    fn warns_on_logins_under_agents() {
        // `agents[].logins` is the concrete instance that prompted this
        // work — the daemon doesn't read it but it looks live.
        let yaml = r#"
agents:
  - name: chaz
    system_prompt: "You are chaz."
    logins:
      - type: matrix
        homeserver_url: https://matrix.example
        username: "@chaz:example"
"#;
        let unknown = check_unknown_config_keys(yaml);
        assert_eq!(unknown, vec!["agents[].logins"]);
    }

    #[test]
    fn bridge_only_keys_are_not_unknown() {
        // Top-level bridge keys (label, unlock_password, logins) are in the
        // known set — the daemon sees them during the double-parse and should
        // NOT warn about them.
        let yaml = r#"
label: matrix
unlock_password: "${UNLOCK}"
logins:
  - agent: chaz
    ticket: "eidetica:?db=..."
    type: matrix
    homeserver_url: https://matrix.example
    username: "@chaz:example"
    password: "${PW}"
"#;
        let unknown = check_unknown_config_keys(yaml);
        assert!(
            unknown.is_empty(),
            "bridge keys should not be unknown, got: {unknown:?}"
        );
    }

    #[test]
    fn unknown_inside_bridge_logins() {
        // A typo inside a bridge login entry — should still fire.
        let yaml = r#"
logins:
  - agent: chaz
    ticket: "eidetica:?db=..."
    type: matrix
    homeserver_url: https://matrix.example
    username: "@chaz:example"
    password: "${PW}"
    bogus_key: 42
"#;
        let unknown = check_unknown_config_keys(yaml);
        assert_eq!(unknown, vec!["logins[].bogus_key"]);
    }

    #[test]
    fn empty_yaml_no_warning() {
        let unknown = check_unknown_config_keys("");
        assert!(unknown.is_empty());
    }

    #[test]
    fn invalid_yaml_no_warning() {
        // Truly invalid YAML — let the real parse error surface; don't add noise.
        let unknown = check_unknown_config_keys(":invalid: yaml: [");
        assert!(unknown.is_empty());
    }

    #[test]
    fn dynamic_keys_tool_profiles_are_known() {
        let yaml = r#"
tool_profiles:
  brief:
    default: Minimal
    tools:
      shell: Full
"#;
        let unknown = check_unknown_config_keys(yaml);
        assert!(
            unknown.is_empty(),
            "dynamic keys under tool_profiles should be known, got: {unknown:?}"
        );
    }

    #[test]
    fn unknown_in_web_search_backends() {
        let yaml = r#"
web_search:
  backends:
    - type: tavily
      api_key: "${KEY}"
      wrong_field: true
"#;
        let unknown = check_unknown_config_keys(yaml);
        assert_eq!(unknown, vec!["web_search.backends[].wrong_field"]);
    }

    #[test]
    fn unknown_in_security_section() {
        let yaml = r#"
security:
  leak_policy: block
  nonexistent_policy: strict
"#;
        let unknown = check_unknown_config_keys(yaml);
        assert_eq!(unknown, vec!["security.nonexistent_policy"]);
    }

    #[test]
    fn known_config_keys_is_non_empty() {
        // Sanity: the registry has entries.
        let known = known_config_keys();
        assert!(!known.is_empty());
        // Every top-level Config field name should be present.
        for field in [
            "agents",
            "backends",
            "security",
            "context",
            "web_search",
            "embedding",
            "schedules",
        ] {
            assert!(
                known.contains(field),
                "top-level field '{field}' missing from known_config_keys()"
            );
        }
    }

    #[test]
    fn duplicate_unknown_keys_deduped() {
        let yaml = r#"
agents:
  - name: a
    bogus: 1
  - name: b
    bogus: 2
"#;
        let unknown = check_unknown_config_keys(yaml);
        // `bogus` appears in two agent entries but should be reported once.
        assert_eq!(unknown, vec!["agents[].bogus"]);
    }

    #[test]
    fn retired_passwordless_login_is_rejected() {
        let yaml = "username: chaz\npassword: secret\npasswordless: true\n";
        let error = serde_yaml::from_str::<EideticaLoginConfig>(yaml).unwrap_err();
        assert!(error.to_string().contains("unknown field `passwordless`"));
    }

    #[test]
    fn eidetica_block_is_known() {
        let yaml = r#"
execution: executor
eidetica:
  connection: memory://
  login:
    username: chaz
    password: test-password
  sync:
    iroh: true
    http_listen: 127.0.0.1:8765
    tickets: []
"#;
        assert!(
            check_unknown_config_keys(yaml).is_empty(),
            "valid eidetica block must not warn"
        );
    }

    #[test]
    fn connection_redaction_preserves_endpoint() {
        for (connection, expected) in [
            ("postgres://u:p@ss@h/db", "postgres://<redacted>@h/db"),
            ("postgres://u:p%40ss@h/db", "postgres://<redacted>@h/db"),
            (
                "postgres://u:p@ss@h/db?application_name=a@b",
                "postgres://<redacted>@h/db?application_name=a@b",
            ),
            ("postgres://u:p%40ss@h/d@b", "postgres://<redacted>@h/d@b"),
            (
                "postgres://u:p@h?application_name=a@b",
                "postgres://<redacted>@h?application_name=a@b",
            ),
            ("postgres://u:p@h#f@b", "postgres://<redacted>@h#f@b"),
        ] {
            assert_eq!(redact_connection_url(connection), expected);
        }
    }

    #[test]
    fn connection_redaction_hides_query_credentials() {
        for (connection, expected) in [
            (
                "postgres://host/db?password=secret",
                "postgres://host/db?password=<redacted>",
            ),
            (
                "postgres://u:p@ss@host/db?user=alice&password=secret&application_name=a@b#f@b",
                "postgres://<redacted>@host/db?user=<redacted>&password=<redacted>&application_name=a@b#f@b",
            ),
            (
                "postgres://host/db?pass%77ord=secret&password=second&sslpassword=third",
                "postgres://host/db?pass%77ord=<redacted>&password=<redacted>&sslpassword=<redacted>",
            ),
            (
                "postgres://host?user=alice&password=&password&application_name=a%40b&&sslmode=require",
                "postgres://host?user=<redacted>&password=<redacted>&password=<redacted>&application_name=a%40b&&sslmode=require",
            ),
        ] {
            let config = EideticaConfig {
                connection: connection.into(),
                login: EideticaLoginConfig {
                    username: "chaz".into(),
                    password: Some("test-password".into()),
                },
                sync: None,
            };
            let rendered = format!("{config:?}");
            assert!(
                rendered.contains(&format!("connection: {expected:?}")),
                "input: {connection}\noutput: {rendered}"
            );
            assert_eq!(config.connection, connection);
        }
    }

    #[test]
    fn connection_redaction_preserves_no_password_urls() {
        for connection in [
            "memory://",
            "unix:///run/eidetica.sock",
            "sqlite:///tmp/dir@x/c.db",
            "sqlite://./c@z.db",
            "postgres://h:5432/d@b?application_name=a@b",
            "postgres://u@h:5432/d@b",
            "postgres://h:5432?application_name=a@b",
            "postgres://h:5432#f@b",
            "postgres://h/db?application_name=a%40b&&sslmode=require#password=not-a-query",
            "postgres://h/db#fragment?password=not-a-query",
            "sqlite:local.db",
        ] {
            assert_eq!(redact_connection_url(connection), connection);
        }
    }

    #[test]
    fn connection_redaction_splits_at_last_at() {
        let rendered = format!(
            "{:?}",
            EideticaConfig {
                connection: "postgres://user:p@ss@db/chaz".into(),
                login: EideticaLoginConfig {
                    username: "u".into(),
                    password: Some("test-password".into()),
                },
                sync: None,
            }
        );
        assert!(!rendered.contains("p@ss"), "password fragment leaked");
        assert!(rendered.contains("<redacted>"));
    }
}
