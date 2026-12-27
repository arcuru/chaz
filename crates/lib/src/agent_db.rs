//! Agent DB primitive.
//!
//! An `AgentDb` is an eidetica `Database` owned by a per-agent `PrivateKey`.
//! Administration creates or imports agents; startup discovers their hosted DBs.
//! Whoever holds the key hosts the agent.
//!
//! Well-known stores inside each Agent DB:
//! - `config`  (DocStore) — serializable agent definition mirroring `AgentConfig`
//! - `memory`  (Table<MemoryEntry>) — legacy self memory / existing bank references
//! - `meta`    (DocStore) — display name, description, capabilities, avatar
//! - `history` (Table<SessionHistoryEntry>) — sessions this agent participated in
//!
//! Config and display metadata each live in a versioned, atomic Doc under
//! `"value"`. The old JSON Text in that slot is still readable.

// Some read-side helpers are only exercised by tests / external integrations;
// allow dead_code to keep the API surface stable.
#![allow(dead_code)]

mod providers;
pub use providers::{ProviderRef, select_providers};

use crate::agent_record::Stored;
use crate::config::{AgentConfig, AgentPreset, WorkerConfig};
use crate::grants::Grants;
use crate::routine::Trigger;
use crate::routine::types::next_interval_fire;
use crate::session::RecordRef;
use anyhow::{Context, ensure};
use chrono::{DateTime, Utc};
use eidetica::AccountSession;
use eidetica::Database;
use eidetica::Snapshot;
use eidetica::auth::crypto::PublicKey;
use eidetica::crdt::doc::{List, Value};
use eidetica::crdt::{Codec, Doc};
use eidetica::entry::ID;
use eidetica::instance::InstanceError;
use eidetica::store::{DocStore, Table};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tracing::info;

pub const CONFIG_STORE: &str = "config";
pub use chaz_memory_store::{MEMORY_STORE, MemoryEntry};
pub const META_STORE: &str = "meta";
pub const HISTORY_STORE: &str = "history";
pub const MEMORY_BANKS_STORE: &str = "memory_banks";
const MEMORY_MODE_KEY: &str = "chaz_memory_mode";
const NO_SELF_MEMORY_V1: &str = "no_self_v1";
const NO_SELF_MEMORY: &str = "This agent has no self memory. Specify `bank` to use a named memory bank; use list_memory_banks to see available banks.";
pub const SCHEDULES_STORE: &str = "schedules";
pub const SCHEDULE_FIRES_STORE: &str = "schedule_fires";
pub const SKILLS_STORE: &str = "skills";
pub const SKILL_BANKS_STORE: &str = "skill_banks";
/// Unencrypted transport-login registry: a `Table<LoginRef>` recording that a
/// login exists and where its (bridge-owned, encrypted) settings DB lives. No
/// credentials — just enough for any peer to enumerate an agent's logins and
/// locate the managing bridge. The secrets live in a separate bridge-owned DB,
/// linked by [`LoginRef::bridge_db_id`].
pub const LOGINS_STORE: &str = "logins";
/// Unencrypted session registry: a `Table<SessionRef>` listing the sessions
/// attached to this agent and which transport bridges each is exposed on. It
/// lives on the **agent DB** (not a peer-local store) precisely so it syncs:
/// dumb bridges write/expose sessions here, and the daemon watches it to learn
/// which session DBs to run the agent on. The per-session transport binding
/// (which room/channel) lives in the session DB, not here — this is just the
/// index.
pub const SESSIONS_STORE: &str = "sessions";
/// Executor databases belonging to this Agent, indexed by stable peer key.
pub const EXECUTORS_STORE: &str = "executors";
/// Metadata-only catalog of known Provider DB roots. Membership grants no access.
pub const PROVIDERS_STORE: &str = "providers";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecutorRef {
    pub peer_pubkey: String,
    pub db_id: String,
}

#[cfg(test)]
const BLOB_KEY: &str = "value";

/// Why a bound config read returned nothing. None of these fall back to the
/// current config or to the default one.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BoundConfigError {
    #[error("Agent config is absent at the selected frontier")]
    Missing,
    #[error("Agent config read is not authorized: {0}")]
    Unauthorized(String),
    #[error("unsupported Agent config: {0}")]
    Unsupported(String),
    #[error("Agent config reference is out of scope: {0}")]
    InvalidScope(String),
    #[error("Agent config integrity: {0}")]
    Integrity(String),
    /// The needed database or history is not held here, or could not be read.
    #[error("Agent config is unavailable: {0}")]
    Unavailable(String),
}

impl From<eidetica::Error> for BoundConfigError {
    fn from(error: eidetica::Error) -> Self {
        // The service returns an auth refusal as Io, its kind only in the text.
        let remote = matches!(&error, eidetica::Error::Io(io)
            if io.to_string().starts_with("[auth::"));
        if remote || error.is_authentication_error() || error.is_permission_denied() {
            Self::Unauthorized(error.to_string())
        } else {
            Self::Unavailable(error.to_string())
        }
    }
}

impl BoundConfigError {
    /// Storage failures keep their category; anything else is a bad record.
    fn record(error: anyhow::Error) -> Self {
        if error
            .downcast_ref::<crate::agent_record::UnsupportedVersion>()
            .is_some()
        {
            return Self::Unsupported(format!("{error:#}"));
        }
        match error.downcast::<eidetica::Error>() {
            // A present value of the wrong type is not an unavailable one.
            Ok(error @ eidetica::Error::Store(_)) => Self::Integrity(error.to_string()),
            Ok(error) => error.into(),
            Err(error) => Self::Integrity(format!("{error:#}")),
        }
    }
}

/// Display metadata for an agent. Surfaced in UI; not load-bearing.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AgentMeta {
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub capabilities: Option<String>,
    pub avatar: Option<String>,
}

/// Serializable agent definition: the authoritative per-agent settings.
/// Created by `/agent new` (or synced in by `/agent import`) and changed only
/// through explicit operator commands or a managed-folder reload; root runner
/// config defines no agents. Field shapes mirror the legacy [`AgentConfig`].
///
/// Workers declared under an Agent are mirrored into [`Self::workers`].
/// Workers do NOT get their own AgentDb rows; they're configured tools
/// belonging to this Agent.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AgentDbConfig {
    /// Adopted common instructions, outside the managed folder's editable scope.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::role_db::present_binding"
    )]
    pub role_binding: Option<crate::role_db::RoleBinding>,
    /// System prompt string (the LLM's system message).
    #[serde(default)]
    pub system_prompt: String,
    /// Paths to system-prompt files, concatenated before `system_prompt`.
    #[serde(default)]
    pub system_prompt_files: Vec<String>,
    /// Portable ordered source text, committed atomically with these settings.
    /// None denotes an unmigrated legacy config; old writers are unsupported
    /// once a bundle is in use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_sources: Option<crate::agent_bundle::PromptSources>,
    /// Legacy saved effective-prompt pointer on unsynchronized `chaz_peer`.
    /// Migration reads it to preserve exact text, then clears the pointer in
    /// favor of the synchronized source bundle. Historical blobs are retained.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt_ref: Option<eidetica::Snapshot>,
    /// Legacy bookkeeping: hash of the yaml-derived config an older chaz last
    /// re-applied to this DB. Nothing reads or writes it any more — yaml only
    /// seeds new agents — but an existing value is preserved untouched on
    /// every config write so old databases keep their stored data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_config_hash: Option<String>,
    pub model: Option<String>,
    pub tools: Option<Vec<String>>,
    /// Worker templates this Agent can invoke via `spawn_worker`.
    /// Mirrors [`AgentConfig::workers`].
    #[serde(default)]
    pub workers: Vec<WorkerDbConfig>,
    pub max_spawn_depth: Option<u32>,
    #[serde(default)]
    pub autonomous: bool,
    #[serde(default)]
    pub presets: HashMap<String, AgentPreset>,
    pub tool_profile: Option<String>,
    pub max_context_tokens: Option<usize>,
    /// Agent-wide capability ceiling. Attenuates every tool call this agent
    /// makes — the chokepoint for "no network" / "no fs-write" profiles.
    /// Mirrors [`AgentConfig::capabilities`].
    #[serde(default)]
    pub capabilities: Grants,
    #[serde(default)]
    pub grants: HashMap<String, Grants>,
    /// Retained legacy bank names. Startup does not attach them; attachments
    /// are explicit (`/memory grant`) and stored in the `memory_banks` store.
    #[serde(default)]
    pub default_memory_banks: Vec<String>,
    /// Retained legacy skill-bank names; preserved, not applied at startup.
    #[serde(default)]
    pub default_skill_banks: Vec<String>,
    /// Provider DB roots for future selection, not session attachments or grants.
    /// Missing on older configs means none. Use [`AgentDb::set_default_providers`]
    /// to validate catalog membership before persisting an update.
    #[serde(default)]
    pub default_providers: Vec<String>,
}

/// Serializable Worker template. Mirrors [`WorkerConfig`].
///
/// Workers are persisted inline under the owning [`AgentDbConfig::workers`]
/// list — they have no DB row of their own and no key of their own.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct WorkerDbConfig {
    pub name: String,
    #[serde(default)]
    pub system_prompt: String,
    #[serde(default)]
    pub system_prompt_files: Vec<String>,
    pub model: Option<String>,
    pub tools: Option<Vec<String>>,
    pub max_spawn_depth: Option<u32>,
    #[serde(default)]
    pub presets: HashMap<String, AgentPreset>,
}

impl WorkerDbConfig {
    pub fn from_worker_config(cfg: &WorkerConfig) -> Self {
        Self {
            name: cfg.name.clone(),
            system_prompt: cfg.system_prompt.clone().unwrap_or_default(),
            system_prompt_files: cfg.system_prompt_files.clone().unwrap_or_default(),
            model: cfg.model.clone(),
            tools: cfg.tools.clone(),
            max_spawn_depth: cfg.max_spawn_depth,
            presets: cfg.presets.clone().unwrap_or_default(),
        }
    }
}

/// Registry entry in the unencrypted [`LOGINS_STORE`]: a non-secret pointer
/// recording that a transport login exists and where its credentials live.
/// Holds no credential and no connection detail beyond the public identity —
/// the homeserver/username/password and everything else live encrypted in a
/// separate **bridge-owned settings DB**, referenced here by [`Self::bridge_db_id`].
///
/// This is what lets any peer enumerate which logins an agent has and locate
/// the bridge that manages each, without being able to authenticate as them.
/// It is a separate store (not a field on [`AgentDbConfig`]) so an explicit
/// yaml merge into the agent config never clobbers a registered login.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LoginRef {
    /// Transport kind (`"matrix"`, `"discord"`, …).
    pub kind: String,
    /// Stable public login identity — e.g. the MXID `@chaz:matrix.org`.
    /// Dedup key within the registry.
    pub identifier: String,
    /// Eidetica root ID of the bridge-owned settings DB holding this login's
    /// encrypted credentials. The bridge creates and fully manages that DB.
    pub bridge_db_id: String,
    /// Sync identity of the bridge process serving this login, as it currently
    /// stands.
    ///
    /// Published identity and addresses describe the login, not a trusted
    /// route. Older pointers and service clients may omit them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_pubkey: Option<String>,
    /// The key this bridge authenticates to *this agent DB* with — the one it
    /// bootstrapped and an operator pre-authorized (`--print-pubkey`).
    ///
    /// Distinct from [`Self::peer_pubkey`], and the distinction is the whole
    /// point of the field. A bridge holds two unrelated identities: a device
    /// key, which names where it is reachable on the transport, and this key,
    /// which names who it is to the authorization layer. Only the latter is
    /// written into a session's `home_pubkey` when the bridge attaches an
    /// agent, so it is the only one a home pubkey can ever be compared
    /// against. Optional so entries written before this existed still decode —
    /// they contribute nothing, which costs a missed migration rather than a
    /// wrong one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_pubkey: Option<String>,
    /// Transport addresses this bridge is currently reachable at, as
    /// `(transport, address)` pairs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sync_addresses: Vec<(String, String)>,
}

/// Key the [`LoginRef`] occupies inside a bootstrap request's metadata `Doc`.
/// Namespaced so unrelated metadata can share the document and so a `Doc`
/// carrying no login is simply absent rather than malformed.
pub const LOGIN_REF_METADATA_KEY: &str = "chaz_login_ref";

/// Format number of the native login claim stored under
/// [`LOGIN_REF_METADATA_KEY`]. A Chaz field, independent of Eidetica's own
/// `Doc` format version and of the sync protocol version.
const LOGIN_REF_NATIVE_VERSION: i64 = 1;

impl LoginRef {
    /// Encode as bootstrap-request metadata, so a bridge asking for access to
    /// an agent DB can tell the approver which login it is bringing online and
    /// where that login's credentials live. The approver registers the pointer
    /// on the bridge's behalf when it approves the request.
    ///
    /// Still the legacy JSON-text claim: Chaz releases before the native reader
    /// show no claim and register no pointer for a native one, yet still let
    /// the grant proceed. Bridges keep writing this until every approving peer,
    /// including any rollback binary, reads both formats.
    pub fn to_metadata(&self) -> anyhow::Result<Doc> {
        let mut doc = Doc::new();
        doc.set_json(LOGIN_REF_METADATA_KEY, self)?;
        Ok(doc)
    }

    /// Encode as the native, versioned claim that [`Self::from_metadata`]
    /// reads alongside the legacy text. No bridge writes this yet; see
    /// [`Self::to_metadata`].
    pub fn to_native_metadata(&self) -> Doc {
        let optional = |value: &Option<String>| value.clone().map_or(Value::Null, Value::Text);
        let mut addresses = List::new();
        for (transport, address) in &self.sync_addresses {
            let mut pair = Doc::atomic();
            pair.set("transport", transport.as_str());
            pair.set("address", address.as_str());
            addresses.push(pair);
        }
        let mut claim = Doc::atomic();
        claim.set("version", LOGIN_REF_NATIVE_VERSION);
        claim.set("kind", self.kind.as_str());
        claim.set("identifier", self.identifier.as_str());
        claim.set("bridge_db_id", self.bridge_db_id.as_str());
        claim.set("peer_pubkey", optional(&self.peer_pubkey));
        claim.set("agent_pubkey", optional(&self.agent_pubkey));
        claim.set("sync_addresses", addresses);
        let mut doc = Doc::new();
        doc.set(LOGIN_REF_METADATA_KEY, claim);
        doc
    }

    /// Recover a `LoginRef` from bootstrap-request metadata, in either the
    /// legacy JSON-text or the native format. `None` when the document carries
    /// no login pointer (the ordinary case for every other kind of access
    /// request) or when the value present does not decode — this is
    /// remote-supplied data, so a malformed or unsupported claim is ignored
    /// rather than failing the approval, and never reinterpreted as another
    /// format.
    pub fn from_metadata(metadata: &Doc) -> Option<Self> {
        let value = metadata.get(LOGIN_REF_METADATA_KEY)?;
        match Self::decode_claim(value) {
            Ok(login) => Some(login),
            Err(error) => {
                tracing::warn!(
                    "Ignoring unreadable bridge login claim in access request: {error:#}"
                );
                None
            }
        }
    }

    fn decode_claim(value: &Value) -> anyhow::Result<Self> {
        let claim = match value {
            Value::Text(json) => return Ok(serde_json::from_str(json)?),
            Value::Doc(claim) => claim,
            other => anyhow::bail!("unexpected {} value", other.type_name()),
        };
        anyhow::ensure!(
            claim.get("version").and_then(Value::as_int) == Some(LOGIN_REF_NATIVE_VERSION),
            "missing or unsupported claim version"
        );
        anyhow::ensure!(
            claim.is_atomic() && claim.len() == 7,
            "invalid native claim envelope"
        );
        let text = |doc: &Doc, key: &str| {
            doc.get(key)
                .and_then(Value::as_text)
                .map(str::to_owned)
                .with_context(|| format!("invalid or missing claim field {key}"))
        };
        let optional = |key: &str| match claim.get(key) {
            Some(Value::Text(value)) => Ok(Some(value.clone())),
            Some(Value::Null) => Ok(None),
            _ => anyhow::bail!("invalid or missing claim field {key}"),
        };
        let addresses = match claim.get("sync_addresses") {
            Some(Value::List(list)) => list,
            _ => anyhow::bail!("invalid or missing claim field sync_addresses"),
        };
        let sync_addresses = addresses
            .iter_all()
            .map(|value| {
                let pair = match value {
                    Value::Doc(pair) if pair.is_atomic() && pair.len() == 2 => pair,
                    _ => anyhow::bail!("invalid sync address"),
                };
                Ok((text(pair, "transport")?, text(pair, "address")?))
            })
            .collect::<anyhow::Result<_>>()?;
        Ok(Self {
            kind: text(claim, "kind")?,
            identifier: text(claim, "identifier")?,
            bridge_db_id: text(claim, "bridge_db_id")?,
            peer_pubkey: optional("peer_pubkey")?,
            agent_pubkey: optional("agent_pubkey")?,
            sync_addresses,
        })
    }
}

/// Registry entry in the unencrypted [`SESSIONS_STORE`]: one session attached
/// to this agent, plus the transport bridges currently exposing it.
///
/// This is the synced index that makes dumb bridges work. A bridge creates a
/// session (for a new room/channel), records the room↔session binding **in the
/// session DB**, and registers the session here marked `exposed_on` its own
/// label. The daemon watches this store: when a session appears it syncs and
/// runs the agent on it; the bridge only proxies messages and delivers replies.
/// Holds no transport detail beyond the bridge labels — the room/channel
/// binding lives in the session DB.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionRef {
    /// Eidetica root ID of the session DB. Dedup key within the registry.
    pub session_db_id: String,
    /// Bridge labels exposing this session (`"matrix"`, `"discord"`, …). Empty
    /// means the session is attached to the agent but not surfaced on any
    /// transport (e.g. a TUI/CLI session).
    pub exposed_on: Vec<String>,
}

/// Collapse rows that name the same session. `register_session_ref` replaces
/// by `session_db_id`, but two writers that both saw no row (e.g. two
/// executors adopting one job) can each insert one; a CRDT table cannot make
/// that exclusive, so readers converge. Exposures are unioned in first-seen
/// order; the next registration rewrites the rows as one.
fn merge_session_refs(rows: impl IntoIterator<Item = SessionRef>) -> Vec<SessionRef> {
    let mut merged: Vec<SessionRef> = Vec::new();
    for row in rows {
        match merged
            .iter_mut()
            .find(|existing| existing.session_db_id == row.session_db_id)
        {
            Some(existing) => {
                for label in row.exposed_on {
                    if !existing.exposed_on.contains(&label) {
                        existing.exposed_on.push(label);
                    }
                }
            }
            None => merged.push(row),
        }
    }
    merged
}

impl AgentDbConfig {
    pub fn from_agent_config(cfg: &AgentConfig) -> Self {
        Self {
            system_prompt: cfg.system_prompt.clone().unwrap_or_default(),
            system_prompt_files: cfg.system_prompt_files.clone().unwrap_or_default(),
            // Resolved when startup finishes the seed
            // (Server::complete_agent_seed), which reads the files and stores
            // the blob.
            system_prompt_ref: None,
            prompt_sources: None,
            role_binding: None,
            applied_config_hash: None,
            model: cfg.model.clone(),
            tools: cfg.tools.clone(),
            workers: cfg
                .workers
                .as_ref()
                .map(|ws| ws.iter().map(WorkerDbConfig::from_worker_config).collect())
                .unwrap_or_default(),
            max_spawn_depth: cfg.max_spawn_depth,
            autonomous: cfg.autonomous,
            presets: cfg.presets.clone().unwrap_or_default(),
            tool_profile: cfg.tool_profile.clone(),
            max_context_tokens: cfg.max_context_tokens,
            capabilities: cfg.capabilities.clone().unwrap_or_default(),
            grants: cfg.grants.clone().unwrap_or_default(),
            default_memory_banks: cfg.default_memory_banks.clone().unwrap_or_default(),
            default_skill_banks: cfg.default_skill_banks.clone().unwrap_or_default(),
            default_providers: Vec::new(),
        }
    }
}

/// Record that this agent participated in a given session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionHistoryEntry {
    pub session_db_id: String,
    pub joined_at: DateTime<Utc>,
}

/// Permission this agent holds on a referenced memory bank.
///
/// Mirrors the relevant axis of eidetica's permission model at the agent
/// level: a cached hint about what this agent can do. Actual authority
/// still lives in the bank's `AuthSettings`; this field is a
/// mirror/display cache written alongside the grant (same pattern as
/// `SessionMeta.agents` mirroring session AuthSettings).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BankPermission {
    Read,
    Write,
}

/// Reference from an Agent DB to an external memory bank DB it has been
/// granted access to. One row per bank in the `memory_banks` store.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemoryBankRef {
    /// Peer-local display name for this bank (how the LLM refers to it).
    pub name: String,
    /// Eidetica DB root ID of the bank (stable global identity).
    pub db_id: String,
    /// What this agent's key can do on the bank.
    pub permission: BankPermission,
}

/// One skill — a named prompt fragment the LLM can use. Lives in
/// either an agent's own `skills` store or in a shared `SkillBankDb`.
///
/// Shape mirrors [`MemoryEntry`] (small structured row, queryable via
/// the same eidetica `Table` machinery) with two skill-specific
/// fields: `description` is the one-liner shown to the LLM so it can
/// decide whether to invoke; `body` is the prompt content injected
/// when the skill is relevant.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Skill {
    /// Unique-within-scope identifier (how the LLM refers to it).
    pub name: String,
    /// One-line summary of what the skill does. Surfaced in the list
    /// the LLM scans when picking which skills to use.
    pub description: String,
    /// The actual prompt body injected when this skill fires.
    pub body: String,
    pub timestamp: DateTime<Utc>,
    /// Free-form labels for filtering. Default empty for back-compat.
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Reference from an Agent DB to an external skill bank DB it has been
/// granted access to. Mirrors [`MemoryBankRef`] one-for-one — the
/// permission model is the same (Read = use the skill, Write = also
/// add/edit skills in the bank).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkillBankRef {
    /// Peer-local display name for this bank (how the LLM refers to it).
    pub name: String,
    /// Eidetica DB root ID of the bank.
    pub db_id: String,
    /// What this agent's key can do on the bank.
    pub permission: BankPermission,
}

fn default_true() -> bool {
    true
}
fn default_schedule_max_failures() -> u32 {
    3
}

/// Where a fired [`Schedule`] runs.
///
/// The agent's "home"/default session is **not** a separate concept —
/// it is just a `Pinned` schedule whose `session_db_id` is that session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScheduleTarget {
    /// Fire into this existing session.
    Pinned { session_db_id: String },
    /// Fire into this session, without using its ambient model context. A
    /// separate target kind makes older readers refuse rather than run unscoped.
    ScopedPinned {
        session_db_id: String,
        scope: crate::grants::JobScope,
    },
    /// Create a fresh session per fire (autonomous recurring task).
    Fresh,
}

/// An agent-owned scheduled wake. Lives in the owning agent's DB
/// `schedules` store, so it syncs and travels with the agent across peers
/// exactly like its config — the agent is the unit of ownership, chaz is
/// the runtime that fires it.
///
/// The `prompt` is invocation-scoped input handed to the agent when the
/// schedule fires; it is *not* written as a broadcast session entry.
/// Failure-tracking fields mirror [`crate::routine::Routine`] so the
/// engine's auto-disable pass can operate on schedules uniformly
/// (`max_failures == 0` opts out).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Schedule {
    pub id: String,
    pub trigger: crate::routine::Trigger,
    pub prompt: String,
    pub target: ScheduleTarget,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default = "default_schedule_max_failures")]
    pub max_failures: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    // --- Lifecycle bounds (Gap 4) ---
    /// Absolute time after which the schedule stops firing. `None` =
    /// never expires. Independent of `max_fires` — whichever bound is
    /// hit first retires the schedule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    /// Maximum number of successful fires before the schedule retires.
    /// `None` = unbounded. Makes "wake hourly for 8 hours" expressible
    /// (`cron` hourly + `max_fires: 8`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_fires: Option<u32>,
    /// Count of fires that have run the agent turn. Authoritative in the
    /// agent DB (the engine's in-memory routine is rebuilt from here),
    /// so `max_fires` survives restarts.
    #[serde(default)]
    pub fire_count: u32,
}

impl Schedule {
    /// Construct a schedule with default resilience settings.
    pub fn new(
        id: impl Into<String>,
        trigger: crate::routine::Trigger,
        prompt: impl Into<String>,
        target: ScheduleTarget,
    ) -> Self {
        Self {
            id: id.into(),
            trigger,
            prompt: prompt.into(),
            target,
            enabled: true,
            consecutive_failures: 0,
            max_failures: 3,
            last_error: None,
            expires_at: None,
            max_fires: None,
            fire_count: 0,
        }
    }

    /// Why this schedule should retire *before* running another fire, if
    /// it should. Checked at fire time (the authoritative chokepoint
    /// holds the agent DB) and at engine load (so a restart doesn't
    /// re-seed an already-retired schedule). Returns a human-readable
    /// reason or `None` if the schedule may still fire.
    pub fn retirement_reason(&self, now: DateTime<Utc>) -> Option<String> {
        if let Some(exp) = self.expires_at
            && now >= exp
        {
            return Some(format!("expired at {}", exp.to_rfc3339()));
        }
        if let Some(max) = self.max_fires
            && self.fire_count >= max
        {
            return Some(format!("reached max_fires ({max})"));
        }
        None
    }

    /// An agent one-shot may fire from the live clock, but is never replayed
    /// if its deadline has already passed when loading persisted schedules.
    pub(crate) fn is_overdue_one_shot(&self, now: DateTime<Utc>) -> bool {
        matches!(self.trigger, crate::routine::Trigger::OneShot { fire_at } if fire_at <= now)
    }
}

/// Audit record of one schedule fire, written to the owning agent's
/// `schedule_fires` store. For `Fresh` targets this is how the
/// freshly-created session's address is recoverable ("this schedule
/// fired and the session it created is at X"); for `Pinned` it
/// records the run against the existing session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleFire {
    pub schedule_id: String,
    pub fired_at: DateTime<Utc>,
    /// The session the fire ran in — created (Fresh) or reused (Pinned).
    pub session_db_id: String,
    /// True when this fire created a new session (Fresh target).
    pub fresh: bool,
    /// Token/cost provenance for the turn this fire drove. Attributing
    /// it here keeps autonomous-wake cost on the *agent's* ledger
    /// rather than the session's (session usage stays Message-only by
    /// design). `None` if the turn produced no usable metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::runtime::ResponseMetadata>,
}

/// Handle over the eidetica `Database` that holds an agent's state.
#[derive(Clone, Debug)]
pub struct AgentDb {
    database: Database,
}

impl AgentDb {
    /// Wrap an existing database as an `AgentDb`. Use when the caller already
    /// opened the DB (e.g. via `AccountSession::open_database`).
    pub fn from_database(database: Database) -> Self {
        Self { database }
    }

    /// Eidetica root ID of this agent's DB. Stable — this is the agent's
    /// global identity.
    pub fn id(&self) -> ID {
        self.database.root_id().clone()
    }

    pub fn database(&self) -> &Database {
        &self.database
    }

    pub async fn read_config(&self) -> anyhow::Result<AgentDbConfig> {
        Self::config_in(&self.database.new_transaction().await?).await
    }

    /// Read the accepted record at a delivered frontier, not the current tips.
    pub async fn read_config_at(&self, at: &eidetica::Snapshot) -> anyhow::Result<AgentDbConfig> {
        Self::config_in(&self.database.new_transaction_at(at).await?).await
    }

    async fn config_in(txn: &eidetica::Transaction) -> anyhow::Result<AgentDbConfig> {
        let cfg = crate::agent_record::read_in(txn, CONFIG_STORE).await?;
        crate::agent_bundle::validate(&cfg)?;
        Ok(cfg)
    }

    /// Read the config at one accepted frontier with a reference to the exact
    /// stored record. Unlike [`Self::read_config_at`], absence is an error.
    ///
    /// The reference identifies a revision; it is not a grant, and it does not
    /// prove the absence of a revocation this handle has not seen.
    pub async fn read_config_bound(
        &self,
        at: &Snapshot,
    ) -> Result<(AgentDbConfig, RecordRef), BoundConfigError> {
        // First, because a permission check may verify pending entries.
        self.require_accepted(at).await?;
        // Any level can read. The service checks a remote handle's identity on
        // each read; a local one is otherwise unchecked.
        if self.database.backend()?.local_engine().is_some() {
            self.database.current_permission().await?;
        }
        let txn = self.database.new_transaction_at(at).await?;
        let record = Stored::read_in(&txn, CONFIG_STORE)
            .await
            .map_err(BoundConfigError::record)?
            .ok_or(BoundConfigError::Missing)?;
        let reference = RecordRef {
            database: self.id().to_string(),
            frontier: at.clone(),
            store: CONFIG_STORE.into(),
            record_digest: record.digest().map_err(BoundConfigError::record)?,
            logical_id: crate::agent_record::KEY.into(),
            member: None,
            format: 1,
        };
        let cfg = record
            .decode(CONFIG_STORE)
            .map_err(BoundConfigError::record)?;
        crate::agent_bundle::validate(&cfg).map_err(BoundConfigError::record)?;
        Ok((cfg, reference))
    }

    /// Read exactly the referenced config revision, or fail.
    pub async fn read_config_ref(
        &self,
        reference: &RecordRef,
    ) -> Result<AgentDbConfig, BoundConfigError> {
        if !reference.is_agent_config() {
            return Err(BoundConfigError::Unsupported(
                "not a config record reference".into(),
            ));
        }
        if reference.database != self.id().to_string() {
            return Err(BoundConfigError::InvalidScope(
                "reference names another Agent database".into(),
            ));
        }
        let (cfg, found) = self.read_config_bound(&reference.frontier).await?;
        if found != *reference {
            return Err(BoundConfigError::Integrity(
                "stored record differs from its reference".into(),
            ));
        }
        Ok(cfg)
    }

    /// Distinguish history not held here from history that was never accepted.
    async fn require_accepted(&self, at: &Snapshot) -> Result<(), BoundConfigError> {
        if at.is_empty() {
            return Err(BoundConfigError::InvalidScope("empty frontier".into()));
        }
        for tip in at.tips() {
            match self.database.get_entry(tip.clone()).await {
                Ok(_) => {}
                Err(eidetica::Error::Instance(error))
                    if matches!(*error, InstanceError::EntryNotInDatabase { .. }) =>
                {
                    return Err(BoundConfigError::InvalidScope(error.to_string()));
                }
                Err(error) => return Err(error.into()),
            }
        }
        crate::session::Session::require_accepted_history_frontier(&self.database, at)
            .await
            .map_err(|error| match error.downcast::<eidetica::Error>() {
                Ok(error) => error.into(),
                Err(error) => BoundConfigError::InvalidScope(error.to_string()),
            })
    }

    /// Replace the config without changing its adopted Role or routing consent.
    pub async fn write_config(&self, cfg: &AgentDbConfig) -> anyhow::Result<()> {
        self.write_config_with_expected_binding(cfg, cfg.role_binding.as_ref())
            .await
    }

    /// Check the binding at the same frontier used to stage the write. Only
    /// the server's authorized operator path may supply a different binding.
    pub(crate) async fn write_config_with_expected_binding(
        &self,
        cfg: &AgentDbConfig,
        expected: Option<&crate::role_db::RoleBinding>,
    ) -> anyhow::Result<()> {
        crate::agent_bundle::validate(cfg)?;
        let txn = self.database.new_transaction().await?;
        let current: AgentDbConfig = crate::agent_record::read_in(&txn, CONFIG_STORE).await?;
        ensure!(
            current.role_binding.as_ref() == expected,
            "Role binding differs from the current config; reread the config and use the Role binding operations to change it"
        );
        crate::agent_record::stage(&txn, CONFIG_STORE, cfg).await?;
        txn.commit().await?;
        Ok(())
    }

    pub async fn read_meta(&self) -> anyhow::Result<AgentMeta> {
        crate::agent_record::read(&self.database, META_STORE).await
    }

    pub async fn write_meta(&self, meta: &AgentMeta) -> anyhow::Result<()> {
        crate::agent_record::write(&self.database, META_STORE, meta).await
    }

    /// Touch every well-known store so it exists in the DB. Safe to call
    /// repeatedly; commits in one transaction.
    pub async fn ensure_stores(&self) -> anyhow::Result<()> {
        let txn = self.database.new_transaction().await?;
        txn.get_store::<DocStore>(CONFIG_STORE).await?;
        chaz_memory_store::memory_table(&txn).await?;
        txn.get_store::<DocStore>(META_STORE).await?;
        txn.get_store::<Table<SessionHistoryEntry>>(HISTORY_STORE)
            .await?;
        txn.get_store::<Table<MemoryBankRef>>(MEMORY_BANKS_STORE)
            .await?;
        txn.get_store::<Table<Schedule>>(SCHEDULES_STORE).await?;
        txn.get_store::<Table<ScheduleFire>>(SCHEDULE_FIRES_STORE)
            .await?;
        txn.get_store::<Table<Skill>>(SKILLS_STORE).await?;
        txn.get_store::<Table<SkillBankRef>>(SKILL_BANKS_STORE)
            .await?;
        txn.get_store::<Table<LoginRef>>(LOGINS_STORE).await?;
        txn.get_store::<Table<SessionRef>>(SESSIONS_STORE).await?;
        txn.get_store::<Table<ExecutorRef>>(EXECUTORS_STORE).await?;
        txn.get_store::<Table<ProviderRef>>(PROVIDERS_STORE).await?;
        txn.commit().await?;
        Ok(())
    }

    pub async fn list_executors(&self) -> anyhow::Result<Vec<ExecutorRef>> {
        let txn = self.database.new_transaction().await?;
        let rows = txn
            .get_store::<Table<ExecutorRef>>(EXECUTORS_STORE)
            .await?
            .search(|_: &ExecutorRef| true)
            .await?;
        Ok(rows.into_iter().map(|(_, row)| row).collect())
    }

    pub async fn register_executor(&self, reference: ExecutorRef) -> anyhow::Result<()> {
        let txn = self.database.new_transaction().await?;
        let store = txn.get_store::<Table<ExecutorRef>>(EXECUTORS_STORE).await?;
        let rows = store
            .search(|row: &ExecutorRef| row.peer_pubkey == reference.peer_pubkey)
            .await?;
        // Racing incarnations of one peer may each publish a reference;
        // executor_db::ensure converges on the lowest one, which must be
        // already present or be this one.
        anyhow::ensure!(
            rows.iter().all(|(_, row)| row.db_id >= reference.db_id)
                || rows.iter().any(|(_, row)| row.db_id == reference.db_id),
            "executor reference conflicts with existing DB"
        );
        if !rows.iter().any(|(_, row)| row.db_id == reference.db_id) {
            store.insert(reference).await?;
            txn.commit().await?;
        }
        Ok(())
    }

    // -----------------------------------------------------------------
    // Transport-login registry ([`LOGINS_STORE`])
    //
    // The unencrypted pointer layer: which logins this agent has and where
    // each one's credentials live (a bridge-owned settings DB). The owner
    // registers these on a bridge's behalf when it approves the bridge's
    // access request, reading the pointer off the request's bootstrap
    // metadata — a bridge holds only Read here. Mirrors the memory/skill
    // bank-ref machinery — upsert-by-`identifier`, list, find, detach.
    // -----------------------------------------------------------------

    /// List every transport-login pointer registered for this agent.
    pub async fn list_logins(&self) -> anyhow::Result<Vec<LoginRef>> {
        let txn = self.database.new_transaction().await?;
        let store = txn.get_store::<Table<LoginRef>>(LOGINS_STORE).await?;
        let rows = store.search(|_: &LoginRef| true).await?;
        Ok(rows.into_iter().map(|(_, r)| r).collect())
    }

    /// Add or update a login pointer. If a row with the same `identifier`
    /// exists it's replaced, so a bridge re-registering (new settings DB, say)
    /// updates in place rather than duplicating.
    pub async fn register_login(&self, login: LoginRef) -> anyhow::Result<()> {
        let txn = self.database.new_transaction().await?;
        let store = txn.get_store::<Table<LoginRef>>(LOGINS_STORE).await?;
        let existing = store
            .search(|r: &LoginRef| r.identifier == login.identifier)
            .await?;
        for (id, _) in existing {
            store.delete(&id).await?;
        }
        store.insert(login).await?;
        txn.commit().await?;
        Ok(())
    }

    /// Remove the login pointer with the given `identifier`. Returns true if a
    /// row was removed; no-op (false) on an unknown identifier.
    pub async fn deregister_login(&self, identifier: &str) -> anyhow::Result<bool> {
        let txn = self.database.new_transaction().await?;
        let store = txn.get_store::<Table<LoginRef>>(LOGINS_STORE).await?;
        let existing = store
            .search(|r: &LoginRef| r.identifier == identifier)
            .await?;
        let removed = !existing.is_empty();
        for (id, _) in existing {
            store.delete(&id).await?;
        }
        txn.commit().await?;
        Ok(removed)
    }

    /// Find a single login pointer by its `identifier`.
    pub async fn find_login(&self, identifier: &str) -> anyhow::Result<Option<LoginRef>> {
        let txn = self.database.new_transaction().await?;
        let store = txn.get_store::<Table<LoginRef>>(LOGINS_STORE).await?;
        let mut rows = store
            .search(|r: &LoginRef| r.identifier == identifier)
            .await?;
        Ok(rows.pop().map(|(_, r)| r))
    }

    // -----------------------------------------------------------------
    // Session registry ([`SESSIONS_STORE`])
    //
    // The synced index of sessions attached to this agent and the bridges
    // exposing each. Dumb bridges register sessions here and toggle their
    // exposure; the daemon watches it to learn which session DBs to run the
    // agent on. Upsert-by-`session_db_id`, mirroring the login registry.
    // -----------------------------------------------------------------

    /// List every session attached to this agent, one entry per session.
    pub async fn list_session_refs(&self) -> anyhow::Result<Vec<SessionRef>> {
        let snapshot = self.database.snapshot().await?;
        self.list_session_refs_at(&snapshot).await
    }

    pub(crate) async fn list_session_refs_at(
        &self,
        snapshot: &eidetica::Snapshot,
    ) -> anyhow::Result<Vec<SessionRef>> {
        let txn = self.database.new_transaction_at(snapshot).await?;
        let store = txn.get_store::<Table<SessionRef>>(SESSIONS_STORE).await?;
        let rows = store.search(|_: &SessionRef| true).await?;
        Ok(merge_session_refs(rows.into_iter().map(|(_, r)| r)))
    }

    /// Revalidate an exposure against the current registry. Concurrent upserts
    /// may leave multiple rows for an ID; an unexposed row wins over ambiguity.
    pub(crate) async fn is_session_exposed(&self, session_db_id: &str) -> anyhow::Result<bool> {
        let txn = self.database.new_transaction().await?;
        let store = txn.get_store::<Table<SessionRef>>(SESSIONS_STORE).await?;
        let rows = store
            .search(|r: &SessionRef| r.session_db_id == session_db_id)
            .await?;
        Ok(!rows.is_empty() && rows.iter().all(|(_, row)| !row.exposed_on.is_empty()))
    }

    /// Find a single session entry by its `session_db_id`.
    pub async fn find_session_ref(
        &self,
        session_db_id: &str,
    ) -> anyhow::Result<Option<SessionRef>> {
        let txn = self.database.new_transaction().await?;
        let store = txn.get_store::<Table<SessionRef>>(SESSIONS_STORE).await?;
        let rows = store
            .search(|r: &SessionRef| r.session_db_id == session_db_id)
            .await?;
        Ok(merge_session_refs(rows.into_iter().map(|(_, r)| r)).pop())
    }

    /// Add or update a session entry, replacing any existing row with the same
    /// `session_db_id` so re-registration updates in place.
    pub async fn register_session_ref(&self, session: SessionRef) -> anyhow::Result<()> {
        let txn = self.database.new_transaction().await?;
        let store = txn.get_store::<Table<SessionRef>>(SESSIONS_STORE).await?;
        let existing = store
            .search(|r: &SessionRef| r.session_db_id == session.session_db_id)
            .await?;
        for (id, _) in existing {
            store.delete(&id).await?;
        }
        store.insert(session).await?;
        txn.commit().await?;
        Ok(())
    }

    /// Remove a session entry. Returns true if a row was removed; no-op (false)
    /// on an unknown id.
    pub async fn deregister_session_ref(&self, session_db_id: &str) -> anyhow::Result<bool> {
        let txn = self.database.new_transaction().await?;
        let store = txn.get_store::<Table<SessionRef>>(SESSIONS_STORE).await?;
        let existing = store
            .search(|r: &SessionRef| r.session_db_id == session_db_id)
            .await?;
        let removed = !existing.is_empty();
        for (id, _) in existing {
            store.delete(&id).await?;
        }
        txn.commit().await?;
        Ok(removed)
    }

    /// Mark a session as exposed on `bridge_label`, creating the entry if it
    /// doesn't exist yet. Idempotent — re-exposing an already-exposed session
    /// is a no-op. This is how a bridge announces "I'm surfacing this session."
    pub async fn expose_session_on(
        &self,
        session_db_id: &str,
        bridge_label: &str,
    ) -> anyhow::Result<()> {
        let mut entry = self
            .find_session_ref(session_db_id)
            .await?
            .unwrap_or_else(|| SessionRef {
                session_db_id: session_db_id.to_string(),
                exposed_on: Vec::new(),
            });
        if !entry.exposed_on.iter().any(|b| b == bridge_label) {
            entry.exposed_on.push(bridge_label.to_string());
        }
        let exposed_on = entry.exposed_on.clone();
        self.register_session_ref(entry).await?;
        // The daemon discovers a bridge-created session through this write and
        // nothing else, so it is the single point where the handoff can fail
        // silently. Say it happened, and on whose behalf.
        tracing::info!(
            agent_db = %self.database().root_id(),
            session_db_id,
            bridge_label,
            ?exposed_on,
            "Exposed session in agent DB registry"
        );
        Ok(())
    }

    /// Stop exposing a session on `bridge_label`. Returns true if the label was
    /// present and removed. The session entry remains (possibly exposed on
    /// nothing) so the agent stays attached to it; use
    /// [`deregister_session_ref`](Self::deregister_session_ref) to drop it.
    pub async fn unexpose_session_from(
        &self,
        session_db_id: &str,
        bridge_label: &str,
    ) -> anyhow::Result<bool> {
        let Some(mut entry) = self.find_session_ref(session_db_id).await? else {
            return Ok(false);
        };
        let before = entry.exposed_on.len();
        entry.exposed_on.retain(|b| b != bridge_label);
        if entry.exposed_on.len() == before {
            return Ok(false);
        }
        self.register_session_ref(entry).await?;
        Ok(true)
    }

    // -----------------------------------------------------------------
    // Agent-owned schedules
    // -----------------------------------------------------------------

    /// List every schedule owned by this agent.
    pub async fn list_schedules(&self) -> anyhow::Result<Vec<Schedule>> {
        Ok(self
            .list_schedule_rows()
            .await?
            .into_iter()
            .map(|(_, schedule)| schedule)
            .collect())
    }

    pub(crate) async fn list_schedule_rows(&self) -> anyhow::Result<Vec<(String, Schedule)>> {
        let txn = self.database.new_transaction().await?;
        let store = txn.get_store::<Table<Schedule>>(SCHEDULES_STORE).await?;
        Ok(store.search(|_: &Schedule| true).await?)
    }

    /// Insert a schedule, or replace the existing one with the same `id`.
    /// Dedup-by-id keeps edits and failure-state updates idempotent
    /// (same pattern as `attach_memory_bank`'s dedup-by-name).
    pub async fn upsert_schedule(&self, schedule: Schedule) -> anyhow::Result<()> {
        validate_schedule_trigger(&schedule.trigger)?;
        if let ScheduleTarget::ScopedPinned { scope, .. } = &schedule.target {
            scope.validate()?;
        }
        let txn = self.database.new_transaction().await?;
        let store = txn.get_store::<Table<Schedule>>(SCHEDULES_STORE).await?;
        let existing = store.search(|t: &Schedule| t.id == schedule.id).await?;
        for (row_id, _) in existing {
            store.delete(&row_id).await?;
        }
        store.insert(schedule).await?;
        txn.commit().await?;
        Ok(())
    }

    /// Remove the schedule with the given `id`. Returns true if a row was
    /// removed; no-op (false) on an unknown id.
    pub async fn remove_schedule(&self, id: &str) -> anyhow::Result<bool> {
        let txn = self.database.new_transaction().await?;
        let store = txn.get_store::<Table<Schedule>>(SCHEDULES_STORE).await?;
        let existing = store.search(|t: &Schedule| t.id == id).await?;
        let removed = !existing.is_empty();
        for (row_id, _) in existing {
            store.delete(&row_id).await?;
        }
        txn.commit().await?;
        Ok(removed)
    }

    /// Find a single schedule by `id`.
    pub async fn find_schedule(&self, id: &str) -> anyhow::Result<Option<Schedule>> {
        Ok(self
            .find_schedule_row(id)
            .await?
            .map(|(_, schedule)| schedule))
    }

    pub(crate) async fn find_schedule_row(
        &self,
        id: &str,
    ) -> anyhow::Result<Option<(String, Schedule)>> {
        let txn = self.database.new_transaction().await?;
        let store = txn.get_store::<Table<Schedule>>(SCHEDULES_STORE).await?;
        let mut rows = store.search(|t: &Schedule| t.id == id).await?;
        Ok(rows.pop())
    }

    /// Retire only the row the one-shot actually ran. An edit replaces the
    /// table row even if it reuses the same schedule id.
    pub(crate) async fn remove_schedule_row(&self, row_id: &str) -> anyhow::Result<bool> {
        let txn = self.database.new_transaction().await?;
        let store = txn.get_store::<Table<Schedule>>(SCHEDULES_STORE).await?;
        let removed = store.delete(row_id).await?;
        if removed {
            txn.commit().await?;
        }
        Ok(removed)
    }

    /// Append a fire-audit record. Append-only — one row per fire.
    pub async fn record_schedule_fire(&self, fire: ScheduleFire) -> anyhow::Result<()> {
        let txn = self.database.new_transaction().await?;
        let store = txn
            .get_store::<Table<ScheduleFire>>(SCHEDULE_FIRES_STORE)
            .await?;
        store.insert(fire).await?;
        txn.commit().await?;
        Ok(())
    }

    /// All fire-audit records, newest-last (insertion order).
    pub async fn list_schedule_fires(&self) -> anyhow::Result<Vec<ScheduleFire>> {
        let txn = self.database.new_transaction().await?;
        let store = txn
            .get_store::<Table<ScheduleFire>>(SCHEDULE_FIRES_STORE)
            .await?;
        let mut rows = store.search(|_: &ScheduleFire| true).await?;
        rows.sort_by_key(|a| a.1.fired_at);
        Ok(rows.into_iter().map(|(_, f)| f).collect())
    }

    // -----------------------------------------------------------------
    // Memory bank references
    // -----------------------------------------------------------------

    /// Whether this root predates explicit bank selection. Read the immutable
    /// genesis settings, so edits or deletion in later settings (or changes to
    /// editable config/meta) cannot make a new Agent look like a legacy root.
    pub(crate) async fn has_legacy_self_memory(&self) -> anyhow::Result<bool> {
        let root = self.database.get_entry(self.database.root_id()).await?;
        let genesis = Doc::decode(root.data(eidetica::constants::SETTINGS)?)?;
        match genesis.get_literal(MEMORY_MODE_KEY) {
            None if !genesis.is_tombstone_literal(MEMORY_MODE_KEY) => Ok(true),
            Some(Value::Text(mode)) if mode == NO_SELF_MEMORY_V1 => Ok(false),
            _ => anyhow::bail!("Invalid or unsupported Agent memory mode"),
        }
    }

    pub(crate) async fn require_self_memory(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.has_legacy_self_memory().await?, NO_SELF_MEMORY);
        Ok(())
    }

    /// List registered bank references, excluding legacy self memory.
    pub async fn list_memory_banks(&self) -> anyhow::Result<Vec<MemoryBankRef>> {
        let txn = self.database.new_transaction().await?;
        let store = txn
            .get_store::<Table<MemoryBankRef>>(MEMORY_BANKS_STORE)
            .await?;
        let rows = store.search(|_: &MemoryBankRef| true).await?;
        Ok(rows.into_iter().map(|(_, r)| r).collect())
    }

    /// Add or update a memory bank reference. If a row with the same
    /// `name` exists, it's replaced so the permission / db_id reflect the
    /// latest grant. `name` is the caller-supplied peer-local alias.
    pub async fn attach_memory_bank(&self, bank_ref: MemoryBankRef) -> anyhow::Result<()> {
        self.write_memory_bank_ref(bank_ref, true).await
    }

    /// Add a new reference without replacing an alias that appeared after
    /// the operator's create-and-grant preflight.
    pub(crate) async fn attach_new_memory_bank(
        &self,
        bank_ref: MemoryBankRef,
    ) -> anyhow::Result<()> {
        self.write_memory_bank_ref(bank_ref, false).await
    }

    async fn write_memory_bank_ref(
        &self,
        bank_ref: MemoryBankRef,
        replace: bool,
    ) -> anyhow::Result<()> {
        let txn = self.database.new_transaction().await?;
        let store = txn
            .get_store::<Table<MemoryBankRef>>(MEMORY_BANKS_STORE)
            .await?;
        let existing = store
            .search(|r: &MemoryBankRef| r.name == bank_ref.name)
            .await?;
        anyhow::ensure!(
            replace || existing.is_empty(),
            "Agent already has a memory bank reference named '{}'",
            bank_ref.name
        );
        for (id, _) in existing {
            store.delete(&id).await?;
        }
        store.insert(bank_ref).await?;
        txn.commit().await?;
        Ok(())
    }

    /// Remove the reference with the given peer-local name. Returns true
    /// if a row was removed. No-op on an unknown name.
    pub async fn detach_memory_bank(&self, name: &str) -> anyhow::Result<bool> {
        let txn = self.database.new_transaction().await?;
        let store = txn
            .get_store::<Table<MemoryBankRef>>(MEMORY_BANKS_STORE)
            .await?;
        let existing = store.search(|r: &MemoryBankRef| r.name == name).await?;
        let removed = !existing.is_empty();
        for (id, _) in existing {
            store.delete(&id).await?;
        }
        txn.commit().await?;
        Ok(removed)
    }

    /// Find a single bank reference by its peer-local name. Used by the
    /// recall/remember tool path to resolve `bank` parameter → `db_id`.
    pub async fn find_memory_bank(&self, name: &str) -> anyhow::Result<Option<MemoryBankRef>> {
        let txn = self.database.new_transaction().await?;
        let store = txn
            .get_store::<Table<MemoryBankRef>>(MEMORY_BANKS_STORE)
            .await?;
        let mut rows = store.search(|r: &MemoryBankRef| r.name == name).await?;
        Ok(rows.pop().map(|(_, r)| r))
    }

    // -----------------------------------------------------------------
    // Skill bank references
    // -----------------------------------------------------------------
    //
    // Mirrors the memory-bank ref machinery one-for-one. Same semantics
    // (peer-local alias + db_id + permission), same upsert-by-name +
    // detach-by-name behaviour. Kept as a parallel API instead of
    // generic so the eidetica `Table<T>` rows can stay strongly typed
    // and the call sites read naturally.

    /// List every external skill bank this agent has been granted
    /// access to. The agent's own `skills` store is not included —
    /// self skills are implicit.
    pub async fn list_skill_banks(&self) -> anyhow::Result<Vec<SkillBankRef>> {
        let txn = self.database.new_transaction().await?;
        let store = txn
            .get_store::<Table<SkillBankRef>>(SKILL_BANKS_STORE)
            .await?;
        let rows = store.search(|_: &SkillBankRef| true).await?;
        Ok(rows.into_iter().map(|(_, r)| r).collect())
    }

    /// Add or update a skill bank reference. Replaces any existing row
    /// with the same `name`.
    pub async fn attach_skill_bank(&self, bank_ref: SkillBankRef) -> anyhow::Result<()> {
        let txn = self.database.new_transaction().await?;
        let store = txn
            .get_store::<Table<SkillBankRef>>(SKILL_BANKS_STORE)
            .await?;
        let existing = store
            .search(|r: &SkillBankRef| r.name == bank_ref.name)
            .await?;
        for (id, _) in existing {
            store.delete(&id).await?;
        }
        store.insert(bank_ref).await?;
        txn.commit().await?;
        Ok(())
    }

    /// Remove the skill bank reference with the given name. Returns
    /// true if a row was removed.
    pub async fn detach_skill_bank(&self, name: &str) -> anyhow::Result<bool> {
        let txn = self.database.new_transaction().await?;
        let store = txn
            .get_store::<Table<SkillBankRef>>(SKILL_BANKS_STORE)
            .await?;
        let existing = store.search(|r: &SkillBankRef| r.name == name).await?;
        let removed = !existing.is_empty();
        for (id, _) in existing {
            store.delete(&id).await?;
        }
        txn.commit().await?;
        Ok(removed)
    }

    /// Find a single skill bank reference by its peer-local name.
    pub async fn find_skill_bank(&self, name: &str) -> anyhow::Result<Option<SkillBankRef>> {
        let txn = self.database.new_transaction().await?;
        let store = txn
            .get_store::<Table<SkillBankRef>>(SKILL_BANKS_STORE)
            .await?;
        let mut rows = store.search(|r: &SkillBankRef| r.name == name).await?;
        Ok(rows.pop().map(|(_, r)| r))
    }
}

/// DB name used in eidetica settings — `find_database` idempotency key.
pub fn agent_db_name(display_name: &str) -> String {
    format!("agent:{display_name}")
}

/// Create a new Agent DB. Generates a fresh key on `user`, creates the DB
/// signed by that key with `name: agent:<display_name>` in settings, then
/// populates the config/meta stores from `agent_cfg` and `meta`. Returns
/// the DB handle alongside the fresh pubkey so the caller can register it
/// in the agents-I-host index.
pub async fn create_agent_db(
    user: &mut AccountSession,
    display_name: &str,
    agent_cfg: &AgentDbConfig,
    meta: &AgentMeta,
) -> anyhow::Result<(AgentDb, PublicKey)> {
    create_agent_db_inner(user, display_name, agent_cfg, meta, false).await
}

#[cfg(test)]
pub(crate) async fn create_legacy_agent_fixture(
    user: &mut AccountSession,
    display_name: &str,
    agent_cfg: &AgentDbConfig,
    meta: &AgentMeta,
) -> anyhow::Result<(AgentDb, PublicKey)> {
    create_agent_db_inner(user, display_name, agent_cfg, meta, true).await
}

async fn create_agent_db_inner(
    user: &mut AccountSession,
    display_name: &str,
    agent_cfg: &AgentDbConfig,
    meta: &AgentMeta,
    legacy: bool,
) -> anyhow::Result<(AgentDb, PublicKey)> {
    ensure!(
        agent_cfg.role_binding.is_none(),
        "use the Role binding operations after creating the Agent"
    );
    crate::agent_bundle::validate(agent_cfg)?;
    let key = user
        .add_private_key(Some(&format!("agent:{display_name}")))
        .await?;
    let mut settings = Doc::new();
    settings.set("name", agent_db_name(display_name).as_str());
    if !legacy {
        settings.set(MEMORY_MODE_KEY, NO_SELF_MEMORY_V1);
    }
    let database = user.create_database(settings, &key).await?;
    info!(
        agent = display_name,
        db_id = %database.root_id(),
        key = %key,
        "Created Agent DB"
    );

    let agent_db = AgentDb::from_database(database);
    agent_db.ensure_stores().await?;
    agent_db.write_config(agent_cfg).await?;
    agent_db.write_meta(meta).await?;
    crate::db_kind::write_marker(
        agent_db.database(),
        crate::db_kind::KIND_AGENT,
        display_name,
    )
    .await?;
    // The creating peer is the natural home for agent-owned Fresh timer
    // fires. Co-owners invited later don't override this unless
    // `/agent rehost --agent` is run explicitly.
    crate::db_kind::write_agent_home_pubkey(agent_db.database(), &key).await?;
    Ok((agent_db, key))
}

/// Look up an existing Agent DB by display name. Returns `(AgentDb, pubkey)`
/// where pubkey is the key this user holds for the DB. Returns `None` if no
/// DB with the given display name is tracked by this user.
pub async fn find_agent_db(
    user: &AccountSession,
    display_name: &str,
) -> Option<(AgentDb, PublicKey)> {
    let name = agent_db_name(display_name);
    // `find_database` returns `Err(DatabaseNotFoundByName)` when no matches —
    // collapse any lookup error to None; real errors surface on subsequent
    // operations.
    let database = user.find_database(&name).await.ok()?.into_iter().next()?;
    let pubkey = user.find_key(database.root_id()).ok().flatten()?;
    Some((AgentDb::from_database(database), pubkey))
}

/// One bootstrapped agent: the opened DB plus the pubkey this peer holds for it.
#[derive(Clone)]
pub struct BootstrappedAgent {
    pub db: AgentDb,
    pub pubkey: PublicKey,
    /// True only when this bootstrap created the DB, not when it reused one.
    pub created: bool,
}

/// Ensure the given agent has an AgentDb on this peer. Creates one with
/// default config/meta if it doesn't exist. Idempotent. Test and fixture
/// setup only: production creates agents through `/agent new`.
pub async fn ensure_agent_db(
    user: &mut AccountSession,
    display_name: &str,
) -> anyhow::Result<BootstrappedAgent> {
    if let Some((db, pubkey)) = find_agent_db(user, display_name).await {
        db.ensure_stores().await?;
        return Ok(BootstrappedAgent {
            db,
            pubkey,
            created: false,
        });
    }
    let meta = AgentMeta {
        display_name: Some(display_name.to_string()),
        ..Default::default()
    };
    let (db, pubkey) =
        create_agent_db(user, display_name, &AgentDbConfig::default(), &meta).await?;
    Ok(BootstrappedAgent {
        db,
        pubkey,
        created: true,
    })
}

fn validate_schedule_trigger(trigger: &Trigger) -> anyhow::Result<()> {
    let Trigger::Interval { period } = trigger else {
        return Ok(());
    };
    if period.is_zero() {
        anyhow::bail!("interval period must be greater than zero");
    }
    if chrono::Duration::from_std(*period).is_err() {
        anyhow::bail!("interval period cannot be represented by chrono");
    }
    if next_interval_fire(*period, Utc::now()).is_none() {
        anyhow::bail!("interval period cannot produce a future fire safely");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use eidetica::backend::database::InMemory;
    use eidetica::{Instance, NewAccount};

    /// Test-only fixture: build a fresh in-memory `Instance` and return a
    /// logged-in account session against it. Each test gets an isolated peer.
    async fn test_peer_user() -> AccountSession {
        let backend = InMemory::new();
        let (_instance, user) = Instance::create_backend(
            Box::new(backend),
            NewAccount::with_password("test", "test-password"),
        )
        .await
        .unwrap();
        user
    }

    #[tokio::test]
    async fn invalid_genesis_memory_mode_is_not_legacy() {
        let mut user = test_peer_user().await;
        let key = user.get_default_key().unwrap();
        for value in [Value::Deleted, Value::Int(1), Value::Text("future".into())] {
            let mut settings = Doc::new();
            settings.set(MEMORY_MODE_KEY, value);
            let db = user.create_database(settings, &key).await.unwrap();
            let agent = AgentDb::from_database(db);
            assert!(agent.has_legacy_self_memory().await.is_err());
        }
    }

    #[tokio::test]
    async fn config_round_trip() {
        let mut user = test_peer_user().await;
        let mut cfg: AgentDbConfig = serde_json::from_value(serde_json::json!({
            "system_prompt": "Research prompt.",
            "system_prompt_files": ["notes.v1.md"],
            "prompt_sources": {"version": 1, "files": {"notes.v1.md": "First\n\n"}},
            "model": null,
            "tools": ["web_fetch", "calculate"],
            "workers": [{"name": "helper", "tools": []}],
            "max_spawn_depth": u32::MAX,
            "autonomous": true,
            "presets": { "p": {}, "p.deep": {}, "": {}, "~number": {}, "研究": {} },
            "grants": {"mcp.tool": {"shell": {"allow": []}, "network": {}}}
        }))
        .unwrap();
        cfg.max_context_tokens = Some(usize::MAX);
        let meta = AgentMeta {
            display_name: Some("researcher".to_string()),
            description: Some("digs into sources".to_string()),
            capabilities: None,
            avatar: None,
        };

        let (db, pubkey) = create_agent_db(&mut user, "researcher", &cfg, &meta)
            .await
            .unwrap();

        assert_eq!(db.read_config().await.unwrap(), cfg);
        assert_eq!(db.read_meta().await.unwrap(), meta);
        let txn = db.database().new_transaction().await.unwrap();
        let store = txn.get_store::<DocStore>(CONFIG_STORE).await.unwrap();
        let record = store.get_node("value").await.unwrap();
        assert!(record.is_atomic());
        assert_eq!(record.get_as::<i64>("version"), Some(1));
        let fields = record.get("fields").unwrap().as_doc().unwrap();
        assert!(fields.get("model").unwrap().is_null());
        assert_eq!(
            fields.get_as::<i64>("max_spawn_depth"),
            Some(u32::MAX.into())
        );
        assert_eq!(fields.get("tools").unwrap().as_list().unwrap().len(), 2);
        assert!(fields.get("prompt_sources").unwrap().as_doc().is_some());
        // The app record intentionally fails the old Text-only reader.
        assert!(!store.get_string("value").await.unwrap_err().is_not_found());
        // Returned pubkey is an actual key the user holds for this DB.
        assert_eq!(user.find_key(&db.id()).unwrap(), Some(pubkey));
    }

    #[tokio::test]
    async fn generic_config_creation_and_writes_cannot_change_role_binding() {
        use crate::role_db::{RoleBinding, RoleDb, RolePin};

        let (mut user, db) = peer_with_agent_db().await;
        let (role, key) = RoleDb::create(&mut user, "reviewer", "Review changes.")
            .await
            .unwrap();
        let unbound = db.read_config().await.unwrap();
        let mut bound = unbound.clone();
        bound.role_binding = Some(RoleBinding::V1 {
            pin: RolePin {
                role_id: role.id().to_string(),
                revision: role.read(None).await.unwrap().revision,
                reader_key: key.to_string(),
            },
            routing: false,
        });

        let key_count = user.list_keys().unwrap().len();
        let db_count = user.databases().await.unwrap().len();
        assert!(
            create_agent_db(&mut user, "refused", &bound, &AgentMeta::default())
                .await
                .is_err()
        );
        assert_eq!(user.list_keys().unwrap().len(), key_count);
        assert_eq!(user.databases().await.unwrap().len(), db_count);

        let at = db.database().snapshot().await.unwrap();
        assert!(db.write_config(&bound).await.is_err());
        assert_eq!(db.database().snapshot().await.unwrap(), at);
        db.write_config_with_expected_binding(&bound, None)
            .await
            .unwrap();

        let mut consent = bound.clone();
        let Some(RoleBinding::V1 { routing, .. }) = consent.role_binding.as_mut() else {
            unreachable!();
        };
        *routing = true;
        let at = db.database().snapshot().await.unwrap();
        assert!(db.write_config(&unbound).await.is_err());
        assert!(db.write_config(&consent).await.is_err());
        assert_eq!(db.database().snapshot().await.unwrap(), at);
        db.write_config_with_expected_binding(&consent, bound.role_binding.as_ref())
            .await
            .unwrap();

        let at = db.database().snapshot().await.unwrap();
        assert!(db.write_config(&bound).await.is_err());
        assert!(
            db.write_config_with_expected_binding(&unbound, bound.role_binding.as_ref())
                .await
                .is_err()
        );
        assert_eq!(db.database().snapshot().await.unwrap(), at);
        consent.model = Some("new-model".into());
        db.write_config(&consent).await.unwrap();
        assert_eq!(db.read_config().await.unwrap(), consent);
    }

    #[tokio::test]
    async fn record_reads_default_only_when_missing() {
        use crate::memory_bank_db::{MemoryBankDb, MemoryBankMeta};
        use crate::skill_bank_db::{SkillBankDb, SkillBankMeta};

        let mut user = test_peer_user().await;
        let key = user.get_default_key().unwrap();
        let database = user.create_database(Doc::new(), &key).await.unwrap();
        let agent = AgentDb::from_database(database.clone());
        let memory = MemoryBankDb::from_database(database.clone());
        let skills = SkillBankDb::from_database(database.clone());

        assert_eq!(agent.read_config().await.unwrap(), AgentDbConfig::default());
        assert_eq!(agent.read_meta().await.unwrap(), AgentMeta::default());
        assert_eq!(memory.read_meta().await.unwrap(), MemoryBankMeta::default());
        assert_eq!(skills.read_meta().await.unwrap(), SkillBankMeta::default());

        let txn = database.new_transaction().await.unwrap();
        for name in ["config", "meta"] {
            let store = txn.get_store::<DocStore>(name).await.unwrap();
            store.set("value", 42i64).await.unwrap();
        }
        txn.commit().await.unwrap();

        // A present scalar of the wrong type is a storage error, not absence.
        for error in [
            agent.read_config().await.unwrap_err(),
            agent.read_meta().await.unwrap_err(),
            memory.read_meta().await.unwrap_err(),
            skills.read_meta().await.unwrap_err(),
        ] {
            assert!(
                !error
                    .downcast_ref::<eidetica::Error>()
                    .unwrap()
                    .is_not_found()
            );
        }
    }

    #[tokio::test]
    async fn legacy_record_reads_propagate_json_errors() {
        use crate::memory_bank_db::MemoryBankDb;
        use crate::skill_bank_db::SkillBankDb;

        let (_user, agent) = peer_with_agent_db().await;
        let memory = MemoryBankDb::from_database(agent.database().clone());
        let skills = SkillBankDb::from_database(agent.database().clone());

        // Both malformed JSON and valid JSON with incompatible field types.
        for json in ["{", r#"{"system_prompt":42,"display_name":42}"#] {
            let txn = agent.database().new_transaction().await.unwrap();
            for name in ["config", "meta"] {
                let store = txn.get_store::<DocStore>(name).await.unwrap();
                store.set_string("value", json).await.unwrap();
            }
            txn.commit().await.unwrap();

            for error in [
                agent.read_config().await.unwrap_err(),
                agent.read_meta().await.unwrap_err(),
                memory.read_meta().await.unwrap_err(),
                skills.read_meta().await.unwrap_err(),
            ] {
                assert!(error.is::<serde_json::Error>());
            }
        }
    }

    #[tokio::test]
    async fn native_write_leaves_signed_legacy_history_and_metadata_markers_intact() {
        use eidetica::crdt::{Codec, doc::Value};

        let (_user, agent) = peer_with_agent_db().await;
        let database = agent.database();
        let txn = database.new_transaction().await.unwrap();
        let legacy_cfg =
            r#"{"system_prompt":"old","presets":{"obsolete":{}},"tools":["one","two"]}"#;
        let legacy_meta = r#"{"display_name":"label","description":"legacy"}"#;
        for (name, json) in [(CONFIG_STORE, legacy_cfg), (META_STORE, legacy_meta)] {
            txn.get_store::<DocStore>(name)
                .await
                .unwrap()
                .set_string("value", json)
                .await
                .unwrap();
        }
        let old_id = txn.commit().await.unwrap();
        let old_tip = database.snapshot().await.unwrap();
        let old_entry = database.get_entry(old_id.clone()).await.unwrap();
        let old_bytes = old_entry.to_dagcbor().unwrap();
        let cfg = agent.read_config().await.unwrap();
        let meta = agent.read_meta().await.unwrap();
        assert_eq!(cfg.system_prompt, "old");
        assert_eq!(meta.description.as_deref(), Some("legacy"));
        assert_eq!(
            database.snapshot().await.unwrap(),
            old_tip,
            "read must not convert"
        );
        let home = crate::db_kind::read_agent_home_pubkey(database).await;

        agent.write_config(&cfg).await.unwrap();
        let after = database.snapshot().await.unwrap();
        let [tip] = after.tips() else {
            panic!("expected one write")
        };
        let entry = database.get_entry(tip.clone()).await.unwrap();
        assert_eq!(entry.parents().unwrap(), old_tip.tips());
        assert_eq!(entry.subtrees(), [CONFIG_STORE]);
        assert!(database.verify_entry_signature(tip.clone()).await.unwrap());
        assert_eq!(ID::from_dagcbor_bytes(entry.to_dagcbor().unwrap()), *tip);
        let delta = Doc::decode(entry.data(CONFIG_STORE).unwrap()).unwrap();
        assert!(matches!(delta.get("value"), Some(Value::Doc(doc)) if doc.is_atomic()));
        assert_eq!(agent.read_config().await.unwrap(), cfg);
        assert_eq!(agent.read_meta().await.unwrap(), meta);

        let replacement = AgentDbConfig {
            tools: Some(vec![]),
            ..Default::default()
        };
        agent.write_config(&replacement).await.unwrap();
        assert_eq!(agent.read_config().await.unwrap(), replacement);

        agent.write_meta(&AgentMeta::default()).await.unwrap();
        assert_eq!(agent.read_meta().await.unwrap(), AgentMeta::default());
        assert_eq!(crate::db_kind::read_agent_home_pubkey(database).await, home);
        assert_eq!(
            crate::db_kind::read_marker(database).await,
            Some(("agent".into(), "alpha".into()))
        );

        let historical = database.new_transaction_at(&old_tip).await.unwrap();
        for (name, json) in [(CONFIG_STORE, legacy_cfg), (META_STORE, legacy_meta)] {
            let store = historical.get_store::<DocStore>(name).await.unwrap();
            assert_eq!(store.get_string("value").await.unwrap(), json);
        }
        assert!(
            database
                .verify_entry_signature(old_id.clone())
                .await
                .unwrap()
        );
        assert_eq!(
            database
                .get_entry(old_id)
                .await
                .unwrap()
                .to_dagcbor()
                .unwrap(),
            old_bytes
        );
    }

    #[tokio::test]
    async fn config_ignores_unknown_settings() {
        let mut user = test_peer_user().await;
        let (db, _) = create_agent_db(
            &mut user,
            "chaz",
            &AgentDbConfig::default(),
            &AgentMeta::default(),
        )
        .await
        .unwrap();
        let raw = serde_json::json!({
            "max_iterations": 30,
            "future_setting": true,
            "presets": {"deep": {"max_iterations": 30}},
            "workers": [{
                "name": "researcher",
                "max_iterations": 30,
                "presets": {"deep": {"max_iterations": 30}}
            }]
        });
        crate::agent_record::write(db.database(), CONFIG_STORE, &raw)
            .await
            .unwrap();
        let cfg = db.read_config().await.unwrap();
        assert_eq!(cfg.max_spawn_depth, None);
        assert_eq!(cfg.presets["deep"].max_spawn_depth, None);
        assert_eq!(cfg.workers[0].max_spawn_depth, None);
        assert_eq!(cfg.workers[0].presets["deep"].max_spawn_depth, None);
    }

    #[tokio::test]
    async fn bound_config_reads_one_revision_and_keeps_failures_distinct() {
        use BoundConfigError::*;
        let (mut user, agent) = peer_with_agent_db().await;
        let db = agent.database();
        let at = db.snapshot().await.unwrap();
        let first = agent.read_config().await.unwrap();
        let (cfg, reference) = agent.read_config_bound(&at).await.unwrap();
        assert_eq!(cfg, first);
        assert_eq!(reference.frontier, at);

        let second = AgentDbConfig {
            system_prompt: "second".into(),
            ..Default::default()
        };
        agent.write_config(&second).await.unwrap();
        assert_eq!(agent.read_config_ref(&reference).await.unwrap(), first);
        let now = db.snapshot().await.unwrap();
        let (cfg, current) = agent.read_config_bound(&now).await.unwrap();
        assert_eq!(cfg, second);
        assert_ne!(current.record_digest, reference.record_digest);
        assert_eq!(db.snapshot().await.unwrap(), now, "reads write nothing");

        let set = async |value: Value| {
            let txn = db.new_transaction().await.unwrap();
            let store = txn.get_store::<DocStore>(CONFIG_STORE).await.unwrap();
            store.set("value", value).await.unwrap();
            txn.commit().await.unwrap();
            let at = db.snapshot().await.unwrap();
            agent.read_config_bound(&at).await.unwrap_err()
        };
        let mut newer = Doc::atomic();
        newer.set("version", 2i64);
        newer.set("fields", Doc::new());
        assert!(matches!(set(Value::Doc(newer)).await, Unsupported(_)));
        for corrupt in [Value::Int(42), Value::Doc(Doc::new()), "{".into()] {
            assert!(matches!(set(corrupt).await, Integrity(_)));
        }
        let txn = db.new_transaction().await.unwrap();
        let store = txn.get_store::<DocStore>(CONFIG_STORE).await.unwrap();
        store.delete("value").await.unwrap();
        txn.commit().await.unwrap();
        let deleted = db.snapshot().await.unwrap();
        let root = Snapshot::from([agent.id()]);
        for absent in [&deleted, &root] {
            assert_eq!(agent.read_config_bound(absent).await, Err(Missing));
            assert_eq!(
                agent.read_config_at(absent).await.unwrap(),
                AgentDbConfig::default(),
                "the unbound read still defaults"
            );
        }

        let edited = async |edit: fn(&mut RecordRef)| {
            let mut reference = reference.clone();
            edit(&mut reference);
            agent.read_config_ref(&reference).await.unwrap_err()
        };
        assert!(matches!(edited(|r| r.format = 2).await, Unsupported(_)));
        assert!(matches!(
            edited(|r| r.member = Some(0)).await,
            Unsupported(_)
        ));
        assert!(matches!(
            edited(|r| r.store = "meta".into()).await,
            Unsupported(_)
        ));
        assert!(matches!(
            edited(|r| r.database = "x".into()).await,
            InvalidScope(_)
        ));
        assert!(matches!(
            edited(|r| r.record_digest = "0".repeat(64)).await,
            Integrity(_)
        ));
        assert!(matches!(
            edited(|r| r.frontier = Snapshot::from([ID::from_bytes(b"unheld")])).await,
            Unavailable(_)
        ));
        let key = user.get_default_key().unwrap();
        let other = user.create_database(Doc::new(), &key).await.unwrap();
        assert!(matches!(
            agent
                .read_config_bound(&other.snapshot().await.unwrap())
                .await,
            Err(InvalidScope(_))
        ));
        // Stored but not accepted is out of scope, whatever the handle allows.
        agent.write_config(&first).await.unwrap();
        let unaccepted = db.snapshot().await.unwrap();
        db.instance()
            .unwrap()
            .demote_to_unverified(db.root_id(), &unaccepted.tips()[0])
            .await
            .unwrap();
        let diagnostic = AgentDb::from_database(db.clone().allow_unverified());
        assert!(matches!(
            diagnostic.read_config_bound(&unaccepted).await,
            Err(InvalidScope(_))
        ));

        // A local handle needs a member key, though storage would serve it.
        let stranger = eidetica::PrivateKey::generate();
        let keyless = Database::open(&db.instance().unwrap(), db.root_id())
            .await
            .unwrap();
        for handle in [keyless.clone(), keyless.with_key(stranger)] {
            assert!(matches!(
                AgentDb::from_database(handle)
                    .read_config_ref(&reference)
                    .await,
                Err(Unauthorized(_))
            ));
        }
        assert_eq!(agent.read_config_ref(&reference).await.unwrap(), first);
    }

    #[tokio::test]
    async fn bound_config_service_reader_needs_only_read_and_keeps_its_refusal() {
        use eidetica::auth::types::{AuthKey, Permission, SigKey};
        let (owner, agent) = peer_with_agent_db().await;
        let host = agent.database().instance().unwrap();
        let at = agent.database().snapshot().await.unwrap();
        owner
            .admin()
            .await
            .unwrap()
            .create_account(NewAccount::with_password("reader", "test-password"))
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("service.sock");
        let server = eidetica::service::ServiceServer::bind(host, &socket)
            .await
            .unwrap();
        let (shutdown, receiver) = tokio::sync::watch::channel(());
        let task = tokio::spawn(server.run(receiver));
        let client = Instance::connect(format!("unix://{}", socket.display()))
            .await
            .unwrap();
        client
            .login_account("reader", "test-password")
            .await
            .unwrap();
        let key = eidetica::PrivateKey::generate();
        let public = key.public_key();
        let grant = async |auth| {
            let txn = agent.database().new_transaction().await.unwrap();
            let settings = txn.get_settings().unwrap();
            settings.set_auth_key(&public, auth).await.unwrap();
            txn.commit().await.unwrap();
        };
        grant(AuthKey::active(Some("reader"), Permission::Read)).await;
        // Creating its own database proves possession of the key to the service.
        Database::create(&client, key.clone(), Doc::new())
            .await
            .unwrap();
        let remote = Database::open_remote(
            &client,
            client.remote_connection().unwrap(),
            &agent.id(),
            SigKey::from_pubkey(&public),
        )
        .await
        .unwrap()
        .with_key(key);
        assert!(remote.backend().unwrap().local_engine().is_none());
        let remote = AgentDb::from_database(remote);
        let (cfg, reference) = remote.read_config_bound(&at).await.unwrap();
        assert_eq!(cfg, agent.read_config().await.unwrap());
        assert_eq!(agent.read_config_ref(&reference).await.unwrap(), cfg);

        let txn = agent.database().new_transaction().await.unwrap();
        txn.get_settings()
            .unwrap()
            .revoke_auth_key(&public)
            .await
            .unwrap();
        txn.commit().await.unwrap();
        assert!(matches!(
            remote.read_config_ref(&reference).await,
            Err(BoundConfigError::Unauthorized(_))
        ));
        assert_eq!(agent.read_config_ref(&reference).await.unwrap(), cfg);
        drop(shutdown);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn create_agent_writes_creator_as_agent_level_home_pubkey() {
        let mut user = test_peer_user().await;
        let cfg = AgentDbConfig::default();
        let meta = AgentMeta {
            display_name: Some("alpha".to_string()),
            ..Default::default()
        };
        let (db, pubkey) = create_agent_db(&mut user, "alpha", &cfg, &meta)
            .await
            .unwrap();

        let home = crate::db_kind::read_agent_home_pubkey(db.database()).await;
        assert_eq!(home, Some(pubkey));
    }

    #[tokio::test]
    async fn reopen_by_id() {
        let mut user = test_peer_user().await;
        let cfg = AgentDbConfig {
            ..Default::default()
        };
        let meta = AgentMeta {
            display_name: Some("r".to_string()),
            ..Default::default()
        };
        let (db, _) = create_agent_db(&mut user, "r", &cfg, &meta).await.unwrap();
        let id = db.id();

        let reopened = user.open_database(&id).await.unwrap();
        let agent_db = AgentDb::from_database(reopened);
        assert_eq!(agent_db.read_config().await.unwrap(), cfg);
        assert_eq!(agent_db.read_meta().await.unwrap(), meta);
    }

    // -------------------------------------------------------------------------
    // Provider catalog (metadata only)
    // -------------------------------------------------------------------------

    const PROVIDER_A: &str = "bafyreibog4r3zw5d53sv5u72tms2vz5ye5eudvmqc7tfpn2bjfyebqtqzm";
    const PROVIDER_B: &str = "bafyreibog4r3zw5d53sv5u72tms2vz5ye5eudvmqc7tfpn2bjfyebqtqzi";

    fn provider(db_id: &str) -> ProviderRef {
        ProviderRef {
            db_id: db_id.into(),
            display_name: "environment".into(),
            peer_pubkey: None,
            sync_addresses: vec![],
        }
    }

    #[test]
    fn provider_schema_and_old_config_compatibility() {
        assert_eq!(PROVIDERS_STORE, "providers");
        let minimal = format!(r#"{{"db_id":"{PROVIDER_A}","display_name":"environment"}}"#);
        assert_eq!(
            serde_json::to_string(&provider(PROVIDER_A)).unwrap(),
            minimal
        );
        assert_eq!(
            serde_json::from_str::<ProviderRef>(&minimal).unwrap(),
            provider(PROVIDER_A)
        );
        let routed = ProviderRef {
            peer_pubkey: Some("routing-only".into()),
            sync_addresses: vec![("http".into(), "http://localhost:8080".into())],
            ..provider(PROVIDER_A)
        };
        assert_eq!(
            serde_json::to_string(&routed).unwrap(),
            format!(
                r#"{{"db_id":"{PROVIDER_A}","display_name":"environment","peer_pubkey":"routing-only","sync_addresses":[["http","http://localhost:8080"]]}}"#
            )
        );
        let old: AgentDbConfig =
            serde_json::from_str(r#"{"model":"local","tools":["get_time"]}"#).unwrap();
        assert!(old.default_providers.is_empty());
        let mut encoded = serde_json::to_value(&old).unwrap();
        assert_eq!(encoded["default_providers"], serde_json::json!([]));
        encoded["default_providers"] = serde_json::json!([PROVIDER_A]);
        let new: AgentDbConfig = serde_json::from_value(encoded.clone()).unwrap();
        assert_eq!(new.default_providers, vec![PROVIDER_A]);
        assert_eq!(serde_json::to_value(new).unwrap(), encoded);
    }

    #[test]
    fn provider_selection_is_explicit_deduplicated_and_deterministic() {
        let a = provider(PROVIDER_A);
        let b = provider(PROVIDER_B); // Same label is not the same identity.
        let catalog = vec![a.clone(), b.clone(), a.clone()];
        let defaults = vec![PROVIDER_A.into(), PROVIDER_A.into()];
        assert_eq!(
            select_providers(&catalog, &defaults, None).unwrap(),
            vec![a.clone()]
        );
        assert!(select_providers(&catalog, &[], None).unwrap().is_empty());
        assert!(
            select_providers(&catalog, &defaults, Some(&[]))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            select_providers(&catalog, &defaults, Some(&[PROVIDER_B.into()])).unwrap(),
            vec![b]
        );
        let ids = vec![PROVIDER_A.into(), PROVIDER_B.into(), PROVIDER_A.into()];
        let expected = select_providers(&catalog, &ids, None).unwrap();
        assert_eq!(
            expected
                .iter()
                .map(|r| r.db_id.as_str())
                .collect::<Vec<_>>(),
            vec![PROVIDER_B, PROVIDER_A]
        );
        let mut reversed = catalog.clone();
        reversed.reverse();
        assert_eq!(
            select_providers(&reversed, &ids.into_iter().rev().collect::<Vec<_>>(), None).unwrap(),
            expected
        );
    }

    #[test]
    fn provider_selection_refuses_invalid_unknown_and_conflicting_ids() {
        let a = provider(PROVIDER_A);
        for id in ["", "environment", "invalid", PROVIDER_B] {
            let error = select_providers(std::slice::from_ref(&a), &[id.into()], None).unwrap_err();
            assert!(
                error.to_string().contains(if id == PROVIDER_B {
                    "unknown Provider DB ID"
                } else {
                    "invalid Provider DB ID"
                }),
                "{error:#}"
            );
        }
        assert!(select_providers(&[provider("")], &[], Some(&[])).is_err());
        assert!(
            select_providers(&[provider(&PROVIDER_A.to_uppercase())], &[], None)
                .unwrap_err()
                .to_string()
                .contains("noncanonical Provider DB ID")
        );
        let conflicting = ProviderRef {
            peer_pubkey: Some("other-route".into()),
            ..a.clone()
        };
        for catalog in [vec![a.clone(), conflicting.clone()], vec![conflicting, a]] {
            let error = select_providers(&catalog, &[PROVIDER_A.into()], None).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("conflicting Provider catalog entries")
            );
        }
    }

    #[tokio::test]
    async fn provider_catalog_write_read_permissions_and_existing_session_are_preserved() {
        use eidetica::auth::{AuthKey, SigKey, types::Permission};
        let (_instance, registry) = crate::test_support::fresh_session_registry().await;
        let (admin, admin_key) = registry
            .create_new_agent_db("catalog", &AgentDbConfig::default(), &AgentMeta::default())
            .await
            .unwrap();
        let (_, session) = registry.create_session(Some("existing")).await.unwrap();
        registry
            .attach_agent_to_session(
                &session.root_id().to_string(),
                &crate::hosted_index::DbEntry {
                    db_id: admin.id(),
                    display_name: "catalog".into(),
                    pubkey: admin_key,
                },
            )
            .await
            .unwrap();
        let session_before = session.snapshot().await.unwrap();
        let refs_before = admin.list_session_refs().await.unwrap();
        let keys_before;
        let mut actors = Vec::new();
        {
            let mut user = registry.user_for_tests().await;
            for (label, permission) in [
                ("writer", Permission::Write(0)),
                ("reader", Permission::Read),
            ] {
                let key = user.add_private_key(Some(label)).await.unwrap();
                let txn = admin.database().new_transaction().await.unwrap();
                txn.get_settings()
                    .unwrap()
                    .set_auth_key(&key, AuthKey::active(Some(label), permission))
                    .await
                    .unwrap();
                txn.commit().await.unwrap();
                user.map_key(&key, &admin.id(), SigKey::from_pubkey(&key))
                    .await
                    .unwrap();
                let db = user
                    .open_database_with_key(&admin.id(), &key)
                    .await
                    .unwrap();
                assert_eq!(db.current_permission().await.unwrap(), permission);
                actors.push(AgentDb::from_database(db));
            }
            keys_before = user.list_keys().unwrap().len();
        }
        let writer = &actors[0];
        let reader = &actors[1];
        let auth_before = serde_json::to_value(
            admin
                .database()
                .get_settings()
                .await
                .unwrap()
                .auth_snapshot()
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(reader.list_providers().await.unwrap().is_empty());
        writer.upsert_provider(provider(PROVIDER_A)).await.unwrap();
        writer.upsert_provider(provider(PROVIDER_B)).await.unwrap();
        writer
            .set_default_providers(&[PROVIDER_A.into(), PROVIDER_A.into()])
            .await
            .unwrap();
        let edited = ProviderRef {
            display_name: "renamed".into(),
            peer_pubkey: Some("routing-only".into()),
            sync_addresses: vec![("http".into(), "http://localhost:9090".into())],
            ..provider(PROVIDER_A)
        };
        writer.upsert_provider(edited.clone()).await.unwrap();
        assert_eq!(
            reader.find_provider(PROVIDER_A).await.unwrap(),
            Some(edited.clone())
        );
        let catalog = reader.list_providers().await.unwrap();
        assert_eq!(catalog, vec![provider(PROVIDER_B), edited.clone()]);
        let txn = reader.database().new_transaction().await.unwrap();
        let raw_rows = txn
            .get_store::<Table<serde_json::Value>>(PROVIDERS_STORE)
            .await
            .unwrap()
            .search(|row| row["db_id"] == PROVIDER_A)
            .await
            .unwrap();
        assert_eq!(raw_rows.len(), 1);
        assert_eq!(
            raw_rows[0].1,
            serde_json::json!({"db_id":PROVIDER_A, "display_name":"renamed", "peer_pubkey":"routing-only", "sync_addresses":[["http","http://localhost:9090"]]})
        );
        assert_eq!(
            select_providers(
                &catalog,
                &reader.read_config().await.unwrap().default_providers,
                None
            )
            .unwrap(),
            vec![edited]
        );
        // Every failed native mutation uses valid data and leaves both stores unchanged.
        for error in [
            reader
                .upsert_provider(provider(PROVIDER_A))
                .await
                .unwrap_err(),
            reader
                .set_default_providers(&[PROVIDER_B.into()])
                .await
                .unwrap_err(),
            reader.remove_provider(PROVIDER_A).await.unwrap_err(),
        ] {
            assert!(
                error.downcast_ref::<eidetica::Error>().is_some(),
                "{error:#}"
            );
        }
        assert_eq!(reader.list_providers().await.unwrap(), catalog);
        assert_eq!(
            reader.read_config().await.unwrap().default_providers,
            vec![PROVIDER_A]
        );
        writer.set_default_providers(&[]).await.unwrap();
        assert!(
            reader
                .read_config()
                .await
                .unwrap()
                .default_providers
                .is_empty()
        );
        writer
            .set_default_providers(&[PROVIDER_A.into()])
            .await
            .unwrap();
        assert!(writer.remove_provider(PROVIDER_A).await.unwrap());
        assert!(reader.find_provider(PROVIDER_A).await.unwrap().is_none());
        assert!(
            reader
                .read_config()
                .await
                .unwrap()
                .default_providers
                .is_empty()
        );
        assert_eq!(
            reader.list_providers().await.unwrap(),
            vec![provider(PROVIDER_B)]
        );
        assert_eq!(admin.list_session_refs().await.unwrap(), refs_before);
        assert_eq!(
            session.snapshot().await.unwrap(),
            session_before,
            "catalog edits must not write any session metadata, attachments or native auth"
        );
        assert_eq!(
            serde_json::to_value(
                admin
                    .database()
                    .get_settings()
                    .await
                    .unwrap()
                    .auth_snapshot()
                    .await
                    .unwrap()
            )
            .unwrap(),
            auth_before
        );
        assert_eq!(
            registry.user_for_tests().await.list_keys().unwrap().len(),
            keys_before
        );
    }

    #[tokio::test]
    async fn provider_remove_prunes_defaults_in_one_entry_preserving_config_and_reopens() {
        use eidetica::crdt::Codec;

        let (user, db) = peer_with_agent_db().await;
        db.upsert_provider(provider(PROVIDER_A)).await.unwrap();
        db.upsert_provider(provider(PROVIDER_B)).await.unwrap();
        let mut raw = serde_json::json!({"model":"local", "tools":["get_time"], "future.setting":{"keep":[1,2]}, "default_providers":[PROVIDER_A, PROVIDER_B, PROVIDER_A]});
        let txn = db.database().new_transaction().await.unwrap();
        txn.get_store::<DocStore>(CONFIG_STORE)
            .await
            .unwrap()
            .set_string(BLOB_KEY, raw.to_string())
            .await
            .unwrap();
        txn.commit().await.unwrap();
        db.set_default_providers(&[PROVIDER_B.into(), PROVIDER_A.into(), PROVIDER_B.into()])
            .await
            .unwrap();
        raw["default_providers"] = serde_json::json!([PROVIDER_B, PROVIDER_A]);
        let txn = db.database().new_transaction().await.unwrap();
        let store = txn.get_store::<DocStore>(CONFIG_STORE).await.unwrap();
        let record = store.get_node(BLOB_KEY).await.unwrap();
        assert!(record.is_atomic());
        assert_eq!(record.get_as::<i64>("version"), Some(1));
        assert_eq!(
            crate::agent_record::read::<serde_json::Value>(db.database(), CONFIG_STORE)
                .await
                .unwrap(),
            raw
        );
        // Simulate repeated IDs from an external config writer before removal.
        raw["default_providers"] = serde_json::json!([PROVIDER_A, PROVIDER_B, PROVIDER_A]);
        crate::agent_record::write(db.database(), CONFIG_STORE, &raw)
            .await
            .unwrap();
        let before = db.database().snapshot().await.unwrap();
        assert!(db.remove_provider(PROVIDER_A).await.unwrap());
        let after = db.database().snapshot().await.unwrap();
        assert_eq!(after.tips().len(), 1);
        let entry = db
            .database()
            .get_entry(after.tips()[0].clone())
            .await
            .unwrap();
        assert_eq!(
            entry.parents().unwrap(),
            before.tips(),
            "no intervening default-only or catalog-only commit"
        );
        // The same entry edits both stores and uses the native config envelope.
        assert!(entry.subtrees().iter().any(|name| name == PROVIDERS_STORE));
        let delta = Doc::decode(entry.data(CONFIG_STORE).unwrap()).unwrap();
        assert!(matches!(delta.get(BLOB_KEY), Some(Value::Doc(record)) if record.is_atomic()));
        raw["default_providers"] = serde_json::json!([PROVIDER_B]);
        assert_eq!(
            crate::agent_record::read::<serde_json::Value>(db.database(), CONFIG_STORE)
                .await
                .unwrap(),
            raw
        );
        assert_eq!(
            db.list_providers().await.unwrap(),
            vec![provider(PROVIDER_B)]
        );
        assert!(!db.remove_provider(PROVIDER_A).await.unwrap());
        let reopened = AgentDb::from_database(user.open_database(&db.id()).await.unwrap());
        assert_eq!(
            reopened.list_providers().await.unwrap(),
            vec![provider(PROVIDER_B)]
        );
        assert_eq!(
            reopened.read_config().await.unwrap().default_providers,
            vec![PROVIDER_B]
        );
        assert_eq!(
            crate::agent_record::read::<serde_json::Value>(reopened.database(), CONFIG_STORE)
                .await
                .unwrap(),
            raw
        );
        // A post-sync dangling default is an error, not an optional provider or fallback.
        raw["default_providers"] = serde_json::json!([PROVIDER_A]);
        crate::agent_record::write(db.database(), CONFIG_STORE, &raw)
            .await
            .unwrap();
        assert!(
            select_providers(
                &db.list_providers().await.unwrap(),
                &db.read_config().await.unwrap().default_providers,
                None
            )
            .is_err()
        );
        assert!(!db.remove_provider(PROVIDER_A).await.unwrap());
        assert!(db.read_config().await.unwrap().default_providers.is_empty());
    }

    #[tokio::test]
    async fn provider_invalid_updates_and_unreadable_config_never_partially_commit() {
        let (_user, db) = peer_with_agent_db().await;
        db.upsert_provider(provider(PROVIDER_A)).await.unwrap();
        db.set_default_providers(&[PROVIDER_A.into()])
            .await
            .unwrap();
        let before = db.database().snapshot().await.unwrap();
        assert!(
            db.set_default_providers(&[PROVIDER_B.into()])
                .await
                .is_err()
        );
        assert!(db.upsert_provider(provider("environment")).await.is_err());
        assert_eq!(db.database().snapshot().await.unwrap(), before);
        for bad in [
            serde_json::json!(42),
            serde_json::json!("{"),
            serde_json::json!(r#"{"default_providers":null}"#),
            serde_json::json!(r#"{"tools":42}"#),
        ] {
            let txn = db.database().new_transaction().await.unwrap();
            let store = txn.get_store::<DocStore>(CONFIG_STORE).await.unwrap();
            if let Some(text) = bad.as_str() {
                store.set_string(BLOB_KEY, text).await.unwrap();
            } else {
                store.set(BLOB_KEY, 42i64).await.unwrap();
            }
            txn.commit().await.unwrap();
            let before = db.database().snapshot().await.unwrap();
            assert!(db.read_config().await.is_err());
            assert!(db.set_default_providers(&[]).await.is_err());
            assert!(db.remove_provider(PROVIDER_A).await.is_err());
            assert_eq!(db.database().snapshot().await.unwrap(), before);
            assert_eq!(
                db.find_provider(PROVIDER_A).await.unwrap(),
                Some(provider(PROVIDER_A))
            );
        }
        // A readable legacy record may contain an unknown value the native codec
        // cannot represent. Refuse the edit rather than discard it or write JSON.
        let txn = db.database().new_transaction().await.unwrap();
        let raw = serde_json::json!({"default_providers":[PROVIDER_A], "unknown":1.5});
        txn.get_store::<DocStore>(CONFIG_STORE)
            .await
            .unwrap()
            .set_string(BLOB_KEY, raw.to_string())
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let before = db.database().snapshot().await.unwrap();
        assert_eq!(
            db.read_config().await.unwrap().default_providers,
            [PROVIDER_A]
        );
        for error in [
            db.set_default_providers(&[]).await.unwrap_err(),
            db.remove_provider(PROVIDER_A).await.unwrap_err(),
        ] {
            assert!(
                error.to_string().contains("unsupported number"),
                "{error:#}"
            );
        }
        assert_eq!(db.database().snapshot().await.unwrap(), before);
        assert_eq!(
            db.find_provider(PROVIDER_A).await.unwrap(),
            Some(provider(PROVIDER_A))
        );

        // Concurrent equal rows deduplicate; conflicting rows refuse list/find/default updates.
        db.write_config(&AgentDbConfig::default()).await.unwrap();
        let txn = db.database().new_transaction().await.unwrap();
        let table = txn
            .get_store::<Table<ProviderRef>>(PROVIDERS_STORE)
            .await
            .unwrap();
        table.insert(provider(PROVIDER_A)).await.unwrap();
        txn.commit().await.unwrap();
        assert_eq!(
            db.list_providers().await.unwrap(),
            vec![provider(PROVIDER_A)]
        );
        let txn = db.database().new_transaction().await.unwrap();
        txn.get_store::<Table<ProviderRef>>(PROVIDERS_STORE)
            .await
            .unwrap()
            .insert(ProviderRef {
                display_name: "conflict".into(),
                ..provider(PROVIDER_A)
            })
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let before = db.database().snapshot().await.unwrap();
        assert!(db.list_providers().await.is_err());
        assert!(db.find_provider(PROVIDER_A).await.is_err());
        assert!(
            db.set_default_providers(&[PROVIDER_A.into()])
                .await
                .is_err()
        );
        assert_eq!(db.database().snapshot().await.unwrap(), before);
        db.upsert_provider(provider(PROVIDER_A)).await.unwrap(); // Explicit same-root repair.
        assert_eq!(
            db.list_providers().await.unwrap(),
            vec![provider(PROVIDER_A)]
        );
        // Typed scans must propagate malformed persisted rows, not skip them.
        let txn = db.database().new_transaction().await.unwrap();
        txn.get_store::<Table<serde_json::Value>>(PROVIDERS_STORE)
            .await
            .unwrap()
            .insert(serde_json::json!({"db_id": 42, "display_name": "bad"}))
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let before = db.database().snapshot().await.unwrap();
        assert!(db.list_providers().await.is_err());
        assert!(db.set_default_providers(&[]).await.is_err());
        assert_eq!(db.database().snapshot().await.unwrap(), before);
    }

    // -------------------------------------------------------------------------
    // Memory bank references
    // -------------------------------------------------------------------------

    /// Helper: build a fresh peer + create one AgentDb. Returns `(user,
    /// db)` — the `user` must outlive the `db` or eidetica's Instance
    /// drops and subsequent reads fail with "Instance has been dropped".
    async fn peer_with_agent_db() -> (AccountSession, AgentDb) {
        let mut user = test_peer_user().await;
        let (db, _) = create_agent_db(
            &mut user,
            "alpha",
            &AgentDbConfig::default(),
            &AgentMeta {
                display_name: Some("alpha".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        (user, db)
    }

    #[tokio::test]
    async fn memory_banks_empty_by_default() {
        let (_user, db) = peer_with_agent_db().await;
        assert!(db.list_memory_banks().await.unwrap().is_empty());
        assert!(db.find_memory_bank("anything").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn attach_and_list_memory_banks() {
        let (_user, db) = peer_with_agent_db().await;
        let ref1 = MemoryBankRef {
            name: "patrick".to_string(),
            db_id: "sha256:aaaa".to_string(),
            permission: BankPermission::Read,
        };
        let ref2 = MemoryBankRef {
            name: "projects".to_string(),
            db_id: "sha256:bbbb".to_string(),
            permission: BankPermission::Write,
        };
        db.attach_memory_bank(ref1.clone()).await.unwrap();
        db.attach_memory_bank(ref2.clone()).await.unwrap();

        let mut banks = db.list_memory_banks().await.unwrap();
        banks.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(banks, vec![ref1, ref2]);
    }

    #[tokio::test]
    async fn attach_replaces_existing_by_name() {
        // Re-attaching under the same name updates db_id + permission
        // rather than leaving two rows.
        let (_user, db) = peer_with_agent_db().await;
        db.attach_memory_bank(MemoryBankRef {
            name: "patrick".to_string(),
            db_id: "sha256:aaaa".to_string(),
            permission: BankPermission::Read,
        })
        .await
        .unwrap();
        db.attach_memory_bank(MemoryBankRef {
            name: "patrick".to_string(),
            db_id: "sha256:cccc".to_string(),
            permission: BankPermission::Write,
        })
        .await
        .unwrap();

        let banks = db.list_memory_banks().await.unwrap();
        assert_eq!(banks.len(), 1);
        assert_eq!(banks[0].db_id, "sha256:cccc");
        assert_eq!(banks[0].permission, BankPermission::Write);
    }

    #[tokio::test]
    async fn detach_removes_and_reports_absence() {
        let (_user, db) = peer_with_agent_db().await;
        db.attach_memory_bank(MemoryBankRef {
            name: "patrick".to_string(),
            db_id: "sha256:aaaa".to_string(),
            permission: BankPermission::Read,
        })
        .await
        .unwrap();
        assert!(db.detach_memory_bank("patrick").await.unwrap());
        assert!(db.list_memory_banks().await.unwrap().is_empty());
        // Second detach is a no-op; returns false.
        assert!(!db.detach_memory_bank("patrick").await.unwrap());
    }

    #[tokio::test]
    async fn find_by_name_resolves_ref() {
        let (_user, db) = peer_with_agent_db().await;
        db.attach_memory_bank(MemoryBankRef {
            name: "patrick".to_string(),
            db_id: "sha256:aaaa".to_string(),
            permission: BankPermission::Write,
        })
        .await
        .unwrap();

        let found = db
            .find_memory_bank("patrick")
            .await
            .unwrap()
            .expect("found");
        assert_eq!(found.db_id, "sha256:aaaa");
        assert_eq!(found.permission, BankPermission::Write);

        assert!(db.find_memory_bank("missing").await.unwrap().is_none());
    }

    // -------------------------------------------------------------------------
    // Agent-owned schedules
    // -------------------------------------------------------------------------

    #[test]
    fn retirement_reason_honours_expiry_and_max_fires() {
        use crate::routine::Trigger;
        let now = Utc::now();
        let mk = || {
            Schedule::new(
                "s",
                Trigger::Cron {
                    expr: "0 0 * * * *".into(),
                },
                "t",
                ScheduleTarget::Fresh,
            )
        };

        // Unbounded → never retires.
        assert!(mk().retirement_reason(now).is_none());

        // Expired.
        let mut exp = mk();
        exp.expires_at = Some(now - chrono::Duration::seconds(1));
        assert!(
            exp.retirement_reason(now)
                .is_some_and(|r| r.contains("expired"))
        );

        // Not yet expired.
        let mut not_yet = mk();
        not_yet.expires_at = Some(now + chrono::Duration::hours(1));
        assert!(not_yet.retirement_reason(now).is_none());

        // max_fires reached.
        let mut maxed = mk();
        maxed.max_fires = Some(3);
        maxed.fire_count = 3;
        assert!(
            maxed
                .retirement_reason(now)
                .is_some_and(|r| r.contains("max_fires"))
        );

        // Under the fire cap.
        let mut under = mk();
        under.max_fires = Some(3);
        under.fire_count = 2;
        assert!(under.retirement_reason(now).is_none());
    }

    #[tokio::test]
    async fn schedule_round_trips_lifecycle_bounds() {
        use crate::routine::Trigger;
        let (_user, db) = peer_with_agent_db().await;
        let mut s = Schedule::new(
            "bounded",
            Trigger::Cron {
                expr: "0 0 * * * *".into(),
            },
            "hourly for a while",
            ScheduleTarget::Fresh,
        );
        s.max_fires = Some(8);
        s.expires_at = Some(Utc::now() + chrono::Duration::hours(8));
        s.fire_count = 2;
        db.upsert_schedule(s.clone()).await.unwrap();

        let back = db.find_schedule("bounded").await.unwrap().unwrap();
        assert_eq!(back.max_fires, Some(8));
        assert_eq!(back.fire_count, 2);
        assert_eq!(back.expires_at, s.expires_at);
    }

    #[tokio::test]
    async fn schedules_empty_by_default() {
        let (_user, db) = peer_with_agent_db().await;
        assert!(db.list_schedules().await.unwrap().is_empty());
        assert!(db.find_schedule("nope").await.unwrap().is_none());
        assert!(!db.remove_schedule("nope").await.unwrap());
    }

    #[tokio::test]
    async fn invalid_interval_schedule_does_not_persist() {
        use crate::routine::Trigger;
        let (_user, db) = peer_with_agent_db().await;
        for (id, period) in [
            ("zero", std::time::Duration::ZERO),
            (
                "overflow",
                (DateTime::<Utc>::MAX_UTC.signed_duration_since(Utc::now())
                    + chrono::Duration::seconds(1))
                .to_std()
                .unwrap(),
            ),
        ] {
            let schedule = Schedule::new(
                id,
                Trigger::Interval { period },
                "never run",
                ScheduleTarget::Fresh,
            );
            assert!(
                db.upsert_schedule(schedule).await.is_err(),
                "{id} must reject"
            );
            assert!(db.find_schedule(id).await.unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn schedule_crud_round_trips_pinned_and_fresh() {
        use crate::routine::Trigger;
        let (_user, db) = peer_with_agent_db().await;

        let pinned = Schedule::new(
            "daily-brief",
            Trigger::Cron {
                expr: "0 0 9 * * *".into(),
            },
            "summarize overnight activity",
            ScheduleTarget::Pinned {
                session_db_id: "sha256:sess".into(),
            },
        );
        let fresh = Schedule::new(
            "nightly-task",
            Trigger::OneShot {
                fire_at: Utc::now() + chrono::Duration::hours(1),
            },
            "run the nightly sweep",
            ScheduleTarget::Fresh,
        );
        db.upsert_schedule(pinned.clone()).await.unwrap();
        db.upsert_schedule(fresh.clone()).await.unwrap();

        let mut got = db.list_schedules().await.unwrap();
        got.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(got, vec![pinned.clone(), fresh.clone()]);
        assert_eq!(db.find_schedule("daily-brief").await.unwrap(), Some(pinned));

        // Defaults applied by Schedule::new.
        let f = db.find_schedule("nightly-task").await.unwrap().unwrap();
        assert!(f.enabled);
        assert_eq!(f.max_failures, 3);
        assert_eq!(f.consecutive_failures, 0);
        assert!(matches!(f.target, ScheduleTarget::Fresh));
    }

    #[tokio::test]
    async fn upsert_replaces_by_id_not_appends() {
        use crate::routine::Trigger;
        let (_user, db) = peer_with_agent_db().await;
        let mut t = Schedule::new(
            "t1",
            Trigger::Cron {
                expr: "0 * * * * *".into(),
            },
            "first",
            ScheduleTarget::Fresh,
        );
        db.upsert_schedule(t.clone()).await.unwrap();
        let (old_row_id, _) = db.find_schedule_row("t1").await.unwrap().unwrap();

        // Same id, mutated state (e.g. a failure-tracking update).
        t.prompt = "second".into();
        t.consecutive_failures = 2;
        t.enabled = false;
        db.upsert_schedule(t.clone()).await.unwrap();
        assert!(!db.remove_schedule_row(&old_row_id).await.unwrap());

        let all = db.list_schedules().await.unwrap();
        assert_eq!(all.len(), 1, "upsert must replace, not append");
        assert_eq!(all[0].prompt, "second");
        assert_eq!(all[0].consecutive_failures, 2);
        assert!(!all[0].enabled);

        assert!(db.remove_schedule("t1").await.unwrap());
        assert!(db.list_schedules().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn schedule_fires_audit_log_appends_in_order() {
        let (_user, db) = peer_with_agent_db().await;
        assert!(db.list_schedule_fires().await.unwrap().is_empty());

        let f1 = ScheduleFire {
            schedule_id: "nightly".into(),
            fired_at: Utc::now(),
            session_db_id: "sha256:fresh1".into(),
            fresh: true,
            usage: None,
        };
        let f2 = ScheduleFire {
            schedule_id: "daily".into(),
            fired_at: Utc::now() + chrono::Duration::seconds(5),
            session_db_id: "sha256:pinned".into(),
            fresh: false,
            usage: None,
        };
        db.record_schedule_fire(f2.clone()).await.unwrap();
        db.record_schedule_fire(f1.clone()).await.unwrap();

        // Sorted by fired_at regardless of insertion order.
        let fires = db.list_schedule_fires().await.unwrap();
        assert_eq!(fires.len(), 2);
        assert_eq!(fires[0].schedule_id, "nightly");
        assert!(fires[0].fresh);
        assert_eq!(fires[0].session_db_id, "sha256:fresh1");
        assert_eq!(fires[1].schedule_id, "daily");
        assert!(!fires[1].fresh);
    }

    #[tokio::test]
    async fn schedule_serde_tags_target_kind() {
        let p = serde_json::to_string(&ScheduleTarget::Pinned {
            session_db_id: "sha256:x".into(),
        })
        .unwrap();
        assert!(p.contains("\"kind\":\"pinned\""), "got: {p}");
        let f = serde_json::to_string(&ScheduleTarget::Fresh).unwrap();
        assert!(f.contains("\"kind\":\"fresh\""), "got: {f}");
        assert_eq!(
            serde_json::from_str::<ScheduleTarget>(&f).unwrap(),
            ScheduleTarget::Fresh
        );
    }

    // ----- transport-login registry -----

    fn login_ref(kind: &str, identifier: &str, bridge_db_id: &str) -> LoginRef {
        LoginRef {
            kind: kind.into(),
            identifier: identifier.into(),
            bridge_db_id: bridge_db_id.into(),
            peer_pubkey: None,
            agent_pubkey: None,
            sync_addresses: Vec::new(),
        }
    }

    #[tokio::test]
    async fn logins_empty_by_default() {
        let (_user, db) = peer_with_agent_db().await;
        assert!(db.list_logins().await.unwrap().is_empty());
        assert!(db.find_login("@chaz:example").await.unwrap().is_none());
        assert!(!db.deregister_login("@chaz:example").await.unwrap());
    }

    #[tokio::test]
    async fn register_and_find_login() {
        let (_user, db) = peer_with_agent_db().await;
        let m = login_ref("matrix", "@chaz:example", "sha256:bridgedb");
        db.register_login(m.clone()).await.unwrap();

        assert_eq!(db.list_logins().await.unwrap(), vec![m.clone()]);
        assert_eq!(db.find_login("@chaz:example").await.unwrap(), Some(m));
        // No credential material in the registry — only the pointer.
        let json = serde_json::to_string(&db.list_logins().await.unwrap()).unwrap();
        assert!(json.contains("sha256:bridgedb"));
    }

    #[tokio::test]
    async fn register_replaces_by_identifier() {
        // A bridge re-registering the same login (new settings DB) updates the
        // pointer in place rather than leaving a duplicate.
        let (_user, db) = peer_with_agent_db().await;
        db.register_login(login_ref("matrix", "@chaz:example", "sha256:old"))
            .await
            .unwrap();
        db.register_login(login_ref("matrix", "@chaz:example", "sha256:new"))
            .await
            .unwrap();

        let all = db.list_logins().await.unwrap();
        assert_eq!(all.len(), 1, "register must replace, not append");
        assert_eq!(all[0].bridge_db_id, "sha256:new");
    }

    #[tokio::test]
    async fn deregister_removes_and_reports_absence() {
        let (_user, db) = peer_with_agent_db().await;
        db.register_login(login_ref("matrix", "@chaz:example", "sha256:b"))
            .await
            .unwrap();
        assert!(db.deregister_login("@chaz:example").await.unwrap());
        assert!(db.list_logins().await.unwrap().is_empty());
        // Second deregister is a no-op; returns false.
        assert!(!db.deregister_login("@chaz:example").await.unwrap());
    }

    #[tokio::test]
    async fn sessions_empty_by_default() {
        let (_user, db) = peer_with_agent_db().await;
        assert!(db.list_session_refs().await.unwrap().is_empty());
        assert!(db.find_session_ref("sha256:s").await.unwrap().is_none());
        assert!(!db.deregister_session_ref("sha256:s").await.unwrap());
    }

    #[tokio::test]
    async fn register_and_find_session_ref() {
        let (_user, db) = peer_with_agent_db().await;
        let s = SessionRef {
            session_db_id: "sha256:sess".into(),
            exposed_on: vec!["matrix".into()],
        };
        db.register_session_ref(s.clone()).await.unwrap();
        assert_eq!(db.list_session_refs().await.unwrap(), vec![s.clone()]);
        assert_eq!(db.find_session_ref("sha256:sess").await.unwrap(), Some(s));
    }

    #[tokio::test]
    async fn register_session_ref_replaces_by_id() {
        let (_user, db) = peer_with_agent_db().await;
        db.register_session_ref(SessionRef {
            session_db_id: "sha256:sess".into(),
            exposed_on: vec!["matrix".into()],
        })
        .await
        .unwrap();
        db.register_session_ref(SessionRef {
            session_db_id: "sha256:sess".into(),
            exposed_on: vec!["matrix".into(), "discord".into()],
        })
        .await
        .unwrap();
        let all = db.list_session_refs().await.unwrap();
        assert_eq!(all.len(), 1, "register must replace, not append");
        assert_eq!(all[0].exposed_on, vec!["matrix", "discord"]);
    }

    #[tokio::test]
    async fn concurrent_session_ref_rows_read_as_one() {
        let (_user, db) = peer_with_agent_db().await;
        // Two writers that each saw no row insert independently.
        let txn = db.database().new_transaction().await.unwrap();
        let store = txn
            .get_store::<Table<SessionRef>>(SESSIONS_STORE)
            .await
            .unwrap();
        for exposed in [vec!["matrix".to_string()], vec!["discord".to_string()]] {
            store
                .insert(SessionRef {
                    session_db_id: "sha256:sess".into(),
                    exposed_on: exposed,
                })
                .await
                .unwrap();
        }
        txn.commit().await.unwrap();
        let merged = SessionRef {
            session_db_id: "sha256:sess".into(),
            exposed_on: vec!["matrix".into(), "discord".into()],
        };
        let mut listed = db.list_session_refs().await.unwrap();
        assert_eq!(listed.len(), 1);
        listed[0].exposed_on.sort();
        let mut expected = merged.exposed_on.clone();
        expected.sort();
        assert_eq!(listed[0].exposed_on, expected);
        assert_eq!(
            db.find_session_ref("sha256:sess")
                .await
                .unwrap()
                .map(|r| r.exposed_on.len()),
            Some(2)
        );
        // The next registration rewrites them as one row.
        db.register_session_ref(merged).await.unwrap();
        let txn = db.database().new_transaction().await.unwrap();
        let rows = txn
            .get_store::<Table<SessionRef>>(SESSIONS_STORE)
            .await
            .unwrap()
            .search(|_: &SessionRef| true)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
    }

    #[tokio::test]
    async fn expose_and_unexpose_session() {
        let (_user, db) = peer_with_agent_db().await;
        // expose creates the entry on first call and is idempotent.
        db.expose_session_on("sha256:sess", "matrix").await.unwrap();
        db.expose_session_on("sha256:sess", "matrix").await.unwrap();
        db.expose_session_on("sha256:sess", "discord")
            .await
            .unwrap();
        let entry = db.find_session_ref("sha256:sess").await.unwrap().unwrap();
        assert_eq!(entry.exposed_on, vec!["matrix", "discord"]);

        // unexpose removes one label and reports whether it was present.
        assert!(
            db.unexpose_session_from("sha256:sess", "matrix")
                .await
                .unwrap()
        );
        assert!(
            !db.unexpose_session_from("sha256:sess", "matrix")
                .await
                .unwrap()
        );
        let entry = db.find_session_ref("sha256:sess").await.unwrap().unwrap();
        assert_eq!(entry.exposed_on, vec!["discord"]);
        // The entry survives with no exposure until explicitly deregistered.
        assert!(
            db.unexpose_session_from("sha256:sess", "discord")
                .await
                .unwrap()
        );
        assert!(db.find_session_ref("sha256:sess").await.unwrap().is_some());
        assert!(db.deregister_session_ref("sha256:sess").await.unwrap());
        assert!(db.list_session_refs().await.unwrap().is_empty());
    }
}
