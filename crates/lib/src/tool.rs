use crate::grants::Grants;
use crate::tool_host::ToolHost;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::Duration;

/// Risk level for a tool invocation. Influences logging and approval requirements.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    /// Safe, read-only, or trivial operations
    #[default]
    Low,
    /// Side effects but generally reversible (file writes, HTTP requests)
    Medium,
    /// Potentially dangerous or irreversible (shell execution, system changes)
    High,
}

impl fmt::Display for RiskLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RiskLevel::Low => write!(f, "low"),
            RiskLevel::Medium => write!(f, "medium"),
            RiskLevel::High => write!(f, "HIGH"),
        }
    }
}

/// Whether a tool invocation requires explicit user approval before execution.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalRequirement {
    /// Tool never needs approval
    #[default]
    Never,
    /// Needs approval unless listed in auto_approved_tools config
    UnlessAutoApproved,
    /// Always requires explicit user approval
    Always,
}

/// What a tool declares about itself — portable, durable metadata.
#[derive(Clone, Debug)]
pub struct ToolDescriptor {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// Host policy for a tool — risk, approval, timeout, sensitive params.
/// Configured by the admin, not declared by the tool.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolPolicy {
    #[serde(default)]
    pub risk: RiskLevel,
    #[serde(default)]
    pub approval: ApprovalRequirement,
    #[serde(default = "default_timeout_secs")]
    pub timeout: Option<u64>,
    #[serde(default)]
    pub sensitive_params: Vec<String>,
    /// Maximum calls per minute (None = unlimited)
    #[serde(default)]
    pub rate_limit: Option<u32>,
    /// Typed capability grants (shell commands, network endpoints, fs paths).
    /// Tools read these from `ToolContext::grants()` at execute time.
    #[serde(default)]
    pub grants: Grants,
}

fn default_timeout_secs() -> Option<u64> {
    Some(60)
}

impl Default for ToolPolicy {
    fn default() -> Self {
        Self {
            risk: RiskLevel::Low,
            approval: ApprovalRequirement::Never,
            timeout: Some(60),
            sensitive_params: Vec::new(),
            rate_limit: None,
            grants: Grants::default(),
        }
    }
}

impl ToolPolicy {
    pub fn timeout_duration(&self) -> Option<Duration> {
        self.timeout.map(Duration::from_secs)
    }
}

/// Administrator overrides. Omitted fields inherit the applicable tool policy.
/// Explicit `timeout: null` removes the deadline; `rate_limit: null` removes
/// the rate limit. A supplied grants object replaces that policy field only.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ToolPolicyOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk: Option<RiskLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<ApprovalRequirement>,
    #[serde(
        default,
        deserialize_with = "explicit_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeout: Option<Option<u64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensitive_params: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "explicit_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub rate_limit: Option<Option<u32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grants: Option<Grants>,
}

// serde's ordinary Option treats null and absence alike; an override must
// distinguish an explicit removal from inheritance.
fn explicit_nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

impl ToolPolicyOverride {
    pub fn apply(&self, mut policy: ToolPolicy) -> ToolPolicy {
        if let Some(value) = &self.risk {
            policy.risk = value.clone();
        }
        if let Some(value) = &self.approval {
            policy.approval = value.clone();
        }
        if let Some(value) = self.timeout {
            policy.timeout = value;
        }
        if let Some(value) = &self.sensitive_params {
            policy.sensitive_params = value.clone();
        }
        if let Some(value) = self.rate_limit {
            policy.rate_limit = value;
        }
        if let Some(value) = &self.grants {
            policy.grants = value.clone();
        }
        policy
    }
}

impl From<ToolPolicy> for ToolPolicyOverride {
    fn from(policy: ToolPolicy) -> Self {
        Self {
            risk: Some(policy.risk),
            approval: Some(policy.approval),
            timeout: Some(policy.timeout),
            sensitive_params: Some(policy.sensitive_params),
            rate_limit: Some(policy.rate_limit),
            grants: Some(policy.grants),
        }
    }
}

/// Tracks per-tool call timestamps for rate limiting within a single agent turn.
pub struct RateLimiter {
    /// Tool name → list of call timestamps (within the sliding window)
    calls: HashMap<String, Vec<std::time::Instant>>,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl RateLimiter {
    pub fn new() -> Self {
        Self {
            calls: HashMap::new(),
        }
    }

    /// Check if a tool call is allowed under its rate limit.
    /// Returns Ok(()) if allowed, Err(message) if rate limited.
    pub fn check(&mut self, tool_name: &str, limit: u32) -> Result<(), String> {
        // A limit of 0 means the tool is disabled outright — block without
        // touching `timestamps` (which may be empty and would panic on `.first()`).
        if limit == 0 {
            return Err(format!(
                "Rate limited: {tool_name} has rate_limit=0 (disabled)."
            ));
        }

        let now = std::time::Instant::now();
        let window = Duration::from_secs(60);

        let timestamps = self.calls.entry(tool_name.to_string()).or_default();

        // Prune expired entries
        timestamps.retain(|t| now.duration_since(*t) < window);

        if timestamps.len() >= limit as usize {
            // Safe: we guarded limit > 0 above, and len >= limit implies len >= 1.
            let oldest = timestamps.first().expect("non-empty per limit > 0 guard");
            let retry_after = window.saturating_sub(now.duration_since(*oldest));
            return Err(format!(
                "Rate limited: {} exceeded {limit} calls/minute. Retry in {}s.",
                tool_name,
                retry_after.as_secs()
            ));
        }

        timestamps.push(now);
        Ok(())
    }

    /// Count a call admitted `age` ago, e.g. by the same turn before an
    /// executor restart, so a resumed turn keeps the same sliding window.
    pub fn record_past(&mut self, tool_name: &str, age: Duration) {
        let now = std::time::Instant::now();
        let at = now.checked_sub(age).unwrap_or(now);
        let timestamps = self.calls.entry(tool_name.to_string()).or_default();
        timestamps.push(at);
        timestamps.sort();
    }
}

/// How a tool's definition is presented to the LLM.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresentationMode {
    /// Full name, description, and parameter schema
    #[default]
    Full,
    /// Name + first sentence of description, parameter names only (no descriptions)
    Brief,
    /// Name only — no description, minimal schema. Agent must use describe_tool to learn more.
    Summary,
    /// Not sent to LLM at all
    Hidden,
}

/// Controls how tool definitions are presented to the LLM.
///
/// Each tool resolves to a `PresentationMode` via: exact name match → glob prefix match → default.
/// Profiles are defined in config and referenced by agents, presets, or sessions.
#[derive(Clone, Debug)]
pub struct ToolProfile {
    pub default_mode: PresentationMode,
    pub tool_modes: HashMap<String, PresentationMode>,
}

impl Default for ToolProfile {
    fn default() -> Self {
        Self {
            default_mode: PresentationMode::Full,
            tool_modes: HashMap::new(),
        }
    }
}

impl ToolProfile {
    /// Resolve the presentation mode for a tool by name.
    /// Priority: exact match → glob prefix match (e.g., `"filesystem__*"`) → default.
    pub fn resolve_mode(&self, tool_name: &str) -> &PresentationMode {
        // Exact match
        if let Some(mode) = self.tool_modes.get(tool_name) {
            return mode;
        }
        // Glob prefix match: "namespace__*" matches "namespace__anything"
        for (pattern, mode) in &self.tool_modes {
            if let Some(prefix) = pattern.strip_suffix("__*")
                && tool_name.starts_with(prefix)
                && tool_name[prefix.len()..].starts_with("__")
            {
                return mode;
            }
        }
        &self.default_mode
    }

    /// Transform a tool definition according to its presentation mode.
    /// Returns None for Hidden tools.
    pub fn apply(&self, def: &ToolDefinition) -> Option<ToolDefinition> {
        match self.resolve_mode(&def.name) {
            PresentationMode::Full => Some(def.clone()),
            PresentationMode::Brief => Some(ToolDefinition {
                name: def.name.clone(),
                description: first_sentence(&def.description),
                parameters: strip_param_descriptions(&def.parameters),
                strict: def.strict,
            }),
            PresentationMode::Summary => Some(ToolDefinition {
                name: def.name.clone(),
                description: String::new(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
                // Summary collapses the schema; strict has nothing left
                // to constrain, so drop the flag.
                strict: false,
            }),
            PresentationMode::Hidden => None,
        }
    }
}

/// Extract the first sentence from a description.
fn first_sentence(desc: &str) -> String {
    // Split on ". " or ".\n" to find first sentence
    if let Some(pos) = desc.find(". ").or_else(|| desc.find(".\n")) {
        desc[..=pos].to_string()
    } else {
        desc.to_string()
    }
}

/// Strip description fields from parameter properties, keeping only type and name info.
fn strip_param_descriptions(params: &Value) -> Value {
    let mut result = params.clone();
    if let Some(props) = result.get_mut("properties").and_then(|p| p.as_object_mut()) {
        for (_key, schema) in props.iter_mut() {
            if let Some(obj) = schema.as_object_mut() {
                obj.remove("description");
            }
        }
    }
    result
}

/// Reserved terminal action; the runtime handles it without executing a tool.
pub const NO_REPLY_TOOL: &str = "no_reply";

/// Persisted execution identity known by the server before a model call.
#[derive(Clone, Debug)]
pub struct ToolAttemptIdentity {
    pub attempt_id: String,
    pub execution_id: Option<String>,
}

/// Context provided by the runtime to tools during execution.
#[derive(Clone)]
pub struct ToolContext {
    /// Name of the agent currently executing
    pub agent_name: String,
    /// Host-resolved Living Agent identity. Retained reads check this key's
    /// current Active Write membership, never the peer-owned database handle.
    /// None supports legacy non-Living-Agent callers only.
    pub agent_identity: Option<crate::hosted_index::DbEntry>,
    // Persisted parent request identity; absent on non-turn callers.
    pub turn_request_id: Option<crate::session::TurnRequestId>,
    // Stable model-response call site, set by the runtime before dispatch.
    pub tool_call_key: Option<String>,
    /// Native attempt/branch, absent for non-persisted callers.
    pub turn_attempt: Option<ToolAttemptIdentity>,
    /// Exact tool invocation, filled by the runtime (never parsed from an opaque key).
    pub tool_call_site: Option<crate::session::worker_links::WorkerCallSite>,
    /// Runtime-owned capacity handle, populated for each turn's tool call.
    pub observation_yield: Option<crate::runtime::ObservationYield>,
    /// Current spawn depth (0 = root agent from bridge)
    pub call_depth: usize,
    /// Maximum allowed spawn depth
    pub max_call_depth: usize,
    /// Scoped tool set for this agent — narrowed transitively down the spawn tree
    pub tools: ScopedTools,
    /// Controls how tool definitions are presented to the LLM
    pub profile: ToolProfile,
    /// Stable for every turn in a session attached to Matrix.
    pub allow_no_reply: bool,
    /// A contracted spawn must observe empty model text, never fall back to tool output.
    pub require_final_reply: bool,
    /// Handle to the current session (for tools that need to write entries, e.g. compact)
    pub session: std::sync::Arc<tokio::sync::Mutex<crate::session::Session>>,
    /// Per-session active-extension set, used by `HookContext` to filter
    /// hook firing and by `ScopedTools` to hide tools owned by inactive
    /// extensions. Built by `Server::active_extensions_for` and threaded
    /// through `runtime::execute` from the calling agent worker.
    pub active_extensions: std::collections::HashSet<String>,
    /// Resolved capability grants for the tool currently executing.
    /// Populated by the runtime before each call with the config grants
    /// attenuated by the per-agent grant (see `Grants::attenuate`).
    pub grants: Grants,
    /// Session-wide capability ceiling from the session's meta. The outermost
    /// tier: attenuates every tool call by every agent in the session, above
    /// the agent-wide cap. "Private, no-network session" lives here.
    pub session_capabilities: Grants,
    /// Agent-wide capability ceiling from the running agent's config.
    /// The runtime attenuates *every* tool call by this, regardless of which
    /// tool reaches the resource — the agent-level chokepoint.
    pub agent_capabilities: Grants,
    /// Per-tool grant overrides from the running agent's config.
    /// The runtime attenuates the tool's resolved policy grants by the grant
    /// for the currently-executing tool when building each call's `grants`.
    pub agent_grants: HashMap<String, Grants>,
    /// The execution host for sandboxed capability requests.
    /// Tools go through the host for system access (shell, HTTP, filesystem)
    /// rather than calling OS APIs directly. Defaults to [`NativeToolHost`].
    pub host: Arc<dyn ToolHost>,
    /// Handle to the running `RoutineEngine`, threaded from `Server` at
    /// context construction. Tools that mutate schedules resync the live
    /// heap through this after a committed write. `None` under `--print`
    /// (no engine running) and in tests.
    pub routine_engine: Option<Arc<crate::routine::RoutineEngine>>,
    /// Absolute observation deadline for the current `job_wait` call, set by
    /// the runtime. A resumed wait keeps its original deadline across a
    /// restart instead of starting a new relative timeout.
    pub observation_deadline: Option<chrono::DateTime<chrono::Utc>>,
    /// Execution deadline set per call by the runtime, so a tool can stop
    /// its work and report before the outer timeout drops the call.
    /// `None` means no policy deadline (also used outside a runtime turn).
    pub call_deadline: Option<tokio::time::Instant>,
    /// Configured execution ceiling, before elapsed time or reporting grace.
    pub call_timeout: Option<Duration>,
    /// User stop propagated to cooperative shell hosts for partial-output reporting.
    pub call_cancel: Option<crate::runtime::TurnCancel>,
}

impl ToolContext {
    pub(crate) fn set_tool_call_site(
        &mut self,
        sequence: u64,
        index: usize,
        call_id: &str,
        standalone_invocation: Option<&str>,
    ) {
        let invocation = match (&self.turn_request_id, &self.turn_attempt) {
            (Some(request), Some(attempt)) => Some((
                request.clone(),
                attempt.attempt_id.as_str(),
                attempt.execution_id.clone(),
            )),
            (None, None) => {
                standalone_invocation.map(|id| (crate::session::TurnRequestId::parse(id), id, None))
            }
            _ => None,
        };
        self.tool_call_site = invocation.map(|(request_id, attempt_id, execution_id)| {
            crate::session::worker_links::WorkerCallSite {
                request_id,
                attempt_id: attempt_id.into(),
                execution_id,
                agent: self.agent_name.clone(),
                model_sequence: sequence,
                call_index: index,
                call_id: call_id.into(),
            }
        });
    }

    /// Yield capacity only after submission/effects are complete. From here
    /// until return, the tool may only observe; the runtime reacquires outside
    /// the tool timeout before processing the result. No-op on non-turn callers.
    pub fn yield_for_observation(&self) {
        if let Some(observation) = &self.observation_yield {
            observation.yield_capacity();
        }
    }

    /// Mirror the terminal action into context budgeting and the model request.
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        let mut defs = self.tools.definitions(&self.profile);
        if let Some(contract) = &self.tools.output_contract {
            defs.push(ToolDefinition {
                name: crate::output_contract::FINISH.into(),
                description: "Submit the final object as the arguments of this sole call. Correct any validation error and retry.".into(),
                parameters: contract.schema().clone(),
                strict: false,
            });
        } else if self.allow_no_reply {
            defs.push(ToolDefinition {
                name: NO_REPLY_TOOL.into(),
                description: "End this turn without a final message. A normal final from a Matrix-origin turn reaches the room; a local-origin final stays local. Call only as a sole action with {} when you have nothing useful to add.".into(),
                parameters: serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false}),
                strict: false,
            });
        }
        defs
    }

    /// Read the resolved capability grants for the currently-executing tool.
    pub fn grants(&self) -> &Grants {
        &self.grants
    }

    /// Resolve the effective grants for a call to `tool_name`, given the tool's
    /// config-level policy grant. Attenuates through every tier
    /// (most-restrictive-wins, never widens): the policy grant is the ceiling,
    /// narrowed by the session-wide ceiling, then the agent-wide capability
    /// cap, then the per-tool agent override. The runtime calls this before
    /// each tool invocation.
    pub fn resolve_call_grants(&self, policy_grants: &Grants, tool_name: &str) -> Grants {
        policy_grants
            .attenuate(Some(&self.session_capabilities))
            .attenuate(Some(&self.agent_capabilities))
            .attenuate(self.agent_grants.get(tool_name))
    }

    /// Bound a durable child to the parent's current per-tool policy and grants.
    // spawn_worker has no restartable authority record in v1; exclude it.
    pub fn delegable_tool_ceilings(
        &self,
        policies: &ToolPolicyRegistry,
    ) -> std::collections::BTreeMap<String, Grants> {
        self.tools
            .permitted_names()
            .into_iter()
            .filter(|name| !matches!(name.as_str(), "spawn_worker" | "worker_send"))
            .filter_map(|name| {
                let tool = self.tools.get(&name)?;
                let policy = policies.resolve(tool.as_ref());
                Some((
                    name.clone(),
                    self.resolve_call_grants(&policy.grants, &name),
                ))
            })
            .collect()
    }

    /// Read-only retained evidence under this caller's session/source ceiling.
    /// References never grant access or execute an original tool.
    pub async fn history(&self) -> crate::extension::history::ScopedHistory {
        crate::extension::history::ScopedHistory::new(
            self.session.lock().await.database().clone(),
            self.agent_name.clone(),
            self.agent_identity.clone(),
            self.tools.clone(),
            self.active_extensions.clone(),
        )
    }

    /// Access the execution host for sandboxed capability requests.
    pub fn host(&self) -> &dyn ToolHost {
        self.host.as_ref()
    }
}

/// Typed failure mode for a tool execution.
///
/// Variants distinguish transport failure, invalid input, denied approval,
/// and operation failure in the result returned to the model. The runtime
/// does not automatically repeat a failed call: its effect may have completed.
///
/// Tools returning plain `String` errors are converted to `ToolError::Execution`
/// via `From<String>`, so migrating a tool to a more specific variant is
/// always opt-in.
#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    /// The tool didn't produce a result before its configured timeout.
    /// Tools may emit this for internal deadlines. The runtime also enforces
    /// an outer timeout; neither timeout proves that no effect occurred.
    #[error("tool timed out after {secs}s")]
    Timeout {
        /// Seconds the tool was allowed before being cut off.
        secs: u64,
    },

    /// The user (or approval gate) rejected the tool call. Not retryable.
    #[error("tool approval denied")]
    ApprovalDenied,

    /// Network-level failure (HTTP, DNS, TLS). A later call might succeed,
    /// but a lost reply may follow a completed effect. Not automatically retried.
    #[error("network error: {0}")]
    Network(String),

    /// The LLM supplied arguments that didn't match the tool's schema or
    /// semantic expectations. Not retryable without new arguments; surfaces
    /// to the model so it can correct its call.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// The tool ran but the operation itself failed (shell nonzero exit,
    /// MCP `isError: true`, filesystem permission denied, etc). Not
    /// transparently retryable.
    #[error("{0}")]
    Execution(String),
}

impl From<String> for ToolError {
    fn from(s: String) -> Self {
        ToolError::Execution(s)
    }
}

impl From<&str> for ToolError {
    fn from(s: &str) -> Self {
        ToolError::Execution(s.to_string())
    }
}

impl ToolError {
    /// True for errors where a later call might succeed, not a guarantee that
    /// repeating an effect is safe or permission for automatic resubmission.
    pub fn is_retryable(&self) -> bool {
        matches!(self, ToolError::Timeout { .. } | ToolError::Network(_))
    }
}

/// Tool output that may require intact delivery of native structured JSON.
pub struct ToolOutput {
    pub(crate) text: String,
    pub(crate) structured: bool,
}

impl From<String> for ToolOutput {
    fn from(text: String) -> Self {
        Self {
            text,
            structured: false,
        }
    }
}

impl ToolOutput {
    pub(crate) fn artifact(text: String) -> Self {
        Self {
            text,
            structured: true,
        }
    }
}

/// A tool that can be invoked by the LLM during a ReAct loop.
///
/// Tools are object-safe via boxed futures. Implement this trait to add
/// new capabilities to the agent.
pub trait Tool: Send + Sync {
    /// Static metadata: name, description, JSON Schema parameters.
    fn descriptor(&self) -> ToolDescriptor;

    /// Execute the tool with the given arguments and runtime context.
    fn execute<'a>(
        &'a self,
        arguments: Value,
        ctx: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<String, ToolError>> + Send + 'a>>;

    /// Execute with the host-selected context edit capability, if any.
    fn execute_in_turn<'a>(
        &'a self,
        arguments: Value,
        ctx: &'a ToolContext,
        _compact: Option<&'a dyn crate::session::CompactToolScope>,
    ) -> Pin<Box<dyn Future<Output = Result<String, ToolError>> + Send + 'a>> {
        self.execute(arguments, ctx)
    }

    /// Execute for the runtime, retaining native artifact provenance when available.
    fn execute_with_output<'a>(
        &'a self,
        arguments: Value,
        ctx: &'a ToolContext,
        compact: Option<&'a dyn crate::session::CompactToolScope>,
    ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + 'a>> {
        Box::pin(async move {
            self.execute_in_turn(arguments, ctx, compact)
                .await
                .map(Into::into)
        })
    }

    /// Default policy for this tool. Config overrides merge into it field by field.
    /// Built-in tools override this with sensible defaults (e.g., shell → High/Always/no deadline).
    /// Config-level policy always takes precedence.
    fn default_policy(&self) -> ToolPolicy {
        ToolPolicy::default()
    }

    /// Whether this tool's parameter schema satisfies OpenAI strict-mode
    /// rules: every declared property listed in `required`, every nested
    /// object closed with `additionalProperties: false`, no unsupported
    /// keywords. Default false. Override to true on tools whose schemas
    /// already match. MCP tools never opt in — third-party schemas can't be
    /// assumed strict-compatible.
    fn strict_schema(&self) -> bool {
        false
    }
}

/// Information about a tool call presented to the user for approval.
#[derive(Clone, Debug)]
pub struct ToolApprovalInfo {
    pub name: String,
    /// Redacted display version of the arguments
    pub arguments_display: String,
    pub risk_level: RiskLevel,
}

/// Serializable tool definition for sending to the LLM
#[derive(Clone, Debug, PartialEq, serde::Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    /// True when the schema is OpenAI-strict-compatible and the wire
    /// format should set `strict: true`. Sourced from [`Tool::strict_schema`].
    /// Reset to false by [`ToolProfile::apply`] for Summary/Hidden modes
    /// where the params are stripped.
    pub strict: bool,
}

/// Resolves effective policy for tools: config overrides > tool defaults.
pub struct ToolPolicyRegistry {
    overrides: HashMap<String, ToolPolicyOverride>,
}

impl ToolPolicyRegistry {
    pub fn new(overrides: HashMap<String, ToolPolicyOverride>) -> Self {
        Self { overrides }
    }

    pub fn empty() -> Self {
        Self {
            overrides: HashMap::new(),
        }
    }

    /// Get the effective policy for a tool: tool defaults with configured fields applied.
    pub fn resolve(&self, tool: &dyn Tool) -> ToolPolicy {
        let desc = tool.descriptor();
        let policy = tool.default_policy();
        match self.overrides.get(&desc.name) {
            Some(overrides) => overrides.apply(policy),
            None => policy,
        }
    }
}

/// One row in the ToolRegistry: the tool itself plus the extension that
/// contributed it (`None` for MCP-loaded tools, which don't yet flow
/// through the extension hub).
pub struct RegistryEntry {
    pub tool: std::sync::Arc<dyn Tool>,
    pub owner: Option<&'static str>,
}

impl RegistryEntry {
    pub fn descriptor(&self) -> ToolDescriptor {
        self.tool.descriptor()
    }
}

/// Registry of available tools. Holds `Arc<dyn Tool>` so the extension hub
/// can share ownership of each tool with the registry — built from the hub
/// at startup in `main.rs`. Owner attribution lets `ScopedTools` filter by
/// per-session active-extension set.
///
/// The registry is interior-mutable, so its contents grow over the peer's
/// lifetime: MCP servers start off the boot path and register their tools
/// whenever they finish. `pending_sources` names the namespaces that have
/// been announced but have not registered yet, so a lookup miss can be
/// answered with "still starting" instead of "no such tool".
pub struct ToolRegistry {
    tools: RwLock<Vec<RegistryEntry>>,
    pending_sources: RwLock<std::collections::HashSet<String>>,
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Debug-only sanity check on a `ToolDescriptor.parameters` value at
/// registration time. Catches the class of bug where a tool ships with
/// `parameters: json!({})` — technically a valid JSON Schema but
/// OpenRouter and likely others 400 with "schema must be a JSON
/// schema… got type null". A parameter-less tool should use
/// `{"type": "object", "properties": {}}` instead.
///
/// Off in release builds — the wire still rejects bad schemas, this
/// is just a louder failure mode in tests.
fn debug_assert_valid_parameters(desc: &ToolDescriptor) {
    debug_assert!(
        desc.parameters.is_object(),
        "tool {:?} registered with non-object parameters: {:?}",
        desc.name,
        desc.parameters,
    );
    debug_assert!(
        desc.parameters.get("type").is_some(),
        "tool {:?} registered with a parameters schema missing the `type` field: {} \
         — use `{{\"type\": \"object\", \"properties\": {{}}}}` for parameter-less tools",
        desc.name,
        desc.parameters,
    );
}

/// Debug-only check that a tool which opts into strict mode (via
/// [`Tool::strict_schema`]) actually has a strict-compatible schema:
/// root is `type: object`, every declared property listed in `required`,
/// `additionalProperties: false`, no unsupported keywords. Recurses
/// into nested object properties. Returns `Err(reason)` on violation.
///
/// Kept private; called from `register*` under `debug_assert!`.
fn validate_strict_schema(name: &str, params: &Value) -> Result<(), String> {
    fn check_object(path: &str, obj: &Value) -> Result<(), String> {
        let map = obj
            .as_object()
            .ok_or_else(|| format!("{path}: not an object"))?;
        let ty = map.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if ty != "object" {
            return Err(format!("{path}: expected type=object, got {ty:?}"));
        }
        match map.get("additionalProperties") {
            Some(Value::Bool(false)) => {}
            _ => {
                return Err(format!(
                    "{path}: strict mode requires `additionalProperties: false`"
                ));
            }
        }
        let empty_map = serde_json::Map::new();
        let props = map
            .get("properties")
            .and_then(|p| p.as_object())
            .unwrap_or(&empty_map);
        let required: Vec<&str> = map
            .get("required")
            .and_then(|r| r.as_array())
            .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        for key in props.keys() {
            if !required.iter().any(|r| r == key) {
                return Err(format!(
                    "{path}: property {key:?} missing from `required` \
                     (strict mode forbids optional properties)"
                ));
            }
        }
        // Recurse into nested object properties — array items get the
        // same treatment when they're objects.
        for (key, sub) in props.iter() {
            let sub_path = format!("{path}.{key}");
            let sub_type = sub.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if sub_type == "object" {
                check_object(&sub_path, sub)?;
            } else if sub_type == "array"
                && let Some(items) = sub.get("items")
                && items.get("type").and_then(|v| v.as_str()) == Some("object")
            {
                check_object(&format!("{sub_path}[]"), items)?;
            }
        }
        Ok(())
    }
    check_object(name, params)
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self {
            tools: RwLock::new(Vec::new()),
            pending_sources: RwLock::new(std::collections::HashSet::new()),
        }
    }

    pub fn register(&self, tool: impl Tool + 'static) {
        let desc = tool.descriptor();
        debug_assert_valid_parameters(&desc);
        if tool.strict_schema() {
            debug_assert!(
                validate_strict_schema(&desc.name, &desc.parameters).is_ok(),
                "tool {:?} opts into strict_schema but its parameters violate strict rules: {}",
                desc.name,
                validate_strict_schema(&desc.name, &desc.parameters).unwrap_err()
            );
        }
        self.tools
            .write()
            .expect("ToolRegistry lock poisoned")
            .push(RegistryEntry {
                tool: std::sync::Arc::new(tool),
                owner: None,
            });
    }

    pub fn register_boxed(&self, tool: Box<dyn Tool>) {
        let desc = tool.descriptor();
        debug_assert_valid_parameters(&desc);
        if tool.strict_schema() {
            debug_assert!(
                validate_strict_schema(&desc.name, &desc.parameters).is_ok(),
                "tool {:?} opts into strict_schema but its parameters violate strict rules: {}",
                desc.name,
                validate_strict_schema(&desc.name, &desc.parameters).unwrap_err()
            );
        }
        self.tools
            .write()
            .expect("ToolRegistry lock poisoned")
            .push(RegistryEntry {
                tool: std::sync::Arc::from(tool),
                owner: None,
            });
    }

    /// Register an already-Arc-wrapped tool with an optional owner.
    ///
    /// # Invariant
    /// This is a linear-scan push — it does **not** check for duplicate names.
    /// Re-registering the same name would silently shadow the earlier entry
    /// (the first match wins at lookup time, but both remain in the vec).
    /// Callers are responsible for ensuring names are unique across all
    /// registrants (extensions, MCP servers, and builtins).
    pub fn register_arc_owned(&self, tool: std::sync::Arc<dyn Tool>, owner: Option<&'static str>) {
        let desc = tool.descriptor();
        debug_assert_valid_parameters(&desc);
        if tool.strict_schema() {
            debug_assert!(
                validate_strict_schema(&desc.name, &desc.parameters).is_ok(),
                "tool {:?} opts into strict_schema but its parameters violate strict rules: {}",
                desc.name,
                validate_strict_schema(&desc.name, &desc.parameters).unwrap_err()
            );
        }
        self.tools
            .write()
            .expect("ToolRegistry lock poisoned")
            .push(RegistryEntry { tool, owner });
    }

    pub fn is_empty(&self) -> bool {
        self.tools
            .read()
            .expect("ToolRegistry lock poisoned")
            .is_empty()
    }

    /// Look up a tool by name
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools
            .read()
            .expect("ToolRegistry lock poisoned")
            .iter()
            .find(|e| e.tool.descriptor().name == name)
            .map(|e| e.tool.clone())
    }

    /// Owner extension of a tool, if any. `None` for MCP/un-attributed.
    pub fn owner_of(&self, name: &str) -> Option<&'static str> {
        self.tools
            .read()
            .expect("ToolRegistry lock poisoned")
            .iter()
            .find(|e| e.tool.descriptor().name == name)
            .and_then(|e| e.owner)
    }

    /// Announce that `source` will contribute tools under the `source__*`
    /// namespace but has not registered them yet. Paired with
    /// [`Self::finish_pending_source`], which every announcement reaches
    /// exactly once — on success, on failure, and on timeout alike.
    pub fn announce_pending_source(&self, source: &str) {
        self.pending_sources
            .write()
            .expect("ToolRegistry pending_sources lock poisoned")
            .insert(source.to_string());
    }

    /// Retire an announcement made by [`Self::announce_pending_source`].
    pub fn finish_pending_source(&self, source: &str) {
        self.pending_sources
            .write()
            .expect("ToolRegistry pending_sources lock poisoned")
            .remove(source);
    }

    /// The still-loading source a missing tool name would have come from,
    /// if any. Splits on the `__` namespace separator, so
    /// `"filesystem__read_file"` resolves to `"filesystem"`.
    ///
    /// Callers use this to tell "not loaded *yet*" apart from "no such
    /// tool" — the two are indistinguishable from a bare lookup miss once
    /// tool registration is asynchronous.
    pub fn pending_source_for(&self, tool_name: &str) -> Option<String> {
        let (source, _) = tool_name.split_once("__")?;
        let pending = self
            .pending_sources
            .read()
            .expect("ToolRegistry pending_sources lock poisoned");
        pending.contains(source).then(|| source.to_string())
    }
}

/// Check if a tool name matches an allowlist pattern.
///
/// Supports exact matches and glob-style `prefix__*` patterns.
/// `"filesystem__*"` matches `"filesystem__read_file"` but not
/// `"filesystemx"`. The `__` separator mirrors the MCP namespacing used
/// in `mcp::server::discover_and_wrap_tools` and the Anthropic Agent SDK
/// convention (`mcp__server__tool`).
fn pattern_matches(pattern: &str, tool_name: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix("__*") {
        tool_name.starts_with(prefix) && tool_name[prefix.len()..].starts_with("__")
    } else {
        pattern == tool_name
    }
}

/// Check if a tool name is allowed by any pattern in the allowlist.
fn is_allowed_by(allowed: &[String], tool_name: &str) -> bool {
    allowed.iter().any(|p| pattern_matches(p, tool_name))
}

/// Owned, narrowable view of the tool registry.
///
/// Carries an Arc to the full registry plus an optional allowlist.
/// Allowlist entries can be exact names or glob patterns (`"filesystem__*"`).
/// With no allowlist, `worker_send` is still excluded.
/// Narrowing via `narrow()` produces a new ScopedTools with a tighter allowlist,
/// enabling transitive tool restriction down the agent spawn tree.
///
/// `active_extensions` adds a per-session filter layered on top: a tool
/// whose `owner` extension isn't in the active set is hidden, *unless*
/// the tool has no owner (MCP / direct registration) — those are always
/// available because they're not subject to the extension lifecycle.
#[derive(Clone)]
pub struct ScopedTools {
    registry: Arc<ToolRegistry>,
    allowed: Option<Vec<String>>,
    active_extensions: Option<std::collections::HashSet<String>>,
    matrix_history: bool,
    /// Only the current Directive can supply this action. Never inherit it in narrow().
    pub(crate) output_contract: Option<crate::output_contract::Contract>,
}

impl ScopedTools {
    pub fn new(registry: Arc<ToolRegistry>, allowed: Option<Vec<String>>) -> Self {
        Self {
            registry,
            allowed,
            active_extensions: None,
            matrix_history: false,
            output_contract: None,
        }
    }

    pub(crate) fn with_matrix_history(mut self, enabled: bool) -> Self {
        self.matrix_history = enabled;
        self
    }

    pub(crate) fn permits_matrix_history(&self) -> bool {
        self.matrix_history
            && self.allowed.as_ref().is_none_or(|allowed| {
                is_allowed_by(allowed, crate::session::fixed_call::MATRIX_HISTORY_TOOL)
            })
    }

    /// Apply a per-session active-extension filter. Tools owned by an
    /// extension not in `active` are hidden from `definitions` / `get`.
    /// Tools without an owner (MCP, etc.) pass regardless. Passing
    /// `None` clears the filter.
    pub fn with_active_extensions(
        mut self,
        active: Option<std::collections::HashSet<String>>,
    ) -> Self {
        self.active_extensions = active;
        self
    }

    /// Apply current revocations without widening an existing extension ceiling.
    pub(crate) fn narrow_active_extensions(
        mut self,
        active: std::collections::HashSet<String>,
    ) -> Self {
        self.active_extensions = Some(match self.active_extensions {
            Some(ceiling) => ceiling.intersection(&active).cloned().collect(),
            None => active,
        });
        self
    }

    fn passes_extension_filter(&self, owner: Option<&'static str>) -> bool {
        match (&self.active_extensions, owner) {
            (None, _) => true,
            (Some(_), None) => true, // un-attributed (MCP / direct) — always allowed
            (Some(active), Some(o)) => active.contains(o),
        }
    }

    /// Narrow this scope further for a child agent.
    ///
    /// Returns a new ScopedTools whose allowlist is the intersection of
    /// this scope's allowlist and the child's allowed_tools.
    ///
    /// For glob patterns, a child entry is kept if the parent allows it
    /// (either by exact match or by a parent glob that covers it).
    /// For exact names, both parent and child must allow the tool.
    pub fn narrow(&self, child_allowed: Option<&[String]>) -> Self {
        let narrowed = match (&self.allowed, child_allowed) {
            (None, None) => None,
            (None, Some(c)) => Some(
                c.iter()
                    .filter(|name| self.permits_name(name))
                    .cloned()
                    .collect(),
            ),
            (Some(p), None) => Some(p.clone()),
            (Some(parent), Some(child)) => {
                // Keep child entries that are covered by at least one parent pattern.
                // For glob entries in child, expand them against the registry to find
                // concrete tool names, then intersect with parent.
                let mut result: Vec<String> = Vec::new();
                for child_pattern in child {
                    if child_pattern.ends_with("__*") {
                        // Child glob: expand to matching registry tools, keep if parent allows
                        for entry in self
                            .registry
                            .tools
                            .read()
                            .expect("ToolRegistry lock poisoned")
                            .iter()
                        {
                            let name = entry.descriptor().name;
                            if pattern_matches(child_pattern, &name)
                                && is_allowed_by(parent, &name)
                                && !result.contains(&name)
                            {
                                result.push(name);
                            }
                        }
                    } else {
                        // Exact name: keep if parent allows it
                        if is_allowed_by(parent, child_pattern) && !result.contains(child_pattern) {
                            result.push(child_pattern.clone());
                        }
                    }
                }
                Some(result)
            }
        };
        Self {
            registry: self.registry.clone(),
            allowed: narrowed,
            active_extensions: self.active_extensions.clone(),
            matrix_history: false,
            output_contract: None,
        }
    }

    // Pin a concrete name set for a durable child. New MCP tools and newly
    // activated extensions must not appear merely because the executor restarted.
    pub fn permitted_names(&self) -> Vec<String> {
        let mut names: Vec<_> = self
            .definitions(&ToolProfile::default())
            .into_iter()
            .map(|definition| definition.name)
            .collect();
        names.sort();
        names.dedup();
        names
    }

    fn permits_name(&self, name: &str) -> bool {
        match &self.allowed {
            None => name != "worker_send",
            Some(allowed) => is_allowed_by(allowed, name),
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.permits_matrix_history()
            && self
                .registry
                .tools
                .read()
                .expect("ToolRegistry lock poisoned")
                .iter()
                .filter(|e| self.permits_name(&e.tool.descriptor().name))
                .all(|e| !self.passes_extension_filter(e.owner))
    }

    pub fn definitions(&self, profile: &ToolProfile) -> Vec<ToolDefinition> {
        self.registry
            .tools
            .read()
            .expect("ToolRegistry lock poisoned")
            .iter()
            .filter(|e| self.passes_extension_filter(e.owner))
            .map(|e| (e.tool.descriptor(), e.tool.strict_schema()))
            .filter(|(desc, _)| self.permits_name(&desc.name))
            .filter(|(desc, _)| {
                !self.permits_matrix_history()
                    || desc.name != crate::session::fixed_call::MATRIX_HISTORY_TOOL
            })
            .chain(self.permits_matrix_history().then(|| {
                let tool = crate::tools::MatrixHistory;
                (tool.descriptor(), tool.strict_schema())
            }))
            .filter_map(|(desc, strict)| {
                let def = ToolDefinition {
                    name: desc.name,
                    description: desc.description,
                    parameters: desc.parameters,
                    strict,
                };
                profile.apply(&def)
            })
            .collect()
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        if self.permits_matrix_history() && name == crate::session::fixed_call::MATRIX_HISTORY_TOOL
        {
            return Some(Arc::new(crate::tools::MatrixHistory));
        }
        if !self.permits_name(name) {
            return None;
        }
        if !self.passes_extension_filter(self.registry.owner_of(name)) {
            return None;
        }
        self.registry.get(name)
    }

    /// Extension owning this tool, for live revocation checks at execution.
    pub(crate) fn owner_of(&self, name: &str) -> Option<&'static str> {
        if self.permits_matrix_history() && name == crate::session::fixed_call::MATRIX_HISTORY_TOOL
        {
            return None;
        }
        self.registry.owner_of(name)
    }

    /// The still-loading source a [`Self::get`] miss would have come from.
    /// Delegates to [`ToolRegistry::pending_source_for`]; the allowlist and
    /// extension filters are deliberately not applied, because a name the
    /// scope would reject is still better explained as "not loaded yet"
    /// than as "no such tool" — both end in the same refusal either way.
    pub fn pending_source_for(&self, tool_name: &str) -> Option<String> {
        self.registry.pending_source_for(tool_name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_send_requires_opt_in_and_cannot_be_added_by_narrowing() {
        let registry = Arc::new(ToolRegistry::new());
        registry.register_arc_owned(
            Arc::new(crate::tools::WorkerSend {
                server: crate::instance::ServerSlot::default(),
            }),
            Some("core"),
        );
        let send = ["worker_send".to_string()];
        let omitted = ScopedTools::new(registry.clone(), None);
        let opted_in = ScopedTools::new(registry, Some(send.to_vec()));

        for hidden in [
            omitted.clone(),
            omitted.narrow(None),
            omitted.narrow(Some(&send)),
            opted_in.narrow(Some(&[])),
            opted_in
                .clone()
                .with_active_extensions(Some(Default::default())),
        ] {
            assert!(hidden.get("worker_send").is_none());
            assert!(hidden.permitted_names().is_empty());
            assert!(hidden.is_empty());
        }

        omitted.registry.register(crate::tools::GetTime);
        assert!(omitted.get("get_time").is_some());
        assert_eq!(omitted.permitted_names(), ["get_time"]);
        let inherited = omitted.narrow(Some(&[
            "filesystem__*".into(),
            "get_time".into(),
            "worker_send".into(),
        ]));
        assert!(inherited.permits_name("filesystem__read"));
        assert!(inherited.permits_name("get_time"));
        assert!(!inherited.permits_name("worker_send"));

        for visible in [
            opted_in.narrow(None),
            opted_in.narrow(Some(&send)),
            opted_in,
        ] {
            assert!(visible.get("worker_send").is_some());
            assert_eq!(visible.permitted_names(), send);
            assert!(!visible.is_empty());
        }
    }

    #[test]
    fn matrix_history_opt_in_does_not_hide_same_named_registry_tool() {
        let registry = Arc::new(ToolRegistry::new());
        registry.register(crate::tools::MatrixHistory);
        let name = crate::session::fixed_call::MATRIX_HISTORY_TOOL;
        let registered = registry.get(name).unwrap();
        let ordinary = ScopedTools::new(registry, None);
        assert!(!ordinary.is_empty());
        assert!(Arc::ptr_eq(&ordinary.get(name).unwrap(), &registered));
        assert_eq!(ordinary.definitions(&ToolProfile::default()).len(), 1);

        let opted_in = ordinary.with_matrix_history(true);
        assert!(!Arc::ptr_eq(&opted_in.get(name).unwrap(), &registered));
        assert_eq!(opted_in.definitions(&ToolProfile::default()).len(), 1);
    }

    #[test]
    fn test_profile_resolve_exact_match() {
        let profile = ToolProfile {
            default_mode: PresentationMode::Full,
            tool_modes: HashMap::from([("shell".to_string(), PresentationMode::Hidden)]),
        };
        assert_eq!(profile.resolve_mode("shell"), &PresentationMode::Hidden);
        assert_eq!(profile.resolve_mode("recall"), &PresentationMode::Full);
    }

    #[test]
    fn test_profile_resolve_glob_prefix() {
        let profile = ToolProfile {
            default_mode: PresentationMode::Full,
            tool_modes: HashMap::from([("filesystem__*".to_string(), PresentationMode::Summary)]),
        };
        assert_eq!(
            profile.resolve_mode("filesystem__read_file"),
            &PresentationMode::Summary
        );
        assert_eq!(
            profile.resolve_mode("filesystem__write_file"),
            &PresentationMode::Summary
        );
        // Not matching — no `__` separator after prefix
        assert_eq!(profile.resolve_mode("filesystemx"), &PresentationMode::Full);
        assert_eq!(profile.resolve_mode("github__pr"), &PresentationMode::Full);
    }

    #[test]
    fn test_profile_apply_full() {
        let profile = ToolProfile::default();
        let def = ToolDefinition {
            name: "shell".to_string(),
            description: "Execute a shell command. Dangerous.".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {"cmd": {"type": "string", "description": "The command"}}}),
            strict: false,
        };
        let result = profile.apply(&def).unwrap();
        assert_eq!(result.description, def.description);
    }

    #[test]
    fn test_profile_apply_brief() {
        let profile = ToolProfile {
            default_mode: PresentationMode::Brief,
            tool_modes: HashMap::new(),
        };
        let def = ToolDefinition {
            name: "shell".to_string(),
            description: "Execute a shell command. This is dangerous and should be used carefully."
                .to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {"cmd": {"type": "string", "description": "The command to run"}}}),
            strict: false,
        };
        let result = profile.apply(&def).unwrap();
        assert_eq!(result.description, "Execute a shell command.");
        // Parameter description should be stripped
        assert!(
            result.parameters["properties"]["cmd"]
                .get("description")
                .is_none()
        );
        // But type should remain
        assert_eq!(result.parameters["properties"]["cmd"]["type"], "string");
    }

    #[test]
    fn test_profile_apply_summary() {
        let profile = ToolProfile {
            default_mode: PresentationMode::Summary,
            tool_modes: HashMap::new(),
        };
        let def = ToolDefinition {
            name: "shell".to_string(),
            description: "Execute a command".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {"cmd": {"type": "string"}}}),
            strict: false,
        };
        let result = profile.apply(&def).unwrap();
        assert_eq!(result.name, "shell");
        assert!(result.description.is_empty());
        assert!(
            result.parameters["properties"]
                .as_object()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn test_profile_apply_hidden() {
        let profile = ToolProfile {
            default_mode: PresentationMode::Hidden,
            tool_modes: HashMap::new(),
        };
        let def = ToolDefinition {
            name: "shell".to_string(),
            description: "Execute a command".to_string(),
            parameters: serde_json::json!({}),
            strict: false,
        };
        assert!(profile.apply(&def).is_none());
    }

    #[test]
    fn test_first_sentence() {
        assert_eq!(first_sentence("Hello world. More text."), "Hello world.");
        assert_eq!(first_sentence("No period here"), "No period here");
        assert_eq!(first_sentence("End.\nNew line."), "End.");
    }

    #[test]
    fn test_pattern_matches_exact() {
        assert!(pattern_matches("shell", "shell"));
        assert!(!pattern_matches("shell", "shell2"));
        assert!(!pattern_matches("shell", "shel"));
    }

    #[test]
    fn test_pattern_matches_glob() {
        assert!(pattern_matches("filesystem__*", "filesystem__read_file"));
        assert!(pattern_matches("filesystem__*", "filesystem__write"));
        // Must have `__` separator after the prefix
        assert!(!pattern_matches("filesystem__*", "filesystemx"));
        assert!(!pattern_matches("filesystem__*", "filesystem"));
        // Different namespace
        assert!(!pattern_matches("filesystem__*", "github__pr"));
    }

    #[test]
    fn test_is_allowed_by() {
        let allowed = vec!["shell".to_string(), "filesystem__*".to_string()];
        assert!(is_allowed_by(&allowed, "shell"));
        assert!(is_allowed_by(&allowed, "filesystem__read_file"));
        assert!(is_allowed_by(&allowed, "filesystem__write"));
        assert!(!is_allowed_by(&allowed, "web_fetch"));
        assert!(!is_allowed_by(&allowed, "filesystemx"));
    }

    #[test]
    fn test_rate_limiter_allows_within_limit() {
        let mut rl = RateLimiter::new();
        assert!(rl.check("shell", 3).is_ok());
        assert!(rl.check("shell", 3).is_ok());
        assert!(rl.check("shell", 3).is_ok());
        // 4th call exceeds limit of 3
        assert!(rl.check("shell", 3).is_err());
    }

    #[test]
    fn test_rate_limiter_independent_tools() {
        let mut rl = RateLimiter::new();
        assert!(rl.check("shell", 1).is_ok());
        assert!(rl.check("shell", 1).is_err());
        // Different tool has its own counter
        assert!(rl.check("web_fetch", 1).is_ok());
    }

    #[test]
    fn test_rate_limiter_zero_limit_blocks_without_panic() {
        // Regression: limit=0 previously called timestamps.first().unwrap() on
        // an empty vec and panicked. Should return an error cleanly.
        let mut rl = RateLimiter::new();
        let err = rl.check("shell", 0).unwrap_err();
        assert!(err.contains("disabled"), "unexpected error: {err}");
    }
}

#[cfg(test)]
mod policy_override_tests {
    use super::*;

    #[test]
    fn approval_only_preserves_every_other_policy_field() {
        let grants: Grants = serde_yaml::from_str("shell: {allow: []}").unwrap();
        let base = ToolPolicy {
            risk: RiskLevel::High,
            approval: ApprovalRequirement::Always,
            timeout: Some(7),
            sensitive_params: vec!["secret".into()],
            rate_limit: Some(3),
            grants,
        };
        let overrides: ToolPolicyOverride = serde_yaml::from_str("approval: never").unwrap();
        let effective = overrides.apply(base.clone());
        assert_eq!(effective.approval, ApprovalRequirement::Never);
        assert_eq!(effective.risk, base.risk);
        assert_eq!(effective.timeout, base.timeout);
        assert_eq!(effective.sensitive_params, base.sensitive_params);
        assert_eq!(effective.rate_limit, base.rate_limit);
        assert_eq!(effective.grants, base.grants);
    }

    #[test]
    fn omitted_null_and_explicit_fields_survive_yaml_and_json_roundtrips() {
        for text in [
            "{}",
            "timeout: null\nrate_limit: null",
            "timeout: 12\nrate_limit: 0",
        ] {
            let overrides: ToolPolicyOverride = serde_yaml::from_str(text).unwrap();
            for copy in [
                serde_yaml::from_str::<ToolPolicyOverride>(
                    &serde_yaml::to_string(&overrides).unwrap(),
                )
                .unwrap(),
                serde_json::from_str::<ToolPolicyOverride>(
                    &serde_json::to_string(&overrides).unwrap(),
                )
                .unwrap(),
            ] {
                let base = ToolPolicy {
                    rate_limit: Some(5),
                    ..Default::default()
                };
                let effective = copy.apply(base);
                assert_eq!(
                    effective.timeout,
                    match text {
                        "{}" => Some(60),
                        t if t.contains("null") => None,
                        _ => Some(12),
                    }
                );
                assert_eq!(
                    effective.rate_limit,
                    match text {
                        "{}" => Some(5),
                        t if t.contains("null") => None,
                        _ => Some(0),
                    }
                );
            }
        }
        let explicit: ToolPolicyOverride = serde_yaml::from_str("risk: medium\napproval: always\ntimeout: 9\nsensitive_params: []\nrate_limit: 2\ngrants: {shell: {allow: []}}").unwrap();
        let effective = explicit.apply(ToolPolicy::default());
        assert_eq!(effective.risk, RiskLevel::Medium);
        assert_eq!(effective.approval, ApprovalRequirement::Always);
        assert_eq!(effective.timeout, Some(9));
        assert!(effective.sensitive_params.is_empty());
        assert_eq!(effective.rate_limit, Some(2));
        assert_eq!(
            effective.grants.shell.unwrap().allow.entries(),
            Some([].as_slice())
        );
    }

    #[test]
    fn approval_only_overrides_preserve_representative_builtin_defaults() {
        let tools: Vec<Box<dyn Tool>> = vec![
            Box::new(crate::tools::ShellExec),
            Box::new(crate::tools::WriteFile),
            Box::new(crate::tools::ReadFile),
            Box::new(crate::tools::WebFetch),
        ];
        for tool in tools {
            let base = tool.default_policy();
            let registry = ToolPolicyRegistry::new(HashMap::from([(
                tool.descriptor().name,
                serde_yaml::from_str("approval: never").unwrap(),
            )]));
            let effective = registry.resolve(tool.as_ref());
            assert_eq!(effective.timeout, base.timeout);
            assert_eq!(effective.risk, base.risk);
            assert_eq!(effective.grants, base.grants);
            assert_eq!(effective.sensitive_params, base.sensitive_params);
            assert_eq!(effective.rate_limit, base.rate_limit);
        }
    }
}
