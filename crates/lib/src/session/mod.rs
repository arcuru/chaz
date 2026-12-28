//! Per-conversation state (`Session`) and the central registry
//! (`SessionRegistry`).
//!
//! A session is one conversation in a dedicated eidetica Database.
//! `entries` is the ordered Table<SessionEntry> transcript; `meta` and
//! `transport_bindings` hold synced configuration, while `turn_attempts`,
//! `turn_transcript`, and the command/activity stores hold durable execution
//! state. Bridge delivery progress is peer-local, outside this database.
//!
//! The registry (inside `chaz_group`) holds only indices: `sessions`,
//! `session_catalog`, and `session_names`. Canonical per-session config lives in each session's own
//! DB (`SessionMeta`) so it syncs with the session — including its transport
//! bindings (`transport` module).
//!
//! Submodules split `impl SessionRegistry` blocks by concern:
//! - `registry`  — constructor, session CRUD, name index, accessors
//! - `transport` — channel ↔ session bindings (in the session DB) + lookup
//! - `agents`    — attach/detach agents + turn-taking resolution
//! - `keys`      — agent DB helpers + ephemeral key lifecycle

use crate::types::ConversationId;

use chrono::{DateTime, Utc};
use eidetica::store::{DocStore, Table};
use eidetica::{Database, Snapshot, Transaction};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{HashMap, HashSet};
use tracing::{error, warn};

#[cfg(test)]
mod activity_tests;
mod agents;
pub(crate) use agents::require_session_participant;
mod bridge_event;
mod context_compaction;
mod conversation;
pub mod execution;
#[cfg(unix)]
pub mod fixed_call;
pub mod forks;
pub(crate) mod history;
mod index_access;
pub mod jobs;
mod keys;
mod matrix_feedback;
pub mod matrix_join;
pub mod provider_bootstrap;
mod registry;
pub mod roots;
#[cfg(test)]
mod roots_tests;
pub mod steering;
pub(crate) use registry::JobRequest;
#[cfg(test)]
pub(crate) use registry::PreparedAgentJob;
mod transport;
pub(crate) mod turn_recorder;
#[cfg(feature = "tui-path-fixture")]
#[doc(hidden)]
pub use turn_recorder::PathFixture;
pub mod usage;
pub(crate) mod wait_resume;
pub(crate) mod wire;
pub mod worker_links;
pub mod workers;

use wire::session_wire_enum;

pub use bridge_event::{BridgeEvent, BridgeEventRole};
pub use keys::BootstrapOutcome;
pub use matrix_feedback::{
    MatrixEmoji, MatrixReactionCounts, MatrixReplyFeedback, MatrixReplyReactions,
};
#[cfg(test)]
pub(crate) mod compatibility_tests;
#[cfg(test)]
pub(crate) mod test_helpers;

pub use registry::{GeneratedField, SessionRegistry};
pub use transport::{
    TransportAttachment, bind_conversational_transport, bind_transport, is_bound,
    session_attachment, transport_bindings, unbind_transport,
};

pub(crate) use context_compaction::fold_citation;
pub use context_compaction::{
    CompactToolScope, CompletedTurnActivity, ContextCompaction, ContextReplacement,
};
pub(crate) use conversation::canonical_json;
pub use conversation::paths::{
    ConversationPath, ConversationPathHistory, ConversationPathId, ConversationPoint,
};
pub use conversation::{
    CallId, CallInput, CallMessageBinding, ConversationError, ConversationInspection,
    ConversationOriginals, FactId, Fidelity, ObservedBinding, RecordRef, RepresentationId,
};
pub use history::{
    ContextGroup, DisplayRow, HistoryGroup, HistoryOrigin, HistoryRead, SessionContextView,
    TranscriptRow,
};

/// Type of session entry. Participants (users and agents alike) write entries
/// to a session. There is no user/agent distinction at the protocol level.
#[derive(Debug, Clone, PartialEq)]
pub enum EntryType {
    /// A chat message (from any participant)
    Message,
    /// Versioned, core-owned transport observation, outbound request, or receipt.
    BridgeEvent,
    /// Legacy Matrix observation; retained only for reading existing history.
    MatrixObserved,
    /// Explicit durable outbound request from matrix__send; never a local chat wake.
    MatrixSend,
    /// Bridge acknowledgement of an outbound Matrix request; audit only.
    MatrixSent,
    /// A task/instruction from a non-user source (spawn_agent, scheduler, system).
    /// Included in LLM context as a user message.
    Directive,
    /// Record of a tool invocation (audit trail). Excluded from LLM context.
    ToolCall,
    /// Record of a tool result (audit trail). Excluded from LLM context.
    ToolResult,
    /// Acknowledgement that work is in progress
    Ack,
    /// An error that occurred during processing
    Error,
    /// A compacted summary of older messages, written by /compact or the compact tool.
    /// Context builder treats the most recent Summary as the start boundary.
    Summary,
    /// A tool-approval request the daemon proxies over the session DB: the
    /// runtime blocks on it while a bridge renders the prompt and a human
    /// decides. Content is a JSON [`crate::bridge::ApprovalRequestPayload`].
    /// Excluded from LLM context and from bridge message delivery; never wakes
    /// an agent turn.
    ApprovalRequest,
    /// A human's decision on an [`EntryType::ApprovalRequest`], written by the
    /// bridge that captured the reaction/command. Content is a JSON
    /// [`crate::bridge::ApprovalDecisionPayload`]. The daemon's approval proxy
    /// matches it back to the blocked request by `request_id`. Same exclusions
    /// as `ApprovalRequest`.
    ApprovalDecision,
    /// User control event targeting one durable turn attempt. Content is a
    /// JSON [`CancelRequest`]. Never enters model context or wakes a turn.
    Cancel,
    /// Display-only text from an active attempt; context uses its structured transcript.
    TurnContext,
    /// A later version's entry, preserved in storage and inert in this reader.
    Unknown {
        kind: String,
        raw: serde_json::Value,
    },
}

impl EntryType {
    fn wire_name(&self) -> &str {
        match self {
            Self::Message => "Message",
            Self::BridgeEvent => "BridgeEvent",
            Self::MatrixObserved => "MatrixObserved",
            Self::MatrixSend => "MatrixSend",
            Self::MatrixSent => "MatrixSent",
            Self::Directive => "Directive",
            Self::ToolCall => "ToolCall",
            Self::ToolResult => "ToolResult",
            Self::Ack => "Ack",
            Self::Error => "Error",
            Self::Summary => "Summary",
            Self::ApprovalRequest => "ApprovalRequest",
            Self::ApprovalDecision => "ApprovalDecision",
            Self::Cancel => "Cancel",
            Self::TurnContext => "TurnContext",
            Self::Unknown { kind, .. } => kind,
        }
    }
}

impl Serialize for EntryType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Unknown { raw, .. } => raw.serialize(serializer),
            _ => serializer.serialize_str(self.wire_name()),
        }
    }
}

impl<'de> Deserialize<'de> for EntryType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let name = match &raw {
            serde_json::Value::String(name) => name.clone(),
            serde_json::Value::Object(fields) if fields.len() == 1 => {
                fields.keys().next().expect("one field").clone()
            }
            _ => {
                return Err(D::Error::custom(
                    "entry type must be a string or one named object",
                ));
            }
        };
        let known = match name.as_str() {
            "Message" => Some(Self::Message),
            "BridgeEvent" => Some(Self::BridgeEvent),
            "MatrixObserved" => Some(Self::MatrixObserved),
            "MatrixSend" => Some(Self::MatrixSend),
            "MatrixSent" => Some(Self::MatrixSent),
            "Directive" => Some(Self::Directive),
            "ToolCall" => Some(Self::ToolCall),
            "ToolResult" => Some(Self::ToolResult),
            "Ack" => Some(Self::Ack),
            "Error" => Some(Self::Error),
            "Summary" => Some(Self::Summary),
            "ApprovalRequest" => Some(Self::ApprovalRequest),
            "ApprovalDecision" => Some(Self::ApprovalDecision),
            "Cancel" => Some(Self::Cancel),
            "TurnContext" => Some(Self::TurnContext),
            _ => None,
        };
        match (known, &raw) {
            (Some(kind), serde_json::Value::String(_)) => Ok(kind),
            (Some(_), _) => Err(D::Error::custom(
                "known session entry kind has malformed payload",
            )),
            (None, _) => Ok(Self::Unknown { kind: name, raw }),
        }
    }
}

/// Exact target captured by the client when the user requests a stop.
/// Attempt identity, not timestamps, prevents delayed events from reaching
/// a later turn or an explicit retry of the same request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelRequest {
    pub request_id: TurnRequestId,
    pub attempt_id: String,
}

/// An entry in a session. Participants (human users and AI agents) are
/// treated identically — both write SessionEntries with their name as sender.
/// The agent determines assistant vs user roles at context-building time by
/// comparing the sender to its own name.
///
/// `metadata` carries token/cost provenance for assistant `Message` entries
/// (aggregated across the turn's ReAct loop), and for the `Error` entry that
/// ends a stopped turn (the calls it made before the stop). It is `None` for
/// all other entry kinds (human messages, directives, tool calls, tool
/// results, acks, and other errors). Stored alongside the entry so cost attribution
/// survives session sync.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionEntry {
    pub sender: String,
    pub content: String,
    pub timestamp: DateTime<Utc>,
    pub entry_type: EntryType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<crate::runtime::ResponseMetadata>,
    /// Transport routing provenance. Present on entries that entered or
    /// leave the session via an external bridge (Matrix, Discord, …);
    /// `None` for purely local entries (TUI/CLI chat, tool audit, summaries),
    /// which is the common case. Grouped into one optional field so the
    /// many [`SessionEntry`] construction sites stay a one-line `routing:
    /// None` and future routing fields add zero per-site churn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<EntryRouting>,
}

/// Stable identity of a persisted entry that may require an agent turn.
///
/// This is the primary key of the entry's Eidetica `Table` row. Row keys are
/// preserved by sync and distinguish two rows containing identical values.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TurnRequestId(String);

impl TurnRequestId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Build an id from its persisted text form.
    pub fn parse(value: impl Into<String>) -> Self {
        Self(value.into())
    }
}

impl std::fmt::Display for TurnRequestId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Durable lifecycle state for one agent-turn attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnAttemptStatus {
    Started,
    Completed,
}

/// Append-only attempt record stored alongside session entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnAttempt {
    pub attempt_id: String,
    pub request_id: TurnRequestId,
    pub started_at: DateTime<Utc>,
    /// Durable causal order for attempts of one request. Timestamps are audit
    /// data only and may move backwards across restarts.
    #[serde(default)]
    pub generation: u64,
    pub status: TurnAttemptStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<DateTime<Utc>>,
}

/// Reconciliation result surfaced to frontends and explicit retry callers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnRequestState {
    Queued,
    InFlight { attempt_id: String },
    Interrupted { attempt_id: String },
    Completed { attempt_id: String },
}

/// A processable persisted entry paired with its stable identity and state.
#[derive(Debug, Clone)]
pub struct TurnRequest {
    pub id: TurnRequestId,
    pub entry: SessionEntry,
    pub state: TurnRequestState,
}

session_wire_enum! {
    /// Frontend commands that require executor authority.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum SessionCommand [serde(deny_unknown_fields)] {
        /// Summarize the context visible at this immutable database snapshot.
        Compact { source_snapshot: Snapshot },
        /// Retry one specifically observed interrupted turn attempt.
        Retry {
            target_request_id: TurnRequestId,
            expected_interrupted_attempt_id: String,
        },
        /// Ask `session_naming` to (re)generate the name and description from
        /// the conversation visible at this snapshot. Older executors retain
        /// it as an unknown command and never run it.
        GenerateMetadata { source_snapshot: Snapshot },
    }
}

/// A typed command request written by any session client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCommandRequest {
    pub command_id: TurnRequestId,
    pub sender: String,
    pub created_at: DateTime<Utc>,
    pub command: SessionCommand,
}

session_wire_enum! {
    /// Terminal executor-owned command outcome.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum SessionCommandOutcome {
        Compact { summary: String },
        RetryAccepted { target_attempt_id: String },
        /// Values this command stored; `None` keeps the existing field (an
        /// edit during generation, or no usable suggestion).
        MetadataGenerated { name: Option<String>, description: Option<String>, notes: Vec<String> },
        Rejected { message: String },
        Failed { message: String },
    }
}

/// Durable result observed by the client that submitted a command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCommandResult {
    pub command_id: TurnRequestId,
    pub attempt_id: String,
    pub completed_at: DateTime<Utc>,
    pub outcome: SessionCommandOutcome,
}

/// A persisted command paired with its attempt-derived lifecycle state.
#[derive(Debug, Clone)]
pub struct SessionCommandWork {
    pub request: SessionCommandRequest,
    pub state: TurnRequestState,
}

/// Transport routing metadata for a [`SessionEntry`].
///
/// The session DB is the only channel between bridges and the runtime: an
/// ingester stamps `source` on inbound user entries; a publisher (one per
/// login) scans outbound assistant entries and acts on those whose
/// `reply_to`/`destinations` resolve to its own `(transport, login_id)`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct EntryRouting {
    /// Set by the bridge ingester on inbound user messages: which
    /// transport/login/channel this entry arrived on, and from whom.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<TransportRef>,
    /// Passive Matrix cache facts from the same ingress as `source`, not a
    /// current room record or permission to query Matrix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matrix_room: Option<MatrixRoomObservation>,
    /// Frozen, aggregate-only feedback for this addressed Matrix input.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "matrix_feedback::deserialize"
    )]
    pub matrix_reply_feedback: Option<MatrixReplyFeedback>,
    /// Adapter-supplied ambient candidate; the core verifies current policy.
    #[serde(
        default,
        alias = "matrix_participation",
        skip_serializing_if = "is_false"
    )]
    pub ambient_candidate: bool,
    /// Reply pointer: the input row for a Matrix final, or the outbound ID
    /// for a receipt. Legacy transports may use their own default pointer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// The paired durable outbound request committed with an external-origin
    /// final; old Matrix rows used the `matrix_send_id` wire name.
    #[serde(
        default,
        alias = "matrix_send_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub outbound_id: Option<String>,
    /// Explicit destinations for proactive / cross-transport sends. Each
    /// publisher sends the entries whose destination matches its own
    /// `(transport, login_id)`. Empty for the implicit reply-to-source path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub destinations: Vec<TransportRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MatrixRoomObservation {
    pub name: Option<String>,
    pub workspace_chat: bool,
    pub join_rule: Option<String>,
    pub history_visibility: Option<String>,
    pub encrypted: Option<bool>,
}

fn is_false(value: &bool) -> bool {
    !value
}

/// A transport-scoped address: where a message came from or should go.
///
/// `login_id` disambiguates two logins running on the same transport (one
/// shared across agents, one dedicated) — a publisher only acts on refs
/// matching its own login. See the bridge design doc for the full model.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TransportRef {
    /// Stable transport identifier — "matrix", "discord", "sms".
    pub transport: String,
    /// Which login received (source) / should send (destination) this.
    pub login_id: String,
    /// Transport-scoped channel address — Matrix room_id, Discord
    /// channel_id, phone number.
    pub channel: String,
    /// Sender of an inbound message (Matrix MXID, etc.). Set on `source`,
    /// unset on `destinations`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    /// Sender display name at receipt time, for natural addressing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_display: Option<String>,
    /// Transport-native message id, for threading / edits / reactions and
    /// as the target of another entry's `reply_to`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
}

/// A reference to an agent authorized to participate in a session.
///
/// `db_id` is the agent's eidetica Database root ID — its global identity.
/// `display_name` caches the name so listings don't require opening the
/// agent's DB. Name is advisory; the DB id is canonical.
///
/// `home_pubkey` (per-session home peer): when set, only the peer whose
/// local key on the agent DB matches this pubkey will run the ReAct loop
/// for this agent in this session. `None` is the legacy default — any
/// keyholder runs (the multi-peer race the home-peer system exists to
/// fix). Set automatically on attach to the attacher's pubkey; rewritten
/// by `/agent rehost`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRef {
    pub db_id: String,
    pub display_name: String,
    #[serde(default)]
    pub home_pubkey: Option<String>,
}

/// Metadata stored in each session's own eidetica DB (under the "meta" DocStore).
///
/// This is the authoritative source for per-session configuration. It travels
/// with the session via eidetica sync — sharing a session also shares its
/// name, agent, model, role, and backend choices.
///
/// `agents` is the Living-Agents list of participating Agent DBs. The legacy
/// `agent_name` is still read for backward compatibility and as a fallback
/// when `agents` is empty; `agent_name` will be removed once all sessions
/// are migrated.
///
/// `host_agent_db_id` designates which agent answers when no @mention
/// pins the turn. Must be the `db_id` of an entry in `agents`; set via
/// `/agent host <ref>`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionMeta {
    pub name: Option<String>,
    /// Short browse-only text for telling sessions apart in listings.
    /// Presentation metadata only: never system instructions, a compaction
    /// summary, or model context. Absent on sessions that never set one.
    /// Write it through [`set_session_description`] so input is validated.
    #[serde(default)]
    pub description: Option<String>,
    pub agent_name: Option<String>,
    #[serde(default)]
    pub agents: Vec<AgentRef>,
    pub host_agent_db_id: Option<String>,
    /// Session-wide model pin. Applies to every agent in the session
    /// unless overridden by an entry in `agent_models`.
    pub model: Option<String>,
    /// Per-agent session overrides keyed by `AgentRef.display_name`.
    /// An entry here beats `model` for that one agent; absence falls
    /// through to the agent's own `default_model` and then the backend.
    /// Stored as a JSON map in the meta DocStore under `agent_models`.
    #[serde(default)]
    pub agent_models: HashMap<String, String>,
    pub role_name: Option<String>,
    pub role_prompt: Option<String>,
    pub backend_name: Option<String>,
    pub backend_url: Option<String>,
    pub backend_key_ref: Option<String>,
    /// Per-session agent→agent burst budget override. `Some(n)` replaces
    /// the global `multi_agent.burst_budget`; `None` falls back to it.
    pub burst_budget_override: Option<usize>,
    /// Fresh ambient opt-in, scoped to one login and room. Legacy participation
    /// policy is intentionally not read; upgrading must not reactivate it.
    pub ambient_participation: Option<AmbientParticipation>,
    /// Session-wide capability ceiling. Attenuates every tool call by every
    /// agent in this session — the outermost tier, above the agent-wide cap
    /// and per-tool grants. "This is a private, no-network session" lives
    /// here. Default (all-permissive) imposes no ceiling.
    #[serde(default)]
    pub capabilities: crate::grants::Grants,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AmbientParticipation {
    #[serde(default = "default_matrix_transport")]
    pub transport: String,
    pub login_id: String,
    #[serde(alias = "room_id")]
    pub channel: String,
    /// Fresh per enable operation; the executor echoes this after sync.
    pub generation: String,
}

fn default_matrix_transport() -> String {
    "matrix".into()
}

impl AmbientParticipation {
    pub fn new_for(transport: &str, login_id: &str, channel: &str) -> Self {
        Self {
            transport: transport.into(),
            login_id: login_id.into(),
            channel: channel.into(),
            generation: uuid::Uuid::new_v4().to_string(),
        }
    }

    /// Compatibility helper for tests and bridge code written for the pilot.
    pub fn new(login_id: &str, room_id: &str) -> Self {
        Self::new_for("matrix", login_id, room_id)
    }

    pub fn matches_source(&self, transport: &str, login_id: &str, channel: &str) -> bool {
        self.transport == transport && self.login_id == login_id && self.channel == channel
    }

    pub fn matches(&self, login_id: &str, room_id: &str) -> bool {
        self.matches_source("matrix", login_id, room_id)
    }
}

/// Already-live Matrix policy records are read through the generic policy.
pub type MatrixParticipation = AmbientParticipation;

impl SessionMeta {
    /// Resolve which model should run for `agent_name`. Order:
    /// per-agent override → session-wide pin. Returns `None` when neither
    /// is set so the caller can fall back to the agent's `default_model`
    /// and then the backend default.
    pub fn resolve_model_for_agent(&self, agent_name: &str) -> Option<&str> {
        self.agent_models
            .get(agent_name)
            .map(String::as_str)
            .or(self.model.as_deref())
    }
}

/// Registry index entry — exists for every session known to this instance.
///
/// Combines the lightweight routing index (`sessions` DocStore: id→source)
/// with the richer catalog metadata (`session_catalog` DocStore: bridge,
/// created_at, status). Legacy sessions registered before the catalog
/// existed surface here with a bridge derived from the origin tag and
/// `created_at = None`.
#[derive(Debug, Clone)]
pub struct SessionIndex {
    pub session_db_id: String,
    /// Free-form origin tag for debugging ("matrix:!room", "tui", "spawn:uuid").
    pub source: Option<String>,
    pub bridge: BridgeKind,
    pub created_at: Option<DateTime<Utc>>,
    pub status: SessionStatus,
    /// Human-friendly alias from the peer-local name index. Unlike
    /// per-session metadata, this is available without opening the session DB.
    pub name: Option<String>,
}

/// Normalized bridge-of-origin derived from the session's `source` tag.
/// Stored alongside the raw source so consumers can filter without parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum BridgeKind {
    Cli,
    Tui,
    Matrix,
    Spawn,
    #[default]
    Other,
}

impl BridgeKind {
    /// Map a free-form `source` tag to a normalized bridge kind.
    pub fn from_source(source: Option<&str>) -> Self {
        match source {
            Some("cli") => Self::Cli,
            Some("tui") => Self::Tui,
            Some(s) if s.starts_with("matrix:") => Self::Matrix,
            Some(s) if s.starts_with("spawn:") => Self::Spawn,
            _ => Self::Other,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Tui => "tui",
            Self::Matrix => "matrix",
            Self::Spawn => "spawn",
            Self::Other => "other",
        }
    }

    /// Parse the case-insensitive short name produced by `as_str`. Used by
    /// CLI filters (`chaz usage --bridge tui`).
    pub fn from_filter_str(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "cli" => Some(Self::Cli),
            "tui" => Some(Self::Tui),
            "matrix" => Some(Self::Matrix),
            "spawn" => Some(Self::Spawn),
            "other" => Some(Self::Other),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SessionStatus {
    #[default]
    Active,
    Closed,
}

/// A row in the user-central session catalog.
///
/// Stored in `chaz_group`'s `session_catalog` DocStore (one entry per session
/// known to this peer). Mutable names come from the companion `session_names`
/// index; agent metadata remains canonical in each session DB and is loaded on
/// demand.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionCatalogEntry {
    pub session_db_id: String,
    pub source: Option<String>,
    /// The retained JSON format used the key `gateway`; keep it readable.
    #[serde(rename = "gateway")]
    pub bridge: BridgeKind,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub status: SessionStatus,
}

/// Per-conversation state backed by its own eidetica Database.
pub struct Session {
    pub conversation_id: ConversationId,
    database: Database,
    /// Actual key captured by the daemon at keyed-open, never inferred from SigKey.
    signing_key: Option<eidetica::auth::crypto::PrivateKey>,
    entries: Vec<SessionEntry>,
    entry_ids: Vec<TurnRequestId>,
    /// Store name — "entries" for regular, "entries:{id}" for ephemeral
    store_name: String,
}

const META_STORE: &str = "meta";
pub(crate) const CONTENT_RECENCY_STORE: &str = "content_recency";
const CONTENT_RECENCY_KEY: &str = "marker";

/// Recency derives from the signed Store tips, not from the marker's value.
async fn mark_content_in_txn(txn: &Transaction) -> anyhow::Result<()> {
    txn.get_store::<DocStore>(CONTENT_RECENCY_STORE)
        .await?
        .set_string(CONTENT_RECENCY_KEY, uuid::Uuid::new_v4().to_string())
        .await?;
    Ok(())
}

fn entry_contributes_content(entry: &SessionEntry) -> bool {
    match entry.entry_type {
        EntryType::Message | EntryType::Directive | EntryType::ToolCall | EntryType::ToolResult => {
            true
        }
        EntryType::MatrixObserved | EntryType::MatrixSend => !entry.content.is_empty(),
        EntryType::BridgeEvent => entry.bridge_event().is_some_and(|event| {
            matches!(
                event.role(),
                Some(BridgeEventRole::Observation | BridgeEventRole::Outbound)
            ) && !event.body.is_empty()
        }),
        _ => false,
    }
}
const TURN_ATTEMPTS_STORE: &str = "turn_attempts";
const TURN_ACTIVITY_STORE: &str = "turn_activity";
/// A lost executor heartbeat expires visible activity even after a crash.
pub const TURN_ACTIVITY_TIMEOUT: chrono::Duration = chrono::Duration::seconds(45);

fn fresh_activity(at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    let age = now.signed_duration_since(at);
    age >= chrono::Duration::zero() && age < TURN_ACTIVITY_TIMEOUT
}

/// Disposable presentation evidence from one native Verified read. This is not
/// authorization or execution ownership; refresh it after any session write.
/// Retaining timestamps (including future ones) lets timers age the view without
/// rereading historical tables. Completed attempts are discarded before caching.
#[derive(Clone, Debug, Default)]
pub struct TurnActivity {
    starts: Vec<(String, DateTime<Utc>)>,
}

impl TurnActivity {
    fn from_rows(attempts: Vec<TurnAttempt>, heartbeats: &HashMap<String, DateTime<Utc>>) -> Self {
        // A late heartbeat cannot resurrect a completed attempt.
        let completed: HashSet<_> = attempts
            .iter()
            .filter(|a| a.status == TurnAttemptStatus::Completed)
            .map(|a| a.attempt_id.as_str())
            .collect();
        let starts = attempts
            .iter()
            .filter(|a| {
                a.status == TurnAttemptStatus::Started && !completed.contains(a.attempt_id.as_str())
            })
            .map(|a| {
                (
                    a.attempt_id.clone(),
                    heartbeats
                        .get(&a.attempt_id)
                        .copied()
                        .unwrap_or(a.started_at),
                )
            })
            .collect();
        Self { starts }
    }

    pub fn active_at(&self, now: DateTime<Utc>) -> impl Iterator<Item = &str> {
        self.starts
            .iter()
            .filter(move |(_, at)| fresh_activity(*at, now))
            .map(|(id, _)| id.as_str())
    }
}

fn visible_attempts(
    attempts: Vec<TurnAttempt>,
    heartbeats: &HashMap<String, DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Vec<String> {
    TurnActivity::from_rows(attempts, heartbeats)
        .active_at(now)
        .map(str::to_owned)
        .collect()
}

const TURN_TRANSCRIPT_STORE: &str = "turn_transcript";
const SESSION_COMMANDS_STORE: &str = "session_commands";
const SESSION_COMMAND_RESULTS_STORE: &str = "session_command_results";
const TURN_SCHEMA_KEY: &str = "turn_request_schema";
const TURN_BASELINE_KEY: &str = "turn_request_baseline";
const TURN_SCHEMA_VERSION: &str = "1";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnTranscriptRecord {
    pub request_id: TurnRequestId,
    pub attempt_id: String,
    pub sequence: u64,
    pub timestamp: DateTime<Utc>,
    /// Execution provenance, independent of the provider's returned model.
    /// Absent on transcripts written before per-call observation was supported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<TurnCallIdentity>,
    pub message: TurnTranscriptMessage,
}

impl TurnTranscriptRecord {
    fn terminal_model_text(&self) -> Option<&str> {
        match &self.message {
            TurnTranscriptMessage::ModelResponse {
                terminal: true,
                content: Some(text),
                tool_calls,
                ..
            } if tool_calls.is_empty() => Some(text),
            _ => None,
        }
    }
}

fn transcript_contributes_content(record: &TurnTranscriptRecord) -> bool {
    match &record.message {
        TurnTranscriptMessage::ToolResult { .. } => true,
        TurnTranscriptMessage::ModelResponse {
            content,
            tool_calls,
            ..
        } => content.as_ref().is_some_and(|text| !text.is_empty()) || !tool_calls.is_empty(),
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnCallIdentity {
    pub agent: String,
    pub requested_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<String>,
}

/// Identified calls keep the same row through early observation and atomic
/// settlement. Parallel job branches still have separate evidence keys.
fn turn_transcript_key(record: &TurnTranscriptRecord) -> String {
    match &record.identity {
        Some(identity) => format!(
            "{:020}:{}:{}",
            record.sequence,
            record.attempt_id,
            identity.execution_id.as_deref().unwrap_or("")
        ),
        None => format!("{:020}:{}", record.sequence, uuid::Uuid::new_v4()),
    }
}

session_wire_enum! {
    #[derive(Debug, Clone, PartialEq)]
    pub enum TurnTranscriptMessage {
        /// Selected steering actually incorporated after projection/budget gates.
        Steering {
            model_sequence: u64,
            inputs: Vec<steering::JobInputRequest>,
        },
        /// The executor settled this attempt at the user's request.
        Cancelled,
        ModelResponse {
            model_sequence: u64,
            content: Option<String>,
            tool_calls: Vec<crate::runtime::ToolCallRequest>,
            provider_extra: serde_json::Map<String, serde_json::Value>,
            metadata: Option<crate::runtime::ResponseMetadata>,
            terminal: bool,
        },
        ToolResult {
            model_sequence: u64,
            call_index: usize,
            call_id: String,
            name: String,
            output: String,
            outcome: crate::runtime::ToolResultOutcome,
        },
    }
}

/// Refresh only the signing binding, preserving the database root and read context.
/// Native discovery/commit retain all permission and inherited-floor checks. A
/// concurrent authority change may still reject the write; never replay it.
/// Without a captured embedded signer, retain the already-bound native handle.
pub(crate) async fn current_session_writer(
    db: &Database,
    key: Option<&eidetica::auth::crypto::PrivateKey>,
) -> anyhow::Result<Database> {
    use eidetica::auth::types::{DelegationStep, SigKey};
    use eidetica::database::DatabaseKey;

    let Some(key) = key else {
        return Ok(db.clone());
    };
    let instance = db.instance()?;
    if let Some(SigKey::Delegation { path, .. }) = db.auth_identity()
        && path.len() == 1
    {
        // Discovery uses raw parent tips, which can include a sync entry whose
        // ancestry is not verified yet. Refresh the already-bound route from
        // the verified frontier instead; native validation still owns authority.
        let parent = Database::open(&instance, &path[0].tree).await?;
        let identity = SigKey::Delegation {
            path: vec![DelegationStep {
                tree: path[0].tree.clone(),
                tips: parent.snapshot().await?.into_tips(),
            }],
            hint: SigKey::from_pubkey(&key.public_key()).hint().clone(),
        };
        let writer = db
            .clone()
            .with_key(DatabaseKey::with_identity(key.clone(), identity));
        anyhow::ensure!(
            writer.current_permission().await?.can_write(),
            "session signer has no current writable identity"
        );
        return Ok(writer);
    }
    let (identity, _) = Database::find_sigkeys(&instance, db.root_id(), &key.public_key())
        .await?
        .into_iter()
        .find(|(_, permission)| permission.can_write())
        .ok_or_else(|| anyhow::anyhow!("session signer has no current writable identity"))?;
    Ok(db
        .clone()
        .with_key(eidetica::database::DatabaseKey::with_identity(
            key.clone(),
            identity,
        )))
}

impl Session {
    pub(crate) fn with_signing_key(
        mut self,
        key: Option<eidetica::auth::crypto::PrivateKey>,
    ) -> Self {
        self.signing_key = key;
        self
    }

    /// Refresh a daemon writer without reloading its transcript/context snapshot.
    pub(crate) async fn refresh_writer(&mut self) -> anyhow::Result<()> {
        if let Some(key) = &self.signing_key {
            self.database = current_session_writer(&self.database, Some(key)).await?;
        }
        Ok(())
    }

    pub(crate) fn signing_key(&self) -> Option<eidetica::auth::crypto::PrivateKey> {
        self.signing_key.clone()
    }
    /// Open a session, loading existing entries from its database.
    pub async fn new(conversation_id: ConversationId, database: Database) -> Self {
        let mut session = Session {
            conversation_id,
            database,
            signing_key: None,
            entries: Vec::new(),
            entry_ids: Vec::new(),
            store_name: "entries".to_string(),
        };

        session.load_from_db().await;
        session
    }

    /// Open a session without turning storage failures into an empty transcript.
    pub async fn try_new(
        conversation_id: ConversationId,
        database: Database,
    ) -> anyhow::Result<Self> {
        let snapshot = database.snapshot().await?;
        Self::try_new_at(conversation_id, database, &snapshot).await
    }

    /// Open one pinned transcript; helpers must not hydrate a second live view.
    pub async fn try_new_at(
        conversation_id: ConversationId,
        database: Database,
        snapshot: &Snapshot,
    ) -> anyhow::Result<Self> {
        Self::history_at(&database, snapshot)
            .await?
            .linear_session(conversation_id)
            .await
    }

    /// Load entries from eidetica
    async fn load_from_db(&mut self) {
        tracing::debug!(session_db_id = %self.database.root_id(), "Loading session transcript");
        let Ok(txn) = self.database.new_transaction().await else {
            return;
        };
        match history::entry_rows(&txn, &self.store_name).await {
            Ok(rows) => (self.entry_ids, self.entries) = rows.into_iter().unzip(),
            Err(e) => error!("Failed to load session entries from eidetica: {e}"),
        }
    }

    /// Load the typed transcript view at an immutable Eidetica snapshot.
    pub async fn entries_at_snapshot(
        database: &Database,
        snapshot: &Snapshot,
    ) -> anyhow::Result<Vec<SessionEntry>> {
        Ok(Self::history_at(database, snapshot)
            .await?
            .entries()
            .await?
            .into_iter()
            .map(|(_, entry)| entry)
            .collect())
    }

    /// Check whether this database contains any queued durable work at a
    /// pinned snapshot. Used by reconnect reconciliation.
    pub async fn has_queued_work_at(
        &self,
        snapshot: Snapshot,
        is_agent: impl Fn(&str) -> bool,
        live_attempts: &HashSet<String>,
    ) -> anyhow::Result<bool> {
        Ok(self
            .turn_requests_at(snapshot.clone(), is_agent, live_attempts)
            .await?
            .into_iter()
            .any(|request| request.state == TurnRequestState::Queued)
            || self
                .command_requests_at(&snapshot, live_attempts)
                .await?
                .into_iter()
                .any(|request| request.state == TurnRequestState::Queued))
    }

    /// Load the transcript rows with their stable row identities at an
    /// immutable Eidetica snapshot. Row identity survives sync and rebase,
    /// which makes it the key durable consumers (transport delivery progress)
    /// track instead of timestamps or content.
    pub async fn entries_with_ids_at_snapshot(
        database: &Database,
        snapshot: &Snapshot,
    ) -> anyhow::Result<Vec<(TurnRequestId, SessionEntry)>> {
        Self::history_at(database, snapshot).await?.entries().await
    }

    /// Assemble the compacted transcript for legacy callers (e.g. /compact).
    pub async fn context_entries(&self) -> anyhow::Result<Vec<SessionEntry>> {
        Self::history(&self.database).await?.context_entries().await
    }

    pub async fn context_entries_at(
        database: Database,
        snapshot: Snapshot,
    ) -> anyhow::Result<Vec<SessionEntry>> {
        Self::history_at(&database, &snapshot)
            .await?
            .context_entries()
            .await
    }

    /// Identity of native compaction coverage at one immutable snapshot.
    /// Ordinary new input/tool records do not invalidate background work;
    /// competing compact commands or positional summaries do.
    pub(crate) async fn compaction_fence_at(
        database: &Database,
        snapshot: &Snapshot,
    ) -> anyhow::Result<Vec<String>> {
        let txn = database.new_transaction_at(snapshot).await?;
        let commands = txn
            .get_store::<Table<SessionCommandRequest>>(SESSION_COMMANDS_STORE)
            .await?;
        let mut fence = Vec::new();
        for (id, result) in txn
            .get_store::<Table<SessionCommandResult>>(SESSION_COMMAND_RESULTS_STORE)
            .await?
            .search(|r| matches!(r.outcome, SessionCommandOutcome::Compact { .. }))
            .await?
        {
            // Include the immutable source snapshot as well as the result:
            // equal summary text need not mean equal covered history.
            fence.push(serde_json::to_string(&(
                id.clone(),
                commands.get(&id).await?,
                result,
            ))?);
        }
        for (id, entry) in Self::entries_with_ids_at_snapshot(database, snapshot).await? {
            if entry.entry_type == EntryType::Summary {
                fence.push(serde_json::to_string(&(id, entry))?);
            }
        }
        fence.sort();
        Ok(fence)
    }

    /// Compatibility projection for flat callers. New selectors use grouped history.
    pub async fn context_with_tool_history(
        &self,
    ) -> anyhow::Result<(Vec<SessionEntry>, Vec<Vec<TurnTranscriptRecord>>)> {
        Self::history(&self.database)
            .await?
            .context()
            .await?
            .into_flat()
    }

    /// Compatibility projection for flat callers. New selectors use grouped history.
    pub async fn turn_context_with_tool_history(
        &self,
        current: &TurnRequestId,
        is_agent: impl Fn(&str) -> bool + Sync,
    ) -> anyhow::Result<(Vec<SessionEntry>, Vec<Vec<TurnTranscriptRecord>>)> {
        Self::history(&self.database)
            .await?
            .turn_context(current, is_agent)
            .await?
            .into_flat()
    }

    /// Keep the current and still-queued requests visible at the exact snapshot.
    pub async fn turn_context_view_at(
        &self,
        snapshot: Snapshot,
        current: &TurnRequestId,
        is_agent: impl Fn(&str) -> bool + Sync,
    ) -> anyhow::Result<SessionContextView> {
        Self::history_at(&self.database, &snapshot)
            .await?
            .turn_context(current, is_agent)
            .await
    }

    /// Read every selected-context store at the supplied immutable snapshot.
    /// A failed read is an error, never an in-memory transcript fallback.
    pub async fn context_view_at(&self, snapshot: Snapshot) -> anyhow::Result<SessionContextView> {
        Self::history_at(&self.database, &snapshot)
            .await?
            .context()
            .await
    }

    /// Bridge ingress is a core decision: adapter facts request a wake, but
    /// only the current, unambiguous attachment and synced ambient policy can
    /// authorize it. A suppressed request is still an observed context row.
    pub async fn add_bridge_input(
        &mut self,
        mut entry: SessionEntry,
        wake_requested: bool,
    ) -> anyhow::Result<TurnRequestId> {
        anyhow::ensure!(
            entry.entry_type == EntryType::Message,
            "bridge ingress requires a user message"
        );
        let source = entry
            .routing
            .as_ref()
            .and_then(|r| r.source.as_ref())
            .ok_or_else(|| {
                anyhow::anyhow!("bridge ingress requires authenticated source provenance")
            })?;
        let attachment = session_attachment(&self.database)
            .await?
            .ok_or_else(|| anyhow::anyhow!("bridge ingress requires an external attachment"))?;
        anyhow::ensure!(
            attachment.transport == source.transport
                && attachment.login_id == source.login_id
                && attachment.channel == source.channel,
            "bridge ingress source does not match the session attachment"
        );
        let allowed = wake_requested
            && (!entry.routing.as_ref().is_some_and(|r| r.ambient_candidate)
                || ambient_participation_for_entry(&self.database, &entry).await);
        let accepts_matrix_feedback = allowed
            && source.transport == "matrix"
            && attachment.conversational_replies
            && entry
                .routing
                .as_ref()
                .and_then(|r| r.matrix_room.as_ref())
                .and_then(|room| room.encrypted)
                == Some(false);
        if !accepts_matrix_feedback && let Some(routing) = &mut entry.routing {
            routing.matrix_reply_feedback = None;
        }
        if !allowed {
            let timestamp = entry.timestamp;
            if let Some(routing) = &mut entry.routing {
                routing.matrix_room = None;
            }
            entry = SessionEntry::new_bridge_event(
                entry.sender,
                BridgeEventRole::Observation,
                entry.content,
                entry.routing,
            );
            entry.timestamp = timestamp;
        }
        self.add_entry(entry).await
    }

    /// Add an entry to the session, persisting it before it becomes visible
    /// in memory. A write failure is returned rather than logged: callers
    /// awaiting it (tool approvals above all) must know it did not land.
    pub async fn add_entry(&mut self, entry: SessionEntry) -> anyhow::Result<TurnRequestId> {
        let txn = if conversation::contract::retained_control(&entry) {
            // Stop/approval observations remain possible without an effective winner.
            self.database.new_transaction().await?
        } else {
            Self::legacy_history_transaction(&self.database).await?
        };
        let store = txn
            .get_store::<Table<SessionEntry>>(&self.store_name)
            .await
            .map_err(|e| anyhow::anyhow!("failed to open eidetica store: {e}"))?;
        let row_id = store
            .insert(entry.clone())
            .await
            .map_err(|e| anyhow::anyhow!("failed to persist entry to eidetica: {e}"))?;
        if entry_contributes_content(&entry) {
            mark_content_in_txn(&txn).await?;
        }
        txn.commit()
            .await
            .map_err(|e| anyhow::anyhow!("failed to commit to eidetica: {e}"))?;

        let request_id = TurnRequestId::parse(row_id);
        self.entries.push(entry);
        self.entry_ids.push(request_id.clone());
        Ok(request_id)
    }

    /// Initialize durable turn requests and signed commit timestamps on allocation.
    ///
    /// Creation records this before any request is appended. Older sessions
    /// get a turn baseline separately, without enabling timestamps.
    pub async fn initialize_turn_schema(database: &Database) -> anyhow::Result<()> {
        let txn = database.new_transaction().await?;
        txn.get_settings()?.set_entry_timestamps(true).await?;
        let meta = txn.get_store::<DocStore>(META_STORE).await?;
        meta.set_string(TURN_SCHEMA_KEY, TURN_SCHEMA_VERSION)
            .await?;
        meta.set_string(TURN_BASELINE_KEY, "[]").await?;
        txn.commit().await?;
        Ok(())
    }

    /// Record the compatibility boundary for an older session.
    ///
    /// This transaction writes the marker and the visible entry row ids
    /// together. An entry from a concurrent branch is not in the baseline and
    /// remains queued after the branches merge.
    pub async fn ensure_turn_schema_baseline(&self) -> anyhow::Result<()> {
        Self::ensure_turn_schema_baseline_from(&self.database, None).await
    }

    /// A lazy executor baselines the historical frontier it first observed,
    /// not the newer rows that caused it to wake up.
    pub(crate) async fn ensure_turn_schema_baseline_from(
        database: &Database,
        legacy: Option<&Snapshot>,
    ) -> anyhow::Result<()> {
        let txn = Self::legacy_history_transaction(database).await?;
        let meta = txn.get_store::<DocStore>(META_STORE).await?;
        if meta
            .get_string(TURN_SCHEMA_KEY)
            .await
            .is_ok_and(|version| version == TURN_SCHEMA_VERSION)
        {
            return Ok(());
        }
        let historical;
        let baseline_txn = if let Some(legacy) = legacy {
            historical = database.new_transaction_at(legacy).await?;
            &historical
        } else {
            &txn
        };
        let rows = baseline_txn
            .get_store::<Table<SessionEntry>>("entries")
            .await?
            .search(|_| true)
            .await?;
        let baseline: Vec<String> = rows.into_iter().map(|(id, _)| id).collect();
        meta.set_string(TURN_BASELINE_KEY, serde_json::to_string(&baseline)?)
            .await?;
        meta.set_string(TURN_SCHEMA_KEY, TURN_SCHEMA_VERSION)
            .await?;
        txn.commit().await?;
        Ok(())
    }

    /// Read only. A result without work is usable only for this exact
    /// frontier and Agent roster. An unreadable view is never proof of idle.
    pub(crate) async fn resident_work_at(
        database: &Database,
        at: &Snapshot,
        prior_legacy: Option<&Snapshot>,
        previously_observed: Option<&Snapshot>,
        is_agent: impl Fn(&str) -> bool,
    ) -> anyhow::Result<(bool, Option<Snapshot>)> {
        let read = Self::history_at(database, at).await?;
        read.require_legacy()?;
        let txn = database.new_transaction_at(at).await?;
        let meta = txn.get_store::<DocStore>(META_STORE).await?;
        let legacy = match meta.get_string(TURN_SCHEMA_KEY).await {
            Ok(version) if version == TURN_SCHEMA_VERSION => None,
            Ok(version) => anyhow::bail!("unsupported turn schema {version}"),
            Err(err) if err.is_not_found() => Some(prior_legacy.unwrap_or(at).clone()),
            Err(err) => return Err(err.into()),
        };
        let (entry_ids, entries) = history::entry_rows(&txn, "entries")
            .await?
            .into_iter()
            .unzip();
        let session = Self {
            conversation_id: ConversationId(database.root_id().to_string()),
            database: database.clone(),
            signing_key: None,
            entries,
            entry_ids,
            store_name: "entries".into(),
        };
        let baseline: HashSet<String> = match &legacy {
            Some(legacy) if legacy == at => {
                session.entry_ids.iter().map(ToString::to_string).collect()
            }
            Some(legacy) => {
                history::entry_rows(&database.new_transaction_at(legacy).await?, "entries")
                    .await?
                    .into_iter()
                    .map(|(id, _)| id.to_string())
                    .collect()
            }
            None => serde_json::from_str(&meta.get_string(TURN_BASELINE_KEY).await?)?,
        };
        let live = HashSet::new();
        let attempts = session.read_turn_attempts_at(at).await?;
        let states = index_attempt_states(attempts, &live);
        let mut maybe_mention = false;
        if let Some(previous) = previously_observed
            && let Some((id, entry)) = session.latest_entry_with_id()
            && matches!(entry.entry_type, EntryType::Message)
            && is_agent(&entry.sender)
            && !baseline.contains(id.as_str())
            && !states.contains_key(id)
        {
            let mentioned = parse_mentions(&entry.content);
            if mentioned
                .iter()
                .any(|name| !name.eq_ignore_ascii_case(&entry.sender))
                && try_read_meta_at(database, at)
                    .await?
                    .agents
                    .iter()
                    .any(|agent| {
                        is_agent(&agent.display_name)
                            && !agent.display_name.eq_ignore_ascii_case(&entry.sender)
                            && mentioned
                                .iter()
                                .any(|name| name.eq_ignore_ascii_case(&agent.display_name))
                    })
            {
                // A metadata-only write can leave the same Agent message at
                // the tip. Require a new row, not merely a new snapshot.
                let prior = database.new_transaction_at(previous).await?;
                let rows = prior.get_store::<Table<SessionEntry>>("entries").await?;
                match rows.get(id.as_str()).await {
                    Err(error) if error.is_not_found() => maybe_mention = true,
                    Err(error) => return Err(error.into()),
                    Ok(_) => {}
                }
            }
        }
        let mut interrupted = HashSet::new();
        for request in session.turn_requests_with_states(is_agent, states, baseline)? {
            match request.state {
                TurnRequestState::Queued => return Ok((true, legacy)),
                TurnRequestState::Interrupted { attempt_id } => {
                    interrupted.insert(attempt_id);
                }
                _ => {}
            }
        }
        let actionable = maybe_mention
            || session
                .command_requests_at(at, &live)
                .await?
                .into_iter()
                .any(|request| request.state == TurnRequestState::Queued)
            || Self::has_job_wait_checkpoint_in(&txn, &interrupted).await?;
        Ok((actionable, legacy))
    }

    /// Reconcile durable turn requests in session order.
    ///
    /// A started attempt is `InFlight` only when it belongs to this process.
    /// Any other unmatched start is interrupted. It may have caused external
    /// effects, so it is never returned as queued work.
    pub async fn turn_requests(
        &self,
        is_agent: impl Fn(&str) -> bool,
        live_attempts: &std::collections::HashSet<String>,
    ) -> anyhow::Result<Vec<TurnRequest>> {
        let attempts = self.read_turn_attempts().await?;
        let baseline = self.read_turn_baseline().await?;
        self.turn_requests_with_attempts(is_agent, live_attempts, attempts, baseline)
    }

    fn turn_requests_with_attempts(
        &self,
        is_agent: impl Fn(&str) -> bool,
        live_attempts: &std::collections::HashSet<String>,
        attempts: Vec<(String, TurnAttempt)>,
        baseline: HashSet<String>,
    ) -> anyhow::Result<Vec<TurnRequest>> {
        self.turn_requests_with_states(
            is_agent,
            index_attempt_states(attempts, live_attempts),
            baseline,
        )
    }

    fn turn_requests_with_states(
        &self,
        is_agent: impl Fn(&str) -> bool,
        states: HashMap<TurnRequestId, TurnRequestState>,
        baseline: HashSet<String>,
    ) -> anyhow::Result<Vec<TurnRequest>> {
        Ok(self
            .entries
            .iter()
            .zip(&self.entry_ids)
            .filter(|(entry, id)| is_turn_request(id, entry, &baseline, &is_agent))
            .map(|(entry, id)| {
                let entry = entry.clone();
                let id = id.clone();
                let state = states.get(&id).cloned().unwrap_or(TurnRequestState::Queued);
                TurnRequest { id, entry, state }
            })
            .collect())
    }

    /// Reconcile requests against one immutable database snapshot.
    pub async fn turn_requests_at(
        &self,
        snapshot: eidetica::Snapshot,
        is_agent: impl Fn(&str) -> bool,
        live_attempts: &std::collections::HashSet<String>,
    ) -> anyhow::Result<Vec<TurnRequest>> {
        let txn = self.database.new_transaction_at(&snapshot).await?;
        let (entry_ids, entries) = history::entry_rows(&txn, &self.store_name)
            .await?
            .into_iter()
            .unzip();
        let historical = Session {
            conversation_id: self.conversation_id.clone(),
            entries,
            entry_ids,
            database: self.database.clone(),
            signing_key: None,
            store_name: self.store_name.clone(),
        };
        let attempts = Self::read_turn_attempts_from(&txn).await?;
        let baseline =
            read_turn_baseline_from(&txn.get_store::<DocStore>(META_STORE).await?).await?;
        historical.turn_requests_with_attempts(is_agent, live_attempts, attempts, baseline)
    }

    /// Select the oldest durable request that may run on this process.
    ///
    /// Queued work runs normally. An in-flight request is selectable only when
    /// its attempt id is in `live_attempts`; explicit retry adds it there.
    /// Completed and interrupted requests never run automatically.
    pub async fn next_turn_request(
        &self,
        is_agent: impl Fn(&str) -> bool,
        live_attempts: &std::collections::HashSet<String>,
    ) -> anyhow::Result<Option<(TurnRequest, Option<String>)>> {
        let requests = self.turn_requests(is_agent, live_attempts).await?;
        Ok(requests
            .iter()
            .find_map(|request| match &request.state {
                TurnRequestState::InFlight { attempt_id } => {
                    Some((request.clone(), Some(attempt_id.clone())))
                }
                _ => None,
            })
            .or_else(|| {
                requests
                    .into_iter()
                    .find(|request| request.state == TurnRequestState::Queued)
                    .map(|request| (request, None))
            }))
    }

    /// Find a processable request by stable id, independent of lifecycle.
    pub async fn turn_request(
        &self,
        request_id: &TurnRequestId,
        is_agent: impl Fn(&str) -> bool,
        live_attempts: &std::collections::HashSet<String>,
    ) -> anyhow::Result<Option<TurnRequest>> {
        Ok(self
            .turn_requests(is_agent, live_attempts)
            .await?
            .into_iter()
            .find(|request| &request.id == request_id))
    }

    /// Submit an executor-owned command under a caller-generated stable id.
    /// Repeating the same id with an identical payload is idempotent; changing
    /// the payload under that id is rejected.
    pub async fn submit_command(&self, request: SessionCommandRequest) -> anyhow::Result<()> {
        let txn = Self::legacy_history_transaction(&self.database).await?;
        let store = txn
            .get_store::<Table<SessionCommandRequest>>(SESSION_COMMANDS_STORE)
            .await?;
        match store.get(request.command_id.as_str()).await {
            Ok(existing) if existing == request => return Ok(()),
            Ok(_) => anyhow::bail!(
                "command {} already exists with a different payload",
                request.command_id
            ),
            Err(error) if error.is_not_found() => {}
            Err(error) => return Err(error.into()),
        }
        let command_id = request.command_id.to_string();
        store.set(command_id, request).await?;
        txn.commit().await?;
        Ok(())
    }

    /// Return supported command work in stable session order with derived states.
    /// Unknown requests or outcomes stay in storage, not the execution queue.
    pub async fn command_requests(
        &self,
        live_attempts: &HashSet<String>,
    ) -> anyhow::Result<Vec<SessionCommandWork>> {
        let snapshot = self.database.snapshot().await?;
        self.command_requests_at(&snapshot, live_attempts).await
    }

    pub async fn command_requests_at(
        &self,
        snapshot: &Snapshot,
        live_attempts: &HashSet<String>,
    ) -> anyhow::Result<Vec<SessionCommandWork>> {
        let txn = self.database.new_transaction_at(snapshot).await?;
        let unsupported_results: HashSet<_> = txn
            .get_store::<Table<SessionCommandResult>>(SESSION_COMMAND_RESULTS_STORE)
            .await?
            .search(|result| matches!(result.outcome, SessionCommandOutcome::Unknown { .. }))
            .await?
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let mut requests = txn
            .get_store::<Table<SessionCommandRequest>>(SESSION_COMMANDS_STORE)
            .await?
            .search(|request| {
                !matches!(request.command, SessionCommand::Unknown { .. })
                    && !unsupported_results.contains(request.command_id.as_str())
            })
            .await?;
        requests.sort_by(|(left_id, left), (right_id, right)| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left_id.cmp(right_id))
        });
        let states =
            index_attempt_states(Self::read_turn_attempts_from(&txn).await?, live_attempts);
        Ok(requests
            .into_iter()
            .map(|(_, request)| SessionCommandWork {
                state: states
                    .get(&request.command_id)
                    .cloned()
                    .unwrap_or(TurnRequestState::Queued),
                request,
            })
            .collect())
    }

    pub async fn next_command_request(
        &self,
        live_attempts: &HashSet<String>,
    ) -> anyhow::Result<Option<(SessionCommandWork, Option<String>)>> {
        let requests = self.command_requests(live_attempts).await?;
        Ok(requests
            .iter()
            .find_map(|request| match &request.state {
                TurnRequestState::InFlight { attempt_id } => {
                    Some((request.clone(), Some(attempt_id.clone())))
                }
                _ => None,
            })
            .or_else(|| {
                requests
                    .into_iter()
                    .find(|request| request.state == TurnRequestState::Queued)
                    .map(|request| (request, None))
            }))
    }

    pub async fn command_result(
        &self,
        command_id: &TurnRequestId,
    ) -> anyhow::Result<Option<SessionCommandResult>> {
        let txn = self.database.new_transaction().await?;
        let store = txn
            .get_store::<Table<SessionCommandResult>>(SESSION_COMMAND_RESULTS_STORE)
            .await?;
        match store.get(command_id.as_str()).await {
            Ok(result) => Ok(Some(result)),
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Complete a command atomically with its typed result.
    pub async fn complete_command_attempt(
        &self,
        attempt: &TurnAttempt,
        outcome: SessionCommandOutcome,
    ) -> anyhow::Result<SessionCommandResult> {
        let completed_at = Utc::now();
        let completed = TurnAttempt {
            status: TurnAttemptStatus::Completed,
            completed_at: Some(completed_at),
            ..attempt.clone()
        };
        let result = SessionCommandResult {
            command_id: attempt.request_id.clone(),
            attempt_id: attempt.attempt_id.clone(),
            completed_at,
            outcome,
        };
        let txn = self.database.new_transaction().await?;
        let completed_attempt_id = completed.attempt_id.clone();
        txn.get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
            .await?
            .set(completed_attempt_id, completed)
            .await?;
        txn.get_store::<Table<SessionCommandResult>>(SESSION_COMMAND_RESULTS_STORE)
            .await?
            .set(result.command_id.as_str(), result.clone())
            .await?;
        txn.commit().await?;
        Ok(result)
    }

    /// Atomically accept a retry command and start the target turn attempt.
    pub async fn accept_retry_command(
        &self,
        command_attempt: &TurnAttempt,
        target_request_id: TurnRequestId,
    ) -> anyhow::Result<TurnAttempt> {
        let generation = self
            .read_turn_attempts()
            .await?
            .into_iter()
            .filter(|(_, attempt)| attempt.request_id == target_request_id)
            .map(|(_, attempt)| attempt.generation)
            .max()
            .unwrap_or(0)
            + 1;
        let target_attempt = TurnAttempt {
            attempt_id: uuid::Uuid::new_v4().to_string(),
            request_id: target_request_id,
            started_at: Utc::now(),
            generation,
            status: TurnAttemptStatus::Started,
            completed_at: None,
        };
        let completed_at = Utc::now();
        let completed_command = TurnAttempt {
            status: TurnAttemptStatus::Completed,
            completed_at: Some(completed_at),
            ..command_attempt.clone()
        };
        let result = SessionCommandResult {
            command_id: command_attempt.request_id.clone(),
            attempt_id: command_attempt.attempt_id.clone(),
            completed_at,
            outcome: SessionCommandOutcome::RetryAccepted {
                target_attempt_id: target_attempt.attempt_id.clone(),
            },
        };
        let txn = self.database.new_transaction().await?;
        let attempts = txn
            .get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
            .await?;
        attempts
            .set(&target_attempt.attempt_id, target_attempt.clone())
            .await?;
        let completed_command_id = completed_command.attempt_id.clone();
        attempts
            .set(completed_command_id, completed_command)
            .await?;
        let command_id = result.command_id.to_string();
        txn.get_store::<Table<SessionCommandResult>>(SESSION_COMMAND_RESULTS_STORE)
            .await?
            .set(command_id, result)
            .await?;
        txn.commit().await?;
        Ok(target_attempt)
    }

    /// Re-read and validate the retry precondition immediately before the
    /// serialized executor accepts it.
    pub async fn accept_retry_command_if_interrupted(
        &self,
        command_attempt: &TurnAttempt,
        target_request_id: TurnRequestId,
        expected_interrupted_attempt_id: &str,
        live_attempts: &HashSet<String>,
    ) -> anyhow::Result<Option<TurnAttempt>> {
        let attempts = self.read_turn_attempts().await?;
        let state = index_attempt_states(attempts, live_attempts)
            .remove(&target_request_id)
            .unwrap_or(TurnRequestState::Queued);
        if !matches!(
            state,
            TurnRequestState::Interrupted { ref attempt_id }
                if attempt_id == expected_interrupted_attempt_id
        ) {
            return Ok(None);
        }
        self.accept_retry_command(command_attempt, target_request_id)
            .await
            .map(Some)
    }

    /// Read lifecycle state for an arbitrary processable entry.
    ///
    /// Agent mentions use this without joining the ordinary human/directive
    /// queue. They keep the existing latest-message routing and gain crash
    /// recovery.
    pub async fn turn_state_for_entry(
        &self,
        entry_id: &TurnRequestId,
        live_attempts: &std::collections::HashSet<String>,
    ) -> anyhow::Result<TurnRequestState> {
        let attempts = self.read_turn_attempts().await?;
        Ok(index_attempt_states(attempts, live_attempts)
            .remove(entry_id)
            .unwrap_or(TurnRequestState::Queued))
    }

    /// Persist attempt start before model or tool execution.
    pub async fn start_turn_attempt(
        &self,
        request_id: TurnRequestId,
    ) -> anyhow::Result<TurnAttempt> {
        self.start_turn_attempt_as(request_id, uuid::Uuid::new_v4().to_string())
            .await
    }

    /// Start an attempt under a caller-chosen ID, so an executor can mark it
    /// live before the Started record becomes visible to observers.
    pub async fn start_turn_attempt_as(
        &self,
        request_id: TurnRequestId,
        attempt_id: String,
    ) -> anyhow::Result<TurnAttempt> {
        let generation = self
            .read_turn_attempts()
            .await?
            .into_iter()
            .filter(|(_, attempt)| attempt.request_id == request_id)
            .map(|(_, attempt)| attempt.generation)
            .max()
            .unwrap_or(0)
            + 1;
        let attempt = TurnAttempt {
            attempt_id,
            request_id,
            started_at: Utc::now(),
            generation,
            status: TurnAttemptStatus::Started,
            completed_at: None,
        };
        self.write_turn_attempt(&attempt).await?;
        Ok(attempt)
    }

    /// Mark an attempt complete in the same transaction as its final entry.
    pub async fn complete_turn_attempt(
        &mut self,
        attempt: &TurnAttempt,
        final_entry: Option<SessionEntry>,
    ) -> anyhow::Result<()> {
        self.complete_turn_attempt_with_transcript(attempt, final_entry, None)
            .await
    }

    /// Commit the final visible entry, terminal model record, and completion
    /// as one fact. Callers without an outbound room reply retain this API.
    pub async fn complete_turn_attempt_with_transcript(
        &mut self,
        attempt: &TurnAttempt,
        final_entry: Option<SessionEntry>,
        transcript: Option<TurnTranscriptRecord>,
    ) -> anyhow::Result<()> {
        self.complete_turn_attempt_with_outbound(attempt, final_entry, None, transcript)
            .await
    }

    /// An external-origin reply has a local final and an addressed outbox row.
    /// Neither may commit without the other or without the completed attempt.
    pub async fn complete_turn_attempt_with_outbound(
        &mut self,
        attempt: &TurnAttempt,
        final_entry: Option<SessionEntry>,
        outbound: Option<SessionEntry>,
        transcript: Option<TurnTranscriptRecord>,
    ) -> anyhow::Result<()> {
        self.complete_turn_attempt_for_branch(
            attempt,
            final_entry,
            outbound,
            transcript,
            None,
            false,
        )
        .await
    }

    /// A job execution branch commits its delivered outcome, the job receipt
    /// and its terminal transcript with the completion. The receipt slot is
    /// never replaced: a branch finding another branch's receipt fails here
    /// and keeps its result as undelivered evidence instead.
    async fn complete_turn_attempt_for_branch(
        &mut self,
        attempt: &TurnAttempt,
        final_entry: Option<SessionEntry>,
        outbound: Option<SessionEntry>,
        transcript: Option<TurnTranscriptRecord>,
        branch: Option<&str>,
        transcript_already_recorded: bool,
    ) -> anyhow::Result<()> {
        if let Some(send) = outbound.as_ref() {
            if send.bridge_role() != Some(BridgeEventRole::Outbound) {
                anyhow::bail!("turn outbound must be a supported bridge outbound event");
            }
            let final_entry = final_entry.as_ref().ok_or_else(|| {
                anyhow::anyhow!("turn outbound requires a local final in the same transaction")
            })?;
            let destination = send
                .routing
                .as_ref()
                .filter(|routing| routing.source.is_none() && routing.destinations.len() == 1)
                .and_then(|routing| routing.destinations.first())
                .filter(|destination| {
                    !destination.transport.is_empty()
                        && !destination.login_id.is_empty()
                        && !destination.channel.is_empty()
                })
                .ok_or_else(|| {
                    anyhow::anyhow!("turn outbound needs one addressed external destination")
                })?;
            let send_id = destination
                .message_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| anyhow::anyhow!("turn outbound needs a durable send identity"))?;
            if final_entry.entry_type != EntryType::Message
                || final_entry.sender != send.sender
                || send.bridge_body().as_deref() != Some(final_entry.content.as_str())
                || final_entry
                    .routing
                    .as_ref()
                    .and_then(|routing| routing.outbound_id.as_deref())
                    != Some(send_id)
            {
                anyhow::bail!("turn final and addressed outbox event must match");
            }
        }
        let mut final_entry = final_entry;
        if transcript
            .as_ref()
            .is_some_and(|record| record.identity.is_some())
            && let Some(metadata) = final_entry
                .as_mut()
                .and_then(|entry| entry.metadata.as_mut())
        {
            metadata.turn_attempt_id = Some(attempt.attempt_id.clone());
        }
        let completed = TurnAttempt {
            status: TurnAttemptStatus::Completed,
            completed_at: Some(Utc::now()),
            ..attempt.clone()
        };
        let txn = Self::legacy_history_transaction(&self.database).await?;
        if let Some(accepted) = crate::session::jobs::read_accepted_job_in_txn(&txn).await? {
            anyhow::ensure!(
                jobs::read_job_result_in_txn(&txn).await?.is_none(),
                "job already settled by another execution"
            );
            // Only actual model text can ask a question. Validated finish data
            // and fallback tool output can have the same shape without pausing.
            let model_text = transcript
                .as_ref()
                .and_then(TurnTranscriptRecord::terminal_model_text);
            let question_entry = final_entry
                .as_ref()
                .filter(|entry| Some(entry.content.as_str()) == model_text);
            let decision = Box::pin(jobs::input::pause_in_txn(
                &txn,
                &accepted,
                attempt,
                branch,
                question_entry,
            ))
            .await?;
            match decision {
                jobs::input::PauseDecision::Paused => {
                    if let (Some(branch), Some(record)) = (branch, transcript.as_ref()) {
                        execution::transcript_in_txn(&txn, branch, record).await?;
                    }
                }
                jobs::input::PauseDecision::NotQuestion
                | jobs::input::PauseDecision::Rejected(_) => {
                    if let jobs::input::PauseDecision::Rejected(diagnostic) = decision
                        && let Some(entry) = final_entry.as_mut()
                    {
                        entry.entry_type = EntryType::Error;
                        entry.content = diagnostic;
                        entry.routing = None;
                    }
                    let terminal = crate::session::jobs::job_terminal_for(final_entry.as_ref())
                        .ok_or_else(|| {
                            anyhow::anyhow!("job completion has an invalid terminal entry")
                        })?;
                    let result = crate::session::jobs::JobResult {
                        attempt_id: attempt.attempt_id.clone(),
                        terminal,
                        execution_id: branch.map(str::to_string),
                    };
                    if let Some(branch) = branch {
                        execution::outcome_in_txn(
                            &txn,
                            &execution::ExecutionOutcome {
                                execution_id: branch.to_string(),
                                result: result.clone(),
                                delivered: true,
                            },
                            transcript.as_ref(),
                        )
                        .await?;
                    }
                    crate::session::jobs::write_job_result_in_txn(&txn, &result).await?;
                }
            }
        }
        let mut committed_entries = Vec::new();
        let has_final = final_entry.is_some();
        let mut contributes_content = final_entry
            .iter()
            .chain(outbound.iter())
            .any(entry_contributes_content);
        if final_entry.is_some() || outbound.is_some() {
            let entries = txn
                .get_store::<Table<SessionEntry>>(&self.store_name)
                .await?;
            for entry in final_entry.into_iter().chain(outbound) {
                let id = entries.insert(entry.clone()).await?;
                committed_entries.push((TurnRequestId::parse(id), entry));
            }
        }
        worker_links::complete_in_txn(
            &txn,
            attempt,
            branch,
            if has_final {
                committed_entries.first().map(|(id, entry)| (id, entry))
            } else {
                None
            },
            transcript.as_ref(),
        )
        .await?;
        txn.get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
            .await?
            .set(completed.attempt_id.clone(), completed)
            .await?;
        if let Some(record) = transcript {
            let key = turn_transcript_key(&record);
            let store = txn
                .get_store::<Table<TurnTranscriptRecord>>(TURN_TRANSCRIPT_STORE)
                .await?;
            if !contributes_content
                && !transcript_already_recorded
                && transcript_contributes_content(&record)
            {
                // The recorder already knows it persisted its terminal row. Only
                // other callers with a stable key need to check for an existing row.
                contributes_content = if record.identity.is_none() {
                    true // A fresh key is minted for each unidentified record.
                } else {
                    match store.get(&key).await {
                        Ok(_) => false,
                        Err(error) if error.is_not_found() => true,
                        Err(error) => return Err(error.into()),
                    }
                };
            }
            store.set(key, record).await?;
        }
        if contributes_content {
            mark_content_in_txn(&txn).await?;
        }
        txn.commit().await?;
        for (id, entry) in committed_entries {
            self.entries.push(entry);
            self.entry_ids.push(id);
        }
        Ok(())
    }

    pub async fn append_turn_transcript(
        &self,
        record: TurnTranscriptRecord,
        display_entries: Vec<SessionEntry>,
    ) -> anyhow::Result<()> {
        self.append_turn_transcript_for_branch(record, display_entries, None)
            .await
    }

    /// The branch copy keeps each execution's records separately readable
    /// even when two branches of one attempt reuse a sequence number.
    async fn append_turn_transcript_for_branch(
        &self,
        record: TurnTranscriptRecord,
        display_entries: Vec<SessionEntry>,
        branch: Option<&str>,
    ) -> anyhow::Result<()> {
        let txn = Self::legacy_history_transaction(&self.database).await?;
        if let Some(branch) = branch {
            execution::transcript_in_txn(&txn, branch, &record).await?;
        }
        if let TurnTranscriptMessage::Steering {
            model_sequence,
            inputs,
        } = &record.message
        {
            steering::dispatch_in_txn(&txn, *model_sequence, inputs).await?;
        }
        let record_sequence = record.sequence;
        let display_attempt = record.attempt_id.clone();
        let contributes_content = transcript_contributes_content(&record)
            || display_entries.iter().any(entry_contributes_content);
        let key = turn_transcript_key(&record);
        txn.get_store::<Table<TurnTranscriptRecord>>(TURN_TRANSCRIPT_STORE)
            .await?
            .set(key, record)
            .await?;
        let entries = txn
            .get_store::<Table<SessionEntry>>(&self.store_name)
            .await?;
        for (index, entry) in display_entries.into_iter().enumerate() {
            // Shared timestamp within one boundary; index pins its FIFO display
            // order instead of Table's random insertion UUIDs.
            entries
                .set(
                    format!(
                        "{}:{}:{:020}:{index:010}",
                        display_attempt,
                        branch.unwrap_or(""),
                        record_sequence
                    ),
                    entry,
                )
                .await?;
        }
        if contributes_content {
            mark_content_in_txn(&txn).await?;
        }
        txn.commit().await?;
        Ok(())
    }

    pub async fn turn_transcript(
        &self,
        attempt_id: &str,
    ) -> anyhow::Result<Vec<TurnTranscriptRecord>> {
        let txn = self.database.new_transaction().await?;
        let mut records: Vec<_> = txn
            .get_store::<Table<TurnTranscriptRecord>>(TURN_TRANSCRIPT_STORE)
            .await?
            .search(|record| record.attempt_id == attempt_id)
            .await?
            .into_iter()
            .map(|(_, record)| record)
            .collect();
        records.sort_by_key(|record| record.sequence);
        Ok(records)
    }

    /// Visible, unexpired per-turn claims. Never infer activity from Ack or
    /// session-level runtime ownership. Action callers always read fresh evidence;
    /// presentation clients may retain [`TurnActivity`] between write callbacks.
    pub async fn active_turn_attempts(database: &Database) -> anyhow::Result<Vec<String>> {
        Ok(Self::turn_activity(database)
            .await?
            .active_at(Utc::now())
            .map(str::to_owned)
            .collect())
    }

    /// Read activity using this handle's identity and the native Verified view.
    pub async fn turn_activity(database: &Database) -> anyhow::Result<TurnActivity> {
        let txn = database.new_transaction().await?;
        let attempts = txn
            .get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
            .await?
            .search(|_| true)
            .await?
            .into_iter()
            .map(|(_, a)| a)
            .collect();
        let heartbeats = txn
            .get_store::<Table<DateTime<Utc>>>(TURN_ACTIVITY_STORE)
            .await?
            .search(|_| true)
            .await?
            .into_iter()
            .collect();
        Ok(TurnActivity::from_rows(attempts, &heartbeats))
    }

    /// Record a user stop for the one visibly active turn. No active turn is
    /// a no-op; queued requests and interrupted attempts are not targeted.
    pub async fn request_stop(&mut self, sender: &str) -> anyhow::Result<bool> {
        let mut targets = Vec::new();
        for id in Self::active_turn_attempts(&self.database).await? {
            if let Some(attempt) = self.read_turn_attempt(&id).await?
                && self.entry_ids.contains(&attempt.request_id)
            {
                targets.push(CancelRequest {
                    request_id: attempt.request_id,
                    attempt_id: attempt.attempt_id,
                });
            }
        }
        anyhow::ensure!(
            targets.len() <= 1,
            "multiple active turns; cannot choose a stop target"
        );
        let Some(target) = targets.pop() else {
            return Ok(false);
        };
        self.add_entry(SessionEntry {
            sender: sender.to_string(),
            content: serde_json::to_string(&target)?,
            timestamp: Utc::now(),
            entry_type: EntryType::Cancel,
            metadata: None,
            routing: None,
        })
        .await?;
        Ok(true)
    }

    /// Renew only the activity timestamp; the original started_at remains an
    /// audit fact. Completion lives in a separate store from these writes.
    pub async fn renew_turn_activity(database: &Database, attempt_id: &str) -> anyhow::Result<()> {
        let txn = database.new_transaction().await?;
        txn.get_store::<Table<DateTime<Utc>>>(TURN_ACTIVITY_STORE)
            .await?
            .set(attempt_id, Utc::now())
            .await?;
        txn.commit().await?;
        Ok(())
    }

    async fn read_turn_attempts(&self) -> anyhow::Result<Vec<(String, TurnAttempt)>> {
        let txn = self.database.new_transaction().await?;
        Ok(txn
            .get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
            .await?
            .search(|_| true)
            .await?)
    }

    pub(crate) async fn read_turn_attempt(
        &self,
        attempt_id: &str,
    ) -> anyhow::Result<Option<TurnAttempt>> {
        let txn = self.database.new_transaction().await?;
        let store = txn
            .get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
            .await?;
        match store.get(attempt_id).await {
            Ok(attempt) => Ok(Some(attempt)),
            Err(e) if e.is_not_found() => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    async fn read_turn_attempts_at(
        &self,
        snapshot: &eidetica::Snapshot,
    ) -> anyhow::Result<Vec<(String, TurnAttempt)>> {
        let txn = self.database.new_transaction_at(snapshot).await?;
        Self::read_turn_attempts_from(&txn).await
    }

    async fn read_turn_attempts_from(
        txn: &eidetica::Transaction,
    ) -> anyhow::Result<Vec<(String, TurnAttempt)>> {
        Ok(txn
            .get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
            .await?
            .search(|_| true)
            .await?)
    }

    async fn read_turn_baseline(&self) -> anyhow::Result<HashSet<String>> {
        let txn = self.database.new_transaction().await?;
        read_turn_baseline_from(&txn.get_store::<DocStore>(META_STORE).await?).await
    }

    async fn read_turn_baseline_at(
        &self,
        snapshot: &eidetica::Snapshot,
    ) -> anyhow::Result<HashSet<String>> {
        let txn = self.database.new_transaction_at(snapshot).await?;
        read_turn_baseline_from(&txn.get_store::<DocStore>(META_STORE).await?).await
    }

    async fn write_turn_attempt(&self, attempt: &TurnAttempt) -> anyhow::Result<()> {
        let txn = Self::legacy_history_transaction(&self.database).await?;
        txn.get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
            .await?
            .set(&attempt.attempt_id, attempt.clone())
            .await?;
        txn.commit().await?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn attempts_for_test(&self) -> Vec<TurnAttempt> {
        self.read_turn_attempts()
            .await
            .unwrap()
            .into_iter()
            .map(|(_, attempt)| attempt)
            .collect()
    }

    /// Get the most recent entry, if any
    pub fn latest_entry(&self) -> Option<&SessionEntry> {
        self.entries.last()
    }

    pub(crate) fn latest_entry_with_id(&self) -> Option<(&TurnRequestId, &SessionEntry)> {
        self.entry_ids.last().zip(self.entries.last())
    }

    /// Get all entries in the session
    pub fn entries(&self) -> &[SessionEntry] {
        &self.entries
    }

    /// Every loaded entry paired with its stable row identity, in transcript order.
    pub fn entries_with_ids(&self) -> impl Iterator<Item = (&TurnRequestId, &SessionEntry)> {
        self.entry_ids.iter().zip(self.entries.iter())
    }

    /// Get the underlying eidetica Database handle (for sharing with tools)
    pub fn database(&self) -> &Database {
        &self.database
    }

    /// Read session metadata from the session's own DB.
    /// Returns `SessionMeta::default()` if no meta has been written yet.
    pub async fn read_meta(&self) -> SessionMeta {
        read_meta_from_db(&self.database).await
    }

    /// Fallible metadata read for clients retaining cached state.
    pub async fn try_read_meta(&self) -> anyhow::Result<SessionMeta> {
        try_read_meta_from_db(&self.database).await
    }

    /// Mutate session metadata in the session's own DB.
    /// The closure receives the current meta (default only for absent fields).
    /// Storage/read errors or malformed existing fields refuse the whole update
    /// before invoking the closure or writing; existing values are not reset.
    /// See [`update_meta_on_db`] for the shared cross-surface contract.
    pub async fn update_meta<F>(&self, mutator: F) -> anyhow::Result<()>
    where
        F: FnOnce(&mut SessionMeta),
    {
        update_meta_on_db(&self.database, mutator).await
    }
}

fn is_turn_request(
    id: &TurnRequestId,
    entry: &SessionEntry,
    baseline: &HashSet<String>,
    is_agent: &dyn Fn(&str) -> bool,
) -> bool {
    (entry.entry_type == EntryType::Directive
        || (entry.entry_type == EntryType::Message && !is_agent(&entry.sender)))
        && !baseline.contains(id.as_str())
}

async fn read_turn_baseline_from(store: &DocStore) -> anyhow::Result<HashSet<String>> {
    match store.get_string(TURN_BASELINE_KEY).await {
        Ok(value) => Ok(serde_json::from_str(&value)?),
        Err(_) => Ok(HashSet::new()),
    }
}

fn index_attempt_states(
    attempts: Vec<(String, TurnAttempt)>,
    live_attempts: &HashSet<String>,
) -> HashMap<TurnRequestId, TurnRequestState> {
    #[derive(Default)]
    struct Facts {
        completed: Option<(u64, String)>,
        live: Option<(u64, String)>,
        started: Option<(u64, String)>,
    }

    let mut facts: HashMap<TurnRequestId, Facts> = HashMap::new();
    for (_, attempt) in attempts {
        let request = facts.entry(attempt.request_id).or_default();
        let target = match attempt.status {
            TurnAttemptStatus::Completed => &mut request.completed,
            TurnAttemptStatus::Started if live_attempts.contains(&attempt.attempt_id) => {
                &mut request.live
            }
            TurnAttemptStatus::Started => &mut request.started,
        };
        let candidate = (attempt.generation, attempt.attempt_id);
        if target.as_ref().is_none_or(|current| candidate > *current) {
            *target = Some(candidate);
        }
    }

    facts
        .into_iter()
        .map(|(id, facts)| {
            let state = if let Some((_, attempt_id)) = facts.completed {
                TurnRequestState::Completed { attempt_id }
            } else if let Some((_, attempt_id)) = facts.live {
                TurnRequestState::InFlight { attempt_id }
            } else if let Some((_, attempt_id)) = facts.started {
                TurnRequestState::Interrupted { attempt_id }
            } else {
                TurnRequestState::Queued
            };
            (id, state)
        })
        .collect()
}

/// Read the canonical name without treating a failed read as an unnamed session.
pub(crate) async fn read_session_name_from_db(
    database: &Database,
) -> anyhow::Result<Option<String>> {
    let txn = database.new_transaction().await?;
    let store = txn.get_store::<DocStore>(META_STORE).await?;
    let doc = store.get_all().await?;
    doc.get("name")
        .map(|value| value.try_into().map_err(anyhow::Error::from))
        .transpose()
}

/// Read session metadata leniently from one meta DocStore view.
/// Store read errors return default metadata; absent or malformed fields
/// fall back individually without discarding other valid fields.
pub async fn read_meta_from_db(database: &Database) -> SessionMeta {
    let Ok(txn) = database.new_transaction().await else {
        return SessionMeta::default();
    };
    let Ok(store) = txn.get_store::<DocStore>(META_STORE).await else {
        return SessionMeta::default();
    };

    let Ok(doc) = store.get_all().await else {
        return SessionMeta::default();
    };
    let text = |key: &str| -> Option<String> { doc.get(key).and_then(|v| v.try_into().ok()) };

    let agents: Vec<AgentRef> = match text("agents") {
        Some(json) => serde_json::from_str(&json).unwrap_or_else(|e| {
            warn!("Malformed agents list in SessionMeta, ignoring: {e}");
            Vec::new()
        }),
        None => Vec::new(),
    };

    let agent_models: HashMap<String, String> = match text("agent_models") {
        Some(json) => serde_json::from_str(&json).unwrap_or_else(|e| {
            warn!("Malformed agent_models map in SessionMeta, ignoring: {e}");
            HashMap::new()
        }),
        None => HashMap::new(),
    };

    let burst_budget_override = text("burst_budget_override").and_then(|s| s.parse().ok());

    let capabilities: crate::grants::Grants = match text("capabilities") {
        Some(json) => serde_json::from_str(&json).unwrap_or_else(|e| {
            warn!("Malformed capabilities in SessionMeta, ignoring: {e}");
            Default::default()
        }),
        None => Default::default(),
    };

    let ambient_raw = text("bridge_ambient_v1").or_else(|| text("matrix_ambient_v1"));
    let ambient_participation = ambient_raw.and_then(|json| serde_json::from_str(&json).ok());

    SessionMeta {
        ambient_participation,
        name: text("name"),
        description: text("description"),
        agent_name: text("agent_name"),
        agents,
        host_agent_db_id: text("host_agent_db_id"),
        model: text("model"),
        agent_models,
        role_name: text("role_name"),
        role_prompt: text("role_prompt"),
        backend_name: text("backend_name"),
        backend_url: text("backend_url"),
        backend_key_ref: text("backend_key_ref"),
        burst_budget_override,
        capabilities,
    }
}

/// Read session metadata without confusing absent fields with storage failures.
/// Presentation clients use this when replacing a last-good cached snapshot.
pub async fn try_read_meta_from_db(database: &Database) -> anyhow::Result<SessionMeta> {
    try_read_meta_at(database, &database.snapshot().await?).await
}

/// Strict metadata from the same pinned view as the displayed transcript.
pub async fn try_read_meta_at(
    database: &Database,
    snapshot: &Snapshot,
) -> anyhow::Result<SessionMeta> {
    let txn = database.new_transaction_at(snapshot).await?;
    let doc = txn
        .get_store::<DocStore>(META_STORE)
        .await?
        .get_all()
        .await?;
    let text = |key: &str| -> anyhow::Result<Option<String>> {
        doc.get(key)
            .map(|v| v.try_into().map_err(Into::into))
            .transpose()
    };
    fn json<T: serde::de::DeserializeOwned + Default>(value: Option<String>) -> anyhow::Result<T> {
        value
            .map(|v| serde_json::from_str(&v))
            .transpose()
            .map(|v| v.unwrap_or_default())
            .map_err(Into::into)
    }
    Ok(SessionMeta {
        name: text("name")?,
        description: text("description")?,
        agent_name: text("agent_name")?,
        agents: json(text("agents")?)?,
        host_agent_db_id: text("host_agent_db_id")?,
        model: text("model")?,
        agent_models: json(text("agent_models")?)?,
        role_name: text("role_name")?,
        role_prompt: text("role_prompt")?,
        backend_name: text("backend_name")?,
        backend_url: text("backend_url")?,
        backend_key_ref: text("backend_key_ref")?,
        burst_budget_override: text("burst_budget_override")?
            .map(|v| v.parse())
            .transpose()?,
        capabilities: json(text("capabilities")?)?,
        ambient_participation: text("bridge_ambient_v1")?
            .or(text("matrix_ambient_v1")?)
            .map(|v| serde_json::from_str(&v))
            .transpose()?,
    })
}

/// Apply a mutator to the meta DocStore of a session DB and commit.
///
/// Strictly read all existing metadata before invoking the mutator. An unreadable
/// store, wrong field type, malformed JSON or invalid numeric field refuses the
/// entire update, even when the requested edit targets another field. Only absent
/// fields receive defaults; a failed read never authorizes overwriting with them.
/// This applies to every caller, including commands, bridges and runtime/job
/// metadata writers. Supported legacy metadata formats remain readable. No
/// malformed-data repair or recovery policy is implemented by this helper.
pub async fn update_meta_on_db<F>(database: &Database, mutator: F) -> anyhow::Result<()>
where
    F: FnOnce(&mut SessionMeta),
{
    let mut current = try_read_meta_from_db(database).await?;
    mutator(&mut current);

    let txn = database.new_transaction().await?;
    let store = txn.get_store::<DocStore>(META_STORE).await?;

    write_field(&store, "name", current.name.as_deref()).await?;
    write_field(&store, "description", current.description.as_deref()).await?;
    write_field(&store, "agent_name", current.agent_name.as_deref()).await?;
    if current.agents.is_empty() {
        let _ = store.delete("agents").await;
    } else {
        let json = serde_json::to_string(&current.agents)?;
        store.set_string("agents", json).await?;
    }
    write_field(
        &store,
        "host_agent_db_id",
        current.host_agent_db_id.as_deref(),
    )
    .await?;
    write_field(&store, "model", current.model.as_deref()).await?;
    if current.agent_models.is_empty() {
        let _ = store.delete("agent_models").await;
    } else {
        let json = serde_json::to_string(&current.agent_models)?;
        store.set_string("agent_models", json).await?;
    }
    let participation = current
        .ambient_participation
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    write_field(&store, "bridge_ambient_v1", participation.as_deref()).await?;
    // A disabled policy must not revive from the pre-upgrade Matrix key.
    let _ = store.delete("matrix_ambient_v1").await;
    write_field(&store, "role_name", current.role_name.as_deref()).await?;
    write_field(&store, "role_prompt", current.role_prompt.as_deref()).await?;
    write_field(&store, "backend_name", current.backend_name.as_deref()).await?;
    write_field(&store, "backend_url", current.backend_url.as_deref()).await?;
    write_field(
        &store,
        "backend_key_ref",
        current.backend_key_ref.as_deref(),
    )
    .await?;
    write_field(
        &store,
        "burst_budget_override",
        current
            .burst_budget_override
            .map(|n| n.to_string())
            .as_deref(),
    )
    .await?;
    if current.capabilities == crate::grants::Grants::default() {
        let _ = store.delete("capabilities").await;
    } else {
        let json = serde_json::to_string(&current.capabilities)?;
        store.set_string("capabilities", json).await?;
    }

    txn.commit().await?;
    Ok(())
}

/// Longest accepted session description, in Unicode scalar values.
pub const MAX_SESSION_DESCRIPTION_CHARS: usize = 200;

/// Validate user- or extension-supplied description text for storage.
///
/// Surrounding whitespace is trimmed. Empty text, text longer than
/// [`MAX_SESSION_DESCRIPTION_CHARS`], and control characters (including
/// newlines and tabs) are refused rather than silently rewritten, so a
/// description always renders as one bounded line in a session listing.
pub fn validate_session_description(raw: &str) -> Result<String, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Err("Description is empty".to_string());
    }
    let len = text.chars().count();
    if len > MAX_SESSION_DESCRIPTION_CHARS {
        return Err(format!(
            "Description is {len} characters; the limit is {MAX_SESSION_DESCRIPTION_CHARS}"
        ));
    }
    if text.chars().any(char::is_control) {
        return Err("Description must be a single line without control characters".to_string());
    }
    Ok(text.to_string())
}

/// Set (`Some`) or clear (`None`) a session's browse-only description.
///
/// The shared mutation path for commands and extensions. It validates input
/// with [`validate_session_description`], then writes through
/// [`update_meta_on_db`] with the caller's own `database` handle, so the
/// session's AuthSettings decide whether that caller may write. Returns the
/// stored value. The description stays out of model context.
pub async fn set_session_description(
    database: &Database,
    description: Option<&str>,
) -> anyhow::Result<Option<String>> {
    let description = description
        .map(validate_session_description)
        .transpose()
        .map_err(anyhow::Error::msg)?;
    let stored = description.clone();
    update_meta_on_db(database, |meta| meta.description = description).await?;
    Ok(stored)
}

/// No action can opt in without both the bridge's per-entry mark and a
/// current matching, still-bound session policy on the executor.
pub async fn ambient_participation_for_entry(database: &Database, entry: &SessionEntry) -> bool {
    let Some(source) = entry
        .routing
        .as_ref()
        .filter(|routing| routing.ambient_candidate)
        .and_then(|routing| routing.source.as_ref())
    else {
        return false;
    };
    if entry.entry_type != EntryType::Message {
        return false;
    }
    let Some(policy) = read_meta_from_db(database).await.ambient_participation else {
        return false;
    };
    policy.matches_source(&source.transport, &source.login_id, &source.channel)
        && session_attachment(database)
            .await
            .ok()
            .flatten()
            .is_some_and(|a| {
                a.transport == source.transport
                    && a.login_id == source.login_id
                    && a.channel == source.channel
            })
}

/// Executor receipt for an enable operation. A separate store avoids rewriting
/// the bridge-owned policy from a concurrently synced metadata snapshot.
pub async fn ambient_participation_receipt(database: &Database) -> anyhow::Result<Option<String>> {
    let txn = database.new_transaction().await?;
    let store = txn
        .get_store::<DocStore>("bridge_ambient_v1_receipt")
        .await?;
    if let Ok(value) = store.get_string("generation").await {
        return Ok(Some(value));
    }
    Ok(txn
        .get_store::<DocStore>("matrix_ambient_v1_receipt")
        .await?
        .get_string("generation")
        .await
        .ok())
}

pub async fn acknowledge_ambient_participation(
    database: &Database,
    generation: &str,
) -> anyhow::Result<()> {
    if ambient_participation_receipt(database).await?.as_deref() == Some(generation) {
        return Ok(());
    }
    let txn = database.new_transaction().await?;
    let store = txn
        .get_store::<DocStore>("bridge_ambient_v1_receipt")
        .await?;
    store.set_string("generation", generation).await?;
    txn.commit().await?;
    Ok(())
}

async fn write_field(store: &DocStore, key: &str, value: Option<&str>) -> anyhow::Result<()> {
    match value {
        Some(v) => {
            store.set_string(key, v).await?;
        }
        None => {
            // Ignore KeyNotFound on delete — just means it wasn't set.
            let _ = store.delete(key).await;
        }
    }
    Ok(())
}

/// What a session's own entries say about where it began: the timestamp of
/// its earliest entry, and the `"{transport}:{channel}"` source tag of the
/// first entry that arrived over a bridge.
///
/// The catalog caches both at creation, which works for a session this peer
/// created and not at all for one adopted from another peer: the adopting
/// peer knows only when *it* first saw the session, and re-derives that on
/// every adoption. Entries carry the real values and never drift, so an
/// adopted row can be seeded — and corrected — from them.
///
/// `entries` is expected in timestamp order, as [`Session::entries`] returns
/// it. Returns `(started_at, source)`, either of which is `None` when the
/// entries carry no evidence: an empty session, or one with no bridge-routed
/// entry (a purely local TUI/CLI conversation).
pub fn session_origin(entries: &[SessionEntry]) -> (Option<DateTime<Utc>>, Option<String>) {
    let started_at = entries.iter().map(|e| e.timestamp).min();
    let source = entries
        .iter()
        .find_map(|e| e.routing.as_ref()?.source.as_ref())
        .map(|s| format!("{}:{}", s.transport, s.channel));
    (started_at, source)
}

/// Find an authorized stop for this exact attempt. Agent-authored and
/// malformed events fail closed; wall-clock ordering is deliberately unused.
pub fn stop_request_for_turn<'a>(
    entries: &'a [SessionEntry],
    attempt: &TurnAttempt,
    is_agent: impl Fn(&str) -> bool,
) -> Option<&'a SessionEntry> {
    entries.iter().find(|entry| {
        entry.entry_type == EntryType::Cancel
            && !is_agent(&entry.sender)
            && serde_json::from_str::<CancelRequest>(&entry.content).is_ok_and(|target| {
                target.request_id == attempt.request_id && target.attempt_id == attempt.attempt_id
            })
    })
}

/// Extract `@<token>` mentions from free-form text. Returns the tokens
/// without the leading `@`, in appearance order. Tokens are split on
/// whitespace; punctuation directly adjacent to a mention is trimmed
/// from the tail (`@alpha,` → `alpha`).
pub fn parse_mentions(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for token in text.split_whitespace() {
        let Some(rest) = token.strip_prefix('@') else {
            continue;
        };
        let trimmed: String = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-' || *c == '.')
            .collect();
        if !trimmed.is_empty() {
            out.push(trimmed);
        }
    }
    out
}

/// Count the trailing run of agent-authored `Message` entries, i.e. the
/// length of the current agent→agent "burst". The run is broken (and the
/// burst considered reset) by the first human-authored `Message` or any
/// `Directive` (scheduler/system) walking backward from the latest entry.
/// Non-conversational entries (`Ack`, `ToolCall`, `ToolResult`, `Error`,
/// `Summary`) are transparent — they neither extend nor
/// reset the burst.
///
/// `is_agent` decides whether a sender name belongs to a known agent.
/// Used to bound mention-chained agent→agent recursion: once the trailing
/// burst reaches the budget, further agent wakes are suppressed until a
/// human (or Directive) speaks.
pub fn trailing_agent_message_burst(
    entries: &[SessionEntry],
    is_agent: impl Fn(&str) -> bool,
) -> usize {
    let mut burst = 0;
    for e in entries.iter().rev() {
        match e.entry_type {
            EntryType::Message => {
                if is_agent(&e.sender) {
                    burst += 1;
                } else {
                    break; // human message — burst boundary
                }
            }
            EntryType::Directive => break, // scheduler/system — burst boundary
            _ => {}                        // transparent to the burst
        }
    }
    burst
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn stop_requires_session_write_authority() {
        let (instance, _user, db) = test_session_db().await;
        let mut owner = Session::new(ConversationId("stop-auth".into()), db.clone()).await;
        let id = owner.add_entry(entry_at("user", 0, None)).await.unwrap();
        let attempt = owner.start_turn_attempt(id).await.unwrap();
        let read_only = Database::open(&instance, db.root_id()).await.unwrap();
        let mut client = Session::new(ConversationId("stop-auth".into()), read_only).await;
        assert!(client.request_stop("user").await.is_err());
        let fresh = Session::new(ConversationId("stop-auth".into()), db).await;
        assert!(stop_request_for_turn(fresh.entries(), &attempt, |_| false).is_none());
    }

    #[test]
    fn stop_targets_exact_attempt_not_clock_or_request_alone() {
        use super::*;
        let attempt = TurnAttempt {
            request_id: TurnRequestId::parse("request"),
            attempt_id: "attempt-1".into(),
            started_at: Utc::now(),
            generation: 0,
            status: TurnAttemptStatus::Started,
            completed_at: None,
        };
        let mut stop = SessionEntry {
            sender: "user".into(),
            content: serde_json::to_string(&CancelRequest {
                request_id: attempt.request_id.clone(),
                attempt_id: attempt.attempt_id.clone(),
            })
            .unwrap(),
            timestamp: attempt.started_at - chrono::Duration::days(1),
            entry_type: EntryType::Cancel,
            metadata: None,
            routing: None,
        };
        assert!(stop_request_for_turn(&[stop.clone()], &attempt, |_| false).is_some());
        let retry = TurnAttempt {
            attempt_id: "attempt-2".into(),
            generation: 1,
            ..attempt.clone()
        };
        stop.timestamp = Utc::now() + chrono::Duration::days(1);
        assert!(stop_request_for_turn(&[stop.clone()], &retry, |_| false).is_none());
        assert!(stop_request_for_turn(&[stop.clone()], &attempt, |_| true).is_none());
        stop.content = "{}".into();
        assert!(stop_request_for_turn(&[stop], &attempt, |_| false).is_none());
    }

    use super::test_helpers::*;
    use super::*;

    #[tokio::test]
    async fn lenient_meta_defaults_malformed_fields_and_preserves_warnings() {
        use tracing::instrument::WithSubscriber;

        #[derive(Clone, Default)]
        struct Warnings(std::sync::Arc<std::sync::Mutex<Vec<String>>>);
        impl tracing::field::Visit for Warnings {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0.lock().unwrap().push(format!("{value:?}"));
                }
            }
        }
        impl tracing::Subscriber for Warnings {
            fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
                *meta.level() == tracing::Level::WARN
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
            fn event(&self, event: &tracing::Event<'_>) {
                event.record(&mut self.clone());
            }
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
        }

        let (_instance, _user, db) = test_session_db().await;
        assert_eq!(
            serde_json::to_value(read_meta_from_db(&db).await).unwrap(),
            serde_json::to_value(SessionMeta::default()).unwrap()
        );
        let txn = db.new_transaction().await.unwrap();
        let store = txn.get_store::<DocStore>(META_STORE).await.unwrap();
        for key in [
            "agents",
            "agent_models",
            "capabilities",
            "burst_budget_override",
            "bridge_ambient_v1",
        ] {
            store.set_string(key, "not-json").await.unwrap();
        }
        store.set_string("model", "keep-good-fields").await.unwrap();
        store.set("name", 42).await.unwrap();
        txn.commit().await.unwrap();
        let warnings = Warnings::default();
        let meta = read_meta_from_db(&db)
            .with_subscriber(warnings.clone())
            .await;
        let expected = SessionMeta {
            model: Some("keep-good-fields".into()),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(meta).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
        let messages = warnings.0.lock().unwrap();
        for field in ["agents list", "agent_models map", "capabilities"] {
            assert!(
                messages.iter().any(|message| message
                    .contains(&format!("Malformed {field} in SessionMeta, ignoring:"))),
                "missing warning for {field}: {messages:?}"
            );
        }
    }

    #[tokio::test]
    async fn lenient_meta_preserves_ambient_key_precedence() {
        use eidetica::crdt::doc::Value;

        let (_instance, _user, db) = test_session_db().await;
        let legacy = AmbientParticipation {
            transport: "matrix".into(),
            login_id: "@bot:example".into(),
            channel: "!legacy:example".into(),
            generation: "legacy-generation".into(),
        };
        let current = AmbientParticipation::new_for("discord", "bot", "channel");
        for (primary, expected) in [
            (None, Some(legacy.clone())),
            (Some(Value::from(42)), Some(legacy.clone())),
            (Some(Value::from("not-json")), None),
            (
                Some(Value::from(serde_json::to_string(&current).unwrap())),
                Some(current),
            ),
        ] {
            let txn = db.new_transaction().await.unwrap();
            let store = txn.get_store::<DocStore>(META_STORE).await.unwrap();
            store
                .set_string(
                    "matrix_ambient_v1",
                    r#"{"login_id":"@bot:example","room_id":"!legacy:example","generation":"legacy-generation"}"#,
                )
                .await
                .unwrap();
            if let Some(primary) = primary {
                store.set("bridge_ambient_v1", primary).await.unwrap();
            }
            txn.commit().await.unwrap();
            assert_eq!(read_meta_from_db(&db).await.ambient_participation, expected);
        }
    }

    #[tokio::test]
    async fn fallible_meta_distinguishes_absence_and_rejects_mutation_after_read_failure() {
        let (_instance, _user, db) = test_helpers::test_session_db().await;
        assert!(try_read_meta_from_db(&db).await.unwrap().agents.is_empty());
        update_meta_on_db(&db, |m| m.name = Some("last-good".into()))
            .await
            .unwrap();
        db.with_transaction(|txn| async move {
            txn.get_store::<DocStore>(META_STORE)
                .await?
                .set_string("agents", "not-json")
                .await
        })
        .await
        .unwrap();
        let before = db.snapshot().await.unwrap();
        assert!(try_read_meta_from_db(&db).await.is_err());
        assert!(
            update_meta_on_db(&db, |m| m.model = Some("should-not-write".into()))
                .await
                .is_err()
        );
        assert_eq!(
            db.snapshot().await.unwrap(),
            before,
            "failed read must not overwrite metadata"
        );
        let txn = db.new_transaction().await.unwrap();
        assert_eq!(
            txn.get_store::<DocStore>(META_STORE)
                .await
                .unwrap()
                .get_string("name")
                .await
                .unwrap(),
            "last-good"
        );
    }

    #[tokio::test]
    async fn client_activity_tracks_claim_heartbeat_completion_and_orphan_expiry() {
        let (_instance, _user, db) = test_session_db().await;
        let mut session = Session::new(ConversationId(db.root_id().to_string()), db).await;
        assert!(
            Session::active_turn_attempts(session.database())
                .await
                .unwrap()
                .is_empty()
        );
        let attempt = session
            .start_turn_attempt(TurnRequestId::parse("request"))
            .await
            .unwrap();
        assert_eq!(
            Session::active_turn_attempts(session.database())
                .await
                .unwrap(),
            vec![attempt.attempt_id.clone()]
        );
        Session::renew_turn_activity(session.database(), &attempt.attempt_id)
            .await
            .unwrap();
        assert_eq!(
            Session::active_turn_attempts(session.database())
                .await
                .unwrap(),
            vec![attempt.attempt_id.clone()]
        );
        session.complete_turn_attempt(&attempt, None).await.unwrap();
        assert!(
            Session::active_turn_attempts(session.database())
                .await
                .unwrap()
                .is_empty()
        );

        let now = Utc::now();
        let orphan = TurnAttempt {
            attempt_id: "orphan".into(),
            started_at: now - TURN_ACTIVITY_TIMEOUT,
            ..attempt.clone()
        };
        assert!(visible_attempts(vec![orphan.clone()], &HashMap::new(), now).is_empty());
        let heartbeats = HashMap::from([(orphan.attempt_id.clone(), now)]);
        assert_eq!(
            visible_attempts(vec![orphan.clone()], &heartbeats, now),
            vec!["orphan"]
        );
        let terminal = TurnAttempt {
            status: TurnAttemptStatus::Completed,
            ..orphan.clone()
        };
        assert!(visible_attempts(vec![orphan, terminal], &heartbeats, now).is_empty());
        assert!(
            visible_attempts(
                vec![attempt],
                &HashMap::new(),
                now + chrono::Duration::hours(1)
            )
            .is_empty()
        );
    }

    /// A concurrent write from two peers, resolved by the CRDT — the case the
    /// approval protocol has to survive.
    ///
    /// The daemon expires a request while a bridge is answering it. Neither has
    /// seen the other's write, so the session forks: two entries off one tip,
    /// merged when they meet. The tool already did not run — the daemon told the
    /// runtime `TimedOut` before writing anything — so the merged session has to
    /// say the same, or the record would claim an approval for a call that never
    /// happened.
    ///
    /// Two transactions opened before either commits reproduce that fork exactly,
    /// with no sync involved: both branch from the same tip, and reading after
    /// both commits goes through the same merge a synced split would.
    #[tokio::test]
    async fn a_split_between_a_daemon_expiry_and_a_bridge_approval_fails_closed() {
        use crate::bridge::{ApprovalDecision, approval_decision_entry, resolved_decisions};

        let (_instance, _user, db) = test_session_db().await;
        let request_id = "req-1";

        // Seed the request first. This is what the real sequence looks like —
        // the daemon writes the request, both peers see it, and only then can
        // they diverge answering it. It also gives the `entries` store a shared
        // history: a store first created independently on two branches has no
        // common ancestor to merge against.
        let mut seed = Session::new(ConversationId(db.root_id().to_string()), db.clone()).await;
        seed.add_entry(
            crate::bridge::approval_request_entry(
                "chaz",
                &crate::tool::ToolApprovalInfo {
                    name: "shell".to_string(),
                    arguments_display: "rm -rf /".to_string(),
                    risk_level: crate::tool::RiskLevel::High,
                },
                std::time::Duration::from_secs(300),
            )
            .1,
        )
        .await
        .unwrap();

        // Both peers branch from the same tip: neither transaction can see the
        // other's write, which is what makes this a fork rather than a sequence.
        let daemon_txn = db.new_transaction().await.unwrap();
        let bridge_txn = db.new_transaction().await.unwrap();

        daemon_txn
            .get_store::<Table<SessionEntry>>("entries")
            .await
            .unwrap()
            .insert(approval_decision_entry(
                "system",
                request_id,
                ApprovalDecision::TimedOut,
            ))
            .await
            .unwrap();
        bridge_txn
            .get_store::<Table<SessionEntry>>("entries")
            .await
            .unwrap()
            .insert(approval_decision_entry(
                "@patrick:example",
                request_id,
                ApprovalDecision::Approve,
            ))
            .await
            .unwrap();

        // Bridge commits second, so its approval is the later write. Under a
        // last-write-wins rule this is exactly the entry that would win.
        daemon_txn.commit().await.unwrap();
        bridge_txn.commit().await.unwrap();

        let session = Session::new(ConversationId(db.root_id().to_string()), db.clone()).await;

        // The merge must not drop either row — `Table::insert` mints a fresh
        // UUID key per row and `Doc` merges per key, so both survive. If this
        // ever stops holding, the assertion below could pass vacuously.
        assert_eq!(
            session
                .entries()
                .iter()
                .filter(|e| e.entry_type == EntryType::ApprovalDecision)
                .count(),
            2,
            "both sides of the split must survive the merge"
        );

        assert_eq!(
            resolved_decisions(session.entries()).get(request_id),
            Some(&ApprovalDecision::TimedOut),
            "a split between an expiry and an approval must fail closed"
        );
    }

    fn entry_at(sender: &str, minutes_ago: i64, routing: Option<EntryRouting>) -> SessionEntry {
        SessionEntry {
            sender: sender.to_string(),
            content: "hi".to_string(),
            timestamp: Utc::now() - chrono::Duration::minutes(minutes_ago),
            entry_type: EntryType::Message,
            metadata: None,
            routing,
        }
    }

    /// A failed write must be reported, not logged and forgotten: everything
    /// downstream of an approval request treats "entry landed" as the signal
    /// that a human can see it.
    #[tokio::test]
    async fn add_entry_reports_a_write_that_did_not_land() {
        let (instance, _user, db) = test_session_db().await;
        // Same tree, opened without a signing key: reads work, commits don't.
        let unwritable = Database::open(&instance, db.root_id()).await.unwrap();

        let mut session = Session::new(ConversationId("c1".to_string()), unwritable.clone()).await;
        let err = session
            .add_entry(entry_at("user", 0, None))
            .await
            .expect_err("commit cannot succeed without a signing key");
        assert!(err.to_string().contains("eidetica"), "got: {err}");

        // Neither the in-memory history nor the DB may claim the entry.
        assert!(session.entries().is_empty());
        let reread = Session::new(ConversationId("c1".to_string()), db.clone()).await;
        assert!(reread.entries().is_empty());
    }

    #[tokio::test]
    async fn add_entry_persists_on_the_happy_path() {
        let (_instance, _user, db) = test_session_db().await;
        let mut session = Session::new(ConversationId("c1".to_string()), db.clone()).await;
        session.add_entry(entry_at("user", 0, None)).await.unwrap();
        assert_eq!(session.entries().len(), 1);
        let reread = Session::new(ConversationId("c1".to_string()), db).await;
        assert_eq!(reread.entries().len(), 1);
    }

    #[tokio::test]
    async fn content_recency_store_tracks_content_without_enrolling_legacy_sessions() {
        for new in [false, true] {
            let (_instance, user, db) = test_session_db().await;
            if new {
                Session::initialize_turn_schema(&db).await.unwrap();
            }
            let tips = || user.try_verified_store_tips(db.root_id(), CONTENT_RECENCY_STORE);
            let marker = || async {
                db.new_transaction()
                    .await
                    .unwrap()
                    .get_store::<DocStore>(CONTENT_RECENCY_STORE)
                    .await
                    .unwrap()
                    .get_string(CONTENT_RECENCY_KEY)
                    .await
                    .unwrap()
            };
            let mut session = Session::new(ConversationId("matrix".into()), db.clone()).await;
            assert_eq!(tips().await.unwrap(), None);
            matrix_join::record(&db, "!room", "$join").await.unwrap();
            assert_eq!(tips().await.unwrap(), None);
            let message = entry_at("visitor", 1, None);
            session.add_entry(message.clone()).await.unwrap();
            let after_message = tips().await.unwrap().unwrap();
            assert_eq!(after_message.len(), 1);
            assert!(after_message[0].has_delta);
            assert_eq!(after_message[0].committed_at_ms.is_some(), new);
            let first_marker = marker().await;
            matrix_join::record(&db, "!room", "$rejoin").await.unwrap();
            session
                .add_entry(SessionEntry::new_bridge_event(
                    "bridge",
                    BridgeEventRole::Receipt,
                    "receipt",
                    None,
                ))
                .await
                .unwrap();
            assert_eq!(tips().await.unwrap().unwrap(), after_message);

            // The same body in a fresh row still moves the marker, and the
            // signed tip commits both the transcript and the marker delta.
            session.add_entry(message).await.unwrap();
            let live = tips().await.unwrap().unwrap();
            assert_eq!(live.len(), 1);
            assert_ne!(live[0].id, after_message[0].id);
            assert!(live[0].has_delta);
            assert_eq!(live[0].committed_at_ms.is_some(), new);
            assert!(
                db.get_entry(&live[0].id)
                    .await
                    .unwrap()
                    .data("entries")
                    .is_ok()
            );
            assert_ne!(marker().await, first_marker);
        }
    }

    #[tokio::test]
    async fn content_recency_terminal_and_steering_dont_count_repeated_content() {
        let (_instance, user, db) = test_session_db().await;
        Session::initialize_turn_schema(&db).await.unwrap();
        let tips = || async {
            user.try_verified_store_tips(db.root_id(), CONTENT_RECENCY_STORE)
                .await
                .unwrap()
                .unwrap()
        };
        let mut session = Session::new(ConversationId("chat".into()), db.clone()).await;
        let request = session
            .add_entry(entry_at("visitor", 0, None))
            .await
            .unwrap();
        let after_request = tips().await;
        let attempt = session.start_turn_attempt(request.clone()).await.unwrap();
        assert_eq!(tips().await, after_request);

        let input = steering::JobInputRequest::new(attempt.attempt_id.clone(), "steer".into());
        session.submit_turn_input(input.clone()).await.unwrap();
        let after_input = tips().await;
        assert_ne!(after_input, after_request);
        session.submit_turn_input(input).await.unwrap();
        assert_eq!(tips().await, after_input);

        let response = |sequence, content: Option<&str>| TurnTranscriptRecord {
            request_id: request.clone(),
            attempt_id: attempt.attempt_id.clone(),
            sequence,
            timestamp: attempt.started_at,
            identity: Some(TurnCallIdentity {
                agent: "agent".into(),
                requested_model: "model".into(),
                execution_id: None,
            }),
            message: TurnTranscriptMessage::ModelResponse {
                model_sequence: sequence,
                content: content.map(str::to_owned),
                tool_calls: Vec::new(),
                provider_extra: serde_json::Map::new(),
                metadata: None,
                terminal: true,
            },
        };
        session
            .append_turn_transcript(response(0, None), vec![])
            .await
            .unwrap();
        assert_eq!(tips().await, after_input);
        let terminal = response(1, Some("answer"));
        session
            .append_turn_transcript(terminal.clone(), vec![])
            .await
            .unwrap();
        let after_terminal = tips().await;
        assert_ne!(after_terminal, after_input);
        session
            .complete_turn_attempt_with_transcript(&attempt, None, Some(terminal))
            .await
            .unwrap();
        assert_eq!(tips().await, after_terminal);

        // A completion carrying the first copy of a qualifying record counts
        // even with no final display entry.
        let second_attempt = session.start_turn_attempt(request.clone()).await.unwrap();
        let terminal = TurnTranscriptRecord {
            attempt_id: second_attempt.attempt_id.clone(),
            ..response(0, Some("first saved during completion"))
        };
        session
            .complete_turn_attempt_with_transcript(&second_attempt, None, Some(terminal))
            .await
            .unwrap();
        assert_ne!(tips().await, after_terminal);
    }

    #[tokio::test]
    async fn matrix_join_checkpoint_keeps_the_previous_join_across_restart() {
        let (_instance, user, db) = test_session_db().await;
        let room = "!room";
        let txn = db.new_transaction().await.unwrap();
        let meta = txn.get_store::<DocStore>(META_STORE).await.unwrap();
        meta.set_string("matrix_join:!room", "$legacy")
            .await
            .unwrap();
        txn.commit().await.unwrap();

        let mut session = Session::new(ConversationId("matrix".into()), db.clone()).await;
        session.add_entry(entry_at("user", 1, None)).await.unwrap();
        session.ensure_turn_schema_baseline().await.unwrap();
        let first_join = "$first";
        matrix_join::record(&db, "!new-room", first_join)
            .await
            .unwrap();
        let fresh = user.open_database(db.root_id()).await.unwrap();
        let checkpoint = matrix_join::Checkpoint::read(&fresh, "!new-room")
            .await
            .unwrap();
        assert_eq!(checkpoint.previous_before(first_join), None);
        assert_eq!(checkpoint.previous_before("$future"), Some(first_join));

        matrix_join::record(&db, room, "$join").await.unwrap();
        // The live request and first rejoin descend from the same frontier.
        let live = db.new_transaction().await.unwrap();
        let source = TransportRef {
            transport: "matrix".into(),
            login_id: "fixture".into(),
            channel: room.into(),
            sender: Some("@user:example".into()),
            sender_display: None,
            message_id: Some("$live".into()),
        };
        let live_id = live
            .get_store::<Table<SessionEntry>>("entries")
            .await
            .unwrap()
            .insert(entry_at(
                "user",
                0,
                Some(EntryRouting {
                    source: Some(source.clone()),
                    ..Default::default()
                }),
            ))
            .await
            .unwrap();

        for join in ["$join", "$rejoin"] {
            matrix_join::record(&db, room, join).await.unwrap();
            let checkpoint = matrix_join::Checkpoint::read(&db, room).await.unwrap();
            let previous = if join == "$join" { "$legacy" } else { "$join" };
            assert_eq!(checkpoint.previous_before(join), Some(previous));
            assert_eq!(checkpoint.previous_before("$future"), Some(join));
        }
        assert_eq!(
            db.new_transaction()
                .await
                .unwrap()
                .get_store::<DocStore>(META_STORE)
                .await
                .unwrap()
                .get_string("matrix_join:!room")
                .await
                .unwrap(),
            "$legacy"
        );
        live.commit().await.unwrap();
        assert_eq!(db.snapshot().await.unwrap().tips().len(), 2);
        drop(session);
        let reopened = user.open_database(db.root_id()).await.unwrap();
        let session = Session::try_new(ConversationId("matrix".into()), reopened.clone())
            .await
            .unwrap();
        let before = reopened.snapshot().await.unwrap();
        matrix_join::record(&reopened, room, "$rejoin")
            .await
            .unwrap();
        assert_eq!(reopened.snapshot().await.unwrap(), before);
        assert_eq!(
            matrix_join::Checkpoint::read(&reopened, room)
                .await
                .unwrap()
                .previous_before("$rejoin"),
            Some("$join")
        );
        assert_eq!(session.entries().len(), 2);
        let requests = session
            .turn_requests(|_| false, &HashSet::new())
            .await
            .unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].id, TurnRequestId::parse(live_id));
        assert_eq!(requests[0].state, TurnRequestState::Queued);
        assert_eq!(
            requests[0].entry.routing.as_ref().unwrap().source,
            Some(source)
        );
    }

    #[tokio::test]
    async fn invalid_matrix_join_checkpoint_is_not_treated_as_missing() {
        let (_instance, _user, db) = test_session_db().await;
        assert!(matrix_join::Checkpoint::read(&db, "!room").await.is_ok());
        let txn = db.new_transaction().await.unwrap();
        let meta = txn.get_store::<DocStore>(META_STORE).await.unwrap();
        meta.set("matrix_join:!room", eidetica::crdt::doc::Value::Int(1))
            .await
            .unwrap();
        txn.commit().await.unwrap();
        assert!(matrix_join::record(&db, "!room", "$join").await.is_err());
        assert!(matrix_join::Checkpoint::read(&db, "!room").await.is_err());
    }

    #[tokio::test]
    async fn malformed_matrix_join_window_does_not_fall_back_or_advance() {
        let (_instance, _user, db) = test_session_db().await;
        for malformed in [
            r#"["$join",null]"#,
            r#"{"current":"$join"}"#,
            r#"{"previous":null}"#,
            r#"{"current":"$join","previous":null,"previous":"$old"}"#,
            r#"{"current":"","previous":null}"#,
            r#"{"current":"$join","previous":""}"#,
            r#"{"current":"$join","previous":"$join"}"#,
        ] {
            let txn = db.new_transaction().await.unwrap();
            let meta = txn.get_store::<DocStore>(META_STORE).await.unwrap();
            meta.set_string("matrix_join:!room", "$legacy")
                .await
                .unwrap();
            meta.set_string("matrix_join_window:!room", malformed)
                .await
                .unwrap();
            txn.commit().await.unwrap();
            let before = db.snapshot().await.unwrap();
            let read = matrix_join::Checkpoint::read(&db, "!room").await;
            let record = matrix_join::record(&db, "!room", "$next").await;
            assert_eq!(db.snapshot().await.unwrap(), before, "{malformed}");
            assert!(read.is_err(), "{malformed}");
            assert!(record.is_err(), "{malformed}");
        }
    }

    #[tokio::test]
    async fn distinct_identical_rows_have_distinct_request_ids() {
        let (_instance, _user, db) = test_session_db().await;
        Session::initialize_turn_schema(&db).await.unwrap();
        let entry = entry_at("user", 0, None);
        let txn = db.new_transaction().await.unwrap();
        let store = txn
            .get_store::<Table<SessionEntry>>("entries")
            .await
            .unwrap();
        let first = store.insert(entry.clone()).await.unwrap();
        let second = store.insert(entry).await.unwrap();
        txn.commit().await.unwrap();

        let session = Session::new(ConversationId("c1".into()), db).await;
        let requests = session
            .turn_requests(|_| false, &HashSet::new())
            .await
            .unwrap();
        assert_eq!(requests.len(), 2);
        assert_ne!(requests[0].id, requests[1].id);
        assert_eq!(
            HashSet::from([first, second]),
            requests
                .into_iter()
                .map(|request| request.id.to_string())
                .collect()
        );
    }

    #[tokio::test]
    async fn resident_initial_frontier_does_not_replay_an_agent_mention() {
        let (_instance, _user, db) = test_session_db().await;
        Session::initialize_turn_schema(&db).await.unwrap();
        let mut session = Session::new(ConversationId("room".into()), db.clone()).await;
        session
            .update_meta(|meta| {
                meta.agents.push(AgentRef {
                    db_id: "beta-db".into(),
                    display_name: "beta".into(),
                    home_pubkey: None,
                });
            })
            .await
            .unwrap();
        session
            .add_entry(SessionEntry {
                content: "Would @beta check this?".into(),
                ..entry_at("alpha", 1, None)
            })
            .await
            .unwrap();
        let at = db.snapshot().await.unwrap();
        let is_agent = |name: &str| matches!(name, "alpha" | "beta");
        assert!(
            !Session::resident_work_at(&db, &at, None, None, is_agent)
                .await
                .unwrap()
                .0
        );
        session
            .update_meta(|meta| meta.name = Some("renamed".into()))
            .await
            .unwrap();
        let renamed = db.snapshot().await.unwrap();
        assert_ne!(renamed, at);
        assert!(
            !Session::resident_work_at(&db, &renamed, None, Some(&at), is_agent)
                .await
                .unwrap()
                .0,
            "metadata must not wake an old mention"
        );
        session
            .add_entry(SessionEntry {
                content: "Would @beta check this?".into(),
                ..entry_at("alpha", 0, None)
            })
            .await
            .unwrap();
        session
            .update_meta(|meta| meta.name = Some("updated again".into()))
            .await
            .unwrap();
        let coalesced = db.snapshot().await.unwrap();
        assert!(
            Session::resident_work_at(&db, &coalesced, None, Some(&renamed), is_agent)
                .await
                .unwrap()
                .0,
            "a new mention with identical text must survive a coalesced metadata write"
        );
    }

    #[tokio::test]
    async fn resident_legacy_cutoff_does_not_write_or_absorb_a_later_prompt() {
        let (_instance, _user, db) = test_session_db().await;
        let mut session = Session::new(ConversationId("legacy".into()), db.clone()).await;
        session.add_entry(entry_at("user", 1, None)).await.unwrap();
        session
            .add_entry(entry_at("retired-agent", 2, None))
            .await
            .unwrap();
        let initial = db.snapshot().await.unwrap();

        let (work, cutoff) = Session::resident_work_at(&db, &initial, None, None, |_| false)
            .await
            .unwrap();
        assert!(!work);
        assert_eq!(cutoff.as_ref(), Some(&initial));
        assert_eq!(db.snapshot().await.unwrap(), initial);

        let prompt = session.add_entry(entry_at("user", 3, None)).await.unwrap();
        session
            .add_entry(SessionEntry {
                entry_type: EntryType::Summary,
                ..entry_at("retired-agent", 4, None)
            })
            .await
            .unwrap();
        let changed = db.snapshot().await.unwrap();
        let (work, cutoff) =
            Session::resident_work_at(&db, &changed, cutoff.as_ref(), None, |_| false)
                .await
                .unwrap();
        assert!(work);
        assert_eq!(db.snapshot().await.unwrap(), changed);
        Session::ensure_turn_schema_baseline_from(&db, cutoff.as_ref())
            .await
            .unwrap();
        let requests = session
            .turn_requests(|_| false, &HashSet::new())
            .await
            .unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].id, prompt);
        assert_eq!(requests[0].state, TurnRequestState::Queued);
    }

    #[tokio::test]
    async fn legacy_baseline_excludes_history_but_not_later_rows() {
        let (_instance, _user, db) = test_session_db().await;
        let mut legacy = Session::new(ConversationId("legacy".into()), db.clone()).await;
        legacy
            .add_entry(entry_at("retired-agent", 2, None))
            .await
            .unwrap();
        legacy.add_entry(entry_at("user", 1, None)).await.unwrap();

        legacy.ensure_turn_schema_baseline().await.unwrap();
        assert!(
            legacy
                .turn_requests(|_| false, &HashSet::new())
                .await
                .unwrap()
                .is_empty()
        );

        let new_id = legacy.add_entry(entry_at("user", 0, None)).await.unwrap();
        let requests = legacy
            .turn_requests(|_| false, &HashSet::new())
            .await
            .unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].id, new_id);

        let summary_id = legacy
            .add_entry(SessionEntry {
                entry_type: EntryType::Summary,
                ..entry_at("user", -1, None)
            })
            .await
            .unwrap();
        // Compaction must not resurrect baseline history as queued requests.
        let view = legacy
            .turn_context_view_at(db.snapshot().await.unwrap(), &new_id, |_| false)
            .await
            .unwrap();
        let mut ids = view.groups.iter().map(HistoryGroup::entry_id);
        assert_eq!(
            ids.find(|id| *id == Some(&summary_id)),
            Some(Some(&summary_id))
        );
        assert_eq!(ids.collect::<Vec<_>>(), [Some(&new_id)]);
    }

    #[tokio::test]
    async fn turn_requests_at_pins_entries_baseline_and_attempts() -> anyhow::Result<()> {
        let (_instance, _user, db) = test_session_db().await;
        let mut session = Session::new(ConversationId("pinned-turns".into()), db.clone()).await;
        let history = session.add_entry(entry_at("user", 3, None)).await?;
        session.ensure_turn_schema_baseline().await?;
        let active = session.add_entry(entry_at("user", 2, None)).await?;
        let queued = session.add_entry(entry_at("user", 1, None)).await?;
        let attempt = session.start_turn_attempt(active.clone()).await?;
        let pinned = db.snapshot().await?;

        session.complete_turn_attempt(&attempt, None).await?;
        let later = session.add_entry(entry_at("user", 0, None)).await?;
        let txn = db.new_transaction().await?;
        txn.get_store::<DocStore>(META_STORE)
            .await?
            .set_string(
                TURN_BASELINE_KEY,
                serde_json::to_string(&[history, queued.clone()])?,
            )
            .await?;
        txn.commit().await?;

        let interrupted = TurnRequestState::Interrupted {
            attempt_id: attempt.attempt_id.clone(),
        };
        let completed = TurnRequestState::Completed {
            attempt_id: attempt.attempt_id,
        };
        for (snapshot, expected) in [
            (
                pinned,
                [
                    (active.clone(), interrupted),
                    (queued, TurnRequestState::Queued),
                ],
            ),
            (
                db.snapshot().await?,
                [(active, completed), (later, TurnRequestState::Queued)],
            ),
        ] {
            let requests = session
                .turn_requests_at(snapshot, |_| false, &HashSet::new())
                .await?;
            assert_eq!(
                requests
                    .into_iter()
                    .map(|r| (r.id, r.state))
                    .collect::<Vec<_>>(),
                expected
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn command_requests_at_pins_requests_results_and_attempt_priority() -> anyhow::Result<()>
    {
        let (_instance, _user, db) = test_session_db().await;
        let session = Session::new(ConversationId("pinned-commands".into()), db.clone()).await;
        let source_snapshot = db.snapshot().await?;
        let request = |id, minutes_ago| SessionCommandRequest {
            command_id: TurnRequestId::parse(id),
            sender: "user".into(),
            created_at: Utc::now() - chrono::Duration::minutes(minutes_ago),
            command: SessionCommand::Compact {
                source_snapshot: source_snapshot.clone(),
            },
        };
        let active = request("active", 2);
        let filtered = request("filtered", 1);
        session.submit_command(active.clone()).await?;
        session.submit_command(filtered.clone()).await?;
        let start = |id: &TurnRequestId| session.start_turn_attempt(id.clone());
        let done = start(&active.command_id).await?;
        let live = start(&active.command_id).await?;
        let interrupted = start(&active.command_id).await?;
        let pinned = db.snapshot().await?;

        session
            .complete_command_attempt(
                &done,
                SessionCommandOutcome::Compact {
                    summary: "done".into(),
                },
            )
            .await?;
        let unsupported = start(&filtered.command_id).await?;
        session
            .complete_command_attempt(
                &unsupported,
                serde_json::from_value(serde_json::json!("FutureOutcome"))?,
            )
            .await?;
        let later = request("later", 0);
        session.submit_command(later.clone()).await?;
        let fresh = db.snapshot().await?;

        let live_attempts = HashSet::from([live.attempt_id.clone()]);
        let interrupted = TurnRequestState::Interrupted {
            attempt_id: interrupted.attempt_id,
        };
        let in_flight = TurnRequestState::InFlight {
            attempt_id: live.attempt_id,
        };
        let completed = TurnRequestState::Completed {
            attempt_id: done.attempt_id,
        };
        for (snapshot, live_attempts, state, queued) in [
            (&pinned, &HashSet::new(), interrupted, &filtered),
            (&pinned, &live_attempts, in_flight, &filtered),
            (&fresh, &live_attempts, completed, &later),
        ] {
            let requests = session.command_requests_at(snapshot, live_attempts).await?;
            assert_eq!(
                requests
                    .iter()
                    .map(|r| (&r.request, &r.state))
                    .collect::<Vec<_>>(),
                [(&active, &state), (queued, &TurnRequestState::Queued)]
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn request_snapshots_distinguish_absent_registration_from_wrong_type()
    -> anyhow::Result<()> {
        let (_instance, _user, db) = test_session_db().await;
        let session = Session::new(ConversationId("attempt-registration".into()), db.clone()).await;
        let absent = db.snapshot().await?;
        let txn = db.new_transaction().await?;
        // First registration is incompatible, but only at the later snapshot.
        txn.get_store::<DocStore>(TURN_ATTEMPTS_STORE).await?;
        txn.commit().await?;
        let wrong_type = db.snapshot().await?;
        let live = HashSet::new();

        assert!(
            session
                .turn_requests_at(absent.clone(), |_| false, &live)
                .await?
                .is_empty()
        );
        assert!(
            session
                .command_requests_at(&absent, &live)
                .await?
                .is_empty()
        );
        for error in [
            session
                .turn_requests_at(wrong_type.clone(), |_| false, &live)
                .await
                .unwrap_err(),
            session
                .command_requests_at(&wrong_type, &live)
                .await
                .unwrap_err(),
        ] {
            let eidetica::Error::Store(inner) = error.downcast::<eidetica::Error>()? else {
                panic!("expected a store error");
            };
            assert!(
                matches!(inner.as_ref(), eidetica::store::StoreError::TypeMismatch { store, .. }
                if store == TURN_ATTEMPTS_STORE)
            );
        }
        assert_eq!(db.snapshot().await?, wrong_type);
        Ok(())
    }

    #[tokio::test]
    async fn turn_requests_at_defaults_missing_baseline_but_rejects_malformed_json()
    -> anyhow::Result<()> {
        let (_instance, _user, db) = test_session_db().await;
        let mut session = Session::new(ConversationId("baseline-json".into()), db.clone()).await;
        let id = session.add_entry(entry_at("user", 0, None)).await?;
        let missing = db.snapshot().await?;

        let txn = db.new_transaction().await?;
        txn.get_store::<DocStore>(META_STORE)
            .await?
            .set_string(TURN_BASELINE_KEY, "not-json")
            .await?;
        txn.commit().await?;

        let live = HashSet::new();
        let requests = session.turn_requests_at(missing, |_| false, &live).await?;
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].id, id);
        assert_eq!(requests[0].state, TurnRequestState::Queued);
        let malformed = db.snapshot().await?;
        let error = session
            .turn_requests_at(malformed, |_| false, &live)
            .await
            .unwrap_err();
        assert!(error.is::<serde_json::Error>(), "{error:#}");
        Ok(())
    }

    #[tokio::test]
    async fn attempt_state_uses_causal_generation_not_wall_clock() {
        let request_id = TurnRequestId::parse("request");
        let old = TurnAttempt {
            attempt_id: "old".into(),
            request_id: request_id.clone(),
            started_at: Utc::now() + chrono::Duration::hours(1),
            generation: 1,
            status: TurnAttemptStatus::Started,
            completed_at: None,
        };
        let retry = TurnAttempt {
            attempt_id: "retry".into(),
            request_id: request_id.clone(),
            started_at: old.started_at - chrono::Duration::hours(2),
            generation: 2,
            status: TurnAttemptStatus::Started,
            completed_at: None,
        };
        let live = HashSet::from([retry.attempt_id.clone()]);
        let state = index_attempt_states(
            vec![
                (old.attempt_id.clone(), old),
                (retry.attempt_id.clone(), retry),
            ],
            &live,
        );
        assert_eq!(
            state.get(&request_id),
            Some(&TurnRequestState::InFlight {
                attempt_id: "retry".into()
            })
        );

        let completed = TurnAttempt {
            attempt_id: "done".into(),
            request_id: request_id.clone(),
            started_at: Utc::now() - chrono::Duration::days(1),
            generation: 2,
            status: TurnAttemptStatus::Completed,
            completed_at: Some(Utc::now()),
        };
        let state = index_attempt_states(vec![("done".into(), completed)], &HashSet::new());
        assert!(matches!(
            state.get(&request_id),
            Some(TurnRequestState::Completed { attempt_id }) if attempt_id == "done"
        ));
    }

    fn matrix_source(room: &str) -> EntryRouting {
        EntryRouting {
            source: Some(TransportRef {
                transport: "matrix".to_string(),
                login_id: "@chaz:example.com".to_string(),
                channel: room.to_string(),
                sender: Some("@patrick:example.com".to_string()),
                sender_display: None,
                message_id: None,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn session_origin_reads_start_and_transport_from_entries() {
        let entries = vec![
            entry_at(
                "@patrick:example.com",
                90,
                Some(matrix_source("!room:example.com")),
            ),
            entry_at("chaz", 89, None),
        ];

        let (started_at, source) = session_origin(&entries);
        assert_eq!(started_at, Some(entries[0].timestamp));
        assert_eq!(source.as_deref(), Some("matrix:!room:example.com"));
        // The tag has to be one `BridgeKind::from_source` actually recognizes,
        // or the picker still renders the session as `[other]`.
        assert_eq!(
            BridgeKind::from_source(source.as_deref()),
            BridgeKind::Matrix
        );
    }

    #[test]
    fn session_origin_takes_the_earliest_entry_not_the_first_routed_one() {
        // A local entry can precede the first bridge-routed one; the session
        // still started at the local entry.
        let entries = vec![
            entry_at("chaz", 200, None),
            entry_at(
                "@patrick:example.com",
                100,
                Some(matrix_source("!room:example.com")),
            ),
        ];

        let (started_at, source) = session_origin(&entries);
        assert_eq!(started_at, Some(entries[0].timestamp));
        assert_eq!(source.as_deref(), Some("matrix:!room:example.com"));
    }

    #[test]
    fn session_origin_yields_nothing_without_evidence() {
        assert_eq!(session_origin(&[]), (None, None));

        let local_only = vec![entry_at("chaz", 5, None)];
        let (started_at, source) = session_origin(&local_only);
        assert_eq!(started_at, Some(local_only[0].timestamp));
        assert_eq!(source, None, "a purely local session names no transport");
    }

    #[tokio::test]
    async fn legacy_matrix_participation_never_reactivates_on_upgrade() {
        let (_instance, _user, db) = test_session_db().await;
        bind_transport(&db, "matrix", "@bot:example.com", "!room:example.com")
            .await
            .unwrap();
        let old = MatrixParticipation::new("@bot:example.com", "!room:example.com");
        let txn = db.new_transaction().await.unwrap();
        txn.get_store::<DocStore>(META_STORE)
            .await
            .unwrap()
            .set_string("matrix_participation", serde_json::to_string(&old).unwrap())
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let mut entry = crate::bridge::inbound_user_entry(
            "matrix",
            "@bot:example.com",
            "!room:example.com",
            "@user:example.com",
            None,
            "hi",
            None,
        );
        entry.routing.as_mut().unwrap().ambient_candidate = true;
        assert!(read_meta_from_db(&db).await.ambient_participation.is_none());
        assert!(
            !ambient_participation_for_entry(&db, &entry).await,
            "a formerly enabled session must require explicit new opt-in"
        );
    }

    #[tokio::test]
    async fn matrix_participation_is_persisted_bound_and_fail_closed() {
        let (_instance, _user, db) = test_session_db().await;
        let mut entry = crate::bridge::inbound_user_entry(
            "matrix",
            "@bot:test",
            "!one:test",
            "@human:test",
            None,
            "hi",
            None,
        );
        assert!(read_meta_from_db(&db).await.ambient_participation.is_none());
        bind_transport(&db, "matrix", "@bot:test", "!one:test")
            .await
            .unwrap();
        let policy = MatrixParticipation::new("@bot:test", "!one:test");
        update_meta_on_db(&db, |meta| {
            meta.ambient_participation = Some(policy.clone())
        })
        .await
        .unwrap();
        // An existing addressed message is never retroactively opted in.
        assert!(!ambient_participation_for_entry(&db, &entry).await);
        entry.routing.as_mut().unwrap().ambient_candidate = true;
        assert!(ambient_participation_for_entry(&db, &entry).await);
        let roundtrip: SessionEntry =
            serde_json::from_str(&serde_json::to_string(&entry).unwrap()).unwrap();
        assert!(ambient_participation_for_entry(&db, &roundtrip).await);
        assert_eq!(
            read_meta_from_db(&db).await.ambient_participation,
            Some(policy.clone())
        );
        assert!(ambient_participation_receipt(&db).await.unwrap().is_none());
        acknowledge_ambient_participation(&db, &policy.generation)
            .await
            .unwrap();
        assert_eq!(
            ambient_participation_receipt(&db).await.unwrap(),
            Some(policy.generation.clone())
        );

        // Attaching a second room does not inherit the first room's setting.
        assert!(
            bind_transport(&db, "matrix", "@bot:test", "!two:test")
                .await
                .is_err(),
            "another Matrix room must never silently attach"
        );
        entry
            .routing
            .as_mut()
            .unwrap()
            .source
            .as_mut()
            .unwrap()
            .channel = "!two:test".into();
        assert!(!ambient_participation_for_entry(&db, &entry).await);
        entry
            .routing
            .as_mut()
            .unwrap()
            .source
            .as_mut()
            .unwrap()
            .channel = "!one:test".into();
        unbind_transport(&db, "matrix", "@bot:test", "!one:test")
            .await
            .unwrap();
        assert!(!ambient_participation_for_entry(&db, &entry).await);
        bind_transport(&db, "matrix", "@bot:test", "!one:test")
            .await
            .unwrap();
        entry
            .routing
            .as_mut()
            .unwrap()
            .source
            .as_mut()
            .unwrap()
            .login_id = "@other:test".into();
        assert!(!ambient_participation_for_entry(&db, &entry).await);
        entry
            .routing
            .as_mut()
            .unwrap()
            .source
            .as_mut()
            .unwrap()
            .login_id = "@bot:test".into();
        update_meta_on_db(&db, |meta| meta.ambient_participation = None)
            .await
            .unwrap();
        assert!(!ambient_participation_for_entry(&db, &entry).await);
        assert!(read_meta_from_db(&db).await.ambient_participation.is_none());
        // A receipt from the previous generation cannot confirm a new enable.
        let next = MatrixParticipation::new("@bot:test", "!one:test");
        assert_ne!(
            ambient_participation_receipt(&db).await.unwrap().as_deref(),
            Some(next.generation.as_str())
        );
    }

    #[tokio::test]
    async fn session_meta_agents_round_trip() {
        let (_instance, _user, db) = test_session_db().await;

        let agents = vec![
            AgentRef {
                db_id: "sha256:abc".to_string(),
                display_name: "alpha".to_string(),
                home_pubkey: None,
            },
            AgentRef {
                db_id: "sha256:def".to_string(),
                display_name: "beta".to_string(),
                home_pubkey: None,
            },
        ];

        let expected = agents.clone();
        update_meta_on_db(&db, |m| m.agents = agents).await.unwrap();

        let read_back = read_meta_from_db(&db).await;
        assert_eq!(read_back.agents, expected);
    }

    #[tokio::test]
    async fn session_meta_capabilities_round_trip() {
        let (_instance, _user, db) = test_session_db().await;

        // Default (permissive) capabilities persist nothing and read back default.
        let read_back = read_meta_from_db(&db).await;
        assert_eq!(read_back.capabilities, crate::grants::Grants::default());

        // A session ceiling restricting egress to one domain round-trips intact.
        update_meta_on_db(&db, |m| {
            m.capabilities = crate::grants::Grants {
                network: Some(crate::grants::NetworkGrant {
                    endpoints: crate::grants::Allowlist::Only(vec![
                        crate::grants::EndpointPattern {
                            host: "*.corp.internal".to_string(),
                            path_prefix: None,
                            methods: None,
                        },
                    ]),
                    allow_private: true,
                }),
                ..Default::default()
            };
        })
        .await
        .unwrap();

        let read_back = read_meta_from_db(&db).await;
        let net = read_back.capabilities.network.expect("network ceiling");
        let endpoints = net.endpoints.entries().expect("not permissive");
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].host, "*.corp.internal");
        assert!(net.allow_private);

        // Resetting to default clears the stored field.
        update_meta_on_db(&db, |m| m.capabilities = Default::default())
            .await
            .unwrap();
        let read_back = read_meta_from_db(&db).await;
        assert_eq!(read_back.capabilities, crate::grants::Grants::default());
    }

    #[tokio::test]
    async fn session_meta_empty_agents_clears_field() {
        let (_instance, _user, db) = test_session_db().await;

        // Populate then clear.
        update_meta_on_db(&db, |m| {
            m.agents.push(AgentRef {
                db_id: "sha256:x".to_string(),
                display_name: "alpha".to_string(),
                home_pubkey: None,
            });
        })
        .await
        .unwrap();

        update_meta_on_db(&db, |m| m.agents.clear()).await.unwrap();

        let read_back = read_meta_from_db(&db).await;
        assert!(read_back.agents.is_empty());
    }

    #[tokio::test]
    async fn session_meta_coexists_with_agent_name() {
        let (_instance, _user, db) = test_session_db().await;
        update_meta_on_db(&db, |m| {
            m.agent_name = Some("legacy".to_string());
            m.agents.push(AgentRef {
                db_id: "sha256:a".to_string(),
                display_name: "modern".to_string(),
                home_pubkey: None,
            });
        })
        .await
        .unwrap();

        let meta = read_meta_from_db(&db).await;
        assert_eq!(meta.agent_name.as_deref(), Some("legacy"));
        assert_eq!(meta.agents.len(), 1);
        assert_eq!(meta.agents[0].display_name, "modern");
    }

    #[tokio::test]
    async fn session_meta_agent_models_round_trip() {
        let (_instance, _user, db) = test_session_db().await;

        update_meta_on_db(&db, |m| {
            m.model = Some("anthropic/claude-opus-4.7".to_string());
            m.agent_models
                .insert("researcher".to_string(), "ring-1t".to_string());
            m.agent_models
                .insert("chaz".to_string(), "anthropic/claude-opus-4.7".to_string());
        })
        .await
        .unwrap();

        let meta = read_meta_from_db(&db).await;
        assert_eq!(meta.model.as_deref(), Some("anthropic/claude-opus-4.7"));
        assert_eq!(
            meta.agent_models.get("researcher").map(String::as_str),
            Some("ring-1t")
        );
        assert_eq!(meta.agent_models.len(), 2);
    }

    #[tokio::test]
    async fn session_meta_emptied_agent_models_clears_field() {
        let (_instance, _user, db) = test_session_db().await;

        update_meta_on_db(&db, |m| {
            m.agent_models
                .insert("chaz".to_string(), "opus".to_string());
        })
        .await
        .unwrap();
        update_meta_on_db(&db, |m| m.agent_models.clear())
            .await
            .unwrap();

        let meta = read_meta_from_db(&db).await;
        assert!(meta.agent_models.is_empty());
    }

    #[test]
    fn resolve_model_for_agent_precedence() {
        // Per-agent override beats session pin. Absence falls through to
        // the session pin. Both absent returns None so the runtime can
        // fall back to the agent default and then the backend.
        let mut meta = SessionMeta {
            model: Some("session-pin".to_string()),
            ..Default::default()
        };
        meta.agent_models
            .insert("researcher".to_string(), "ring-1t".to_string());

        assert_eq!(meta.resolve_model_for_agent("researcher"), Some("ring-1t"));
        assert_eq!(meta.resolve_model_for_agent("chaz"), Some("session-pin"));

        meta.model = None;
        assert_eq!(meta.resolve_model_for_agent("chaz"), None);
        assert_eq!(meta.resolve_model_for_agent("researcher"), Some("ring-1t"));
    }

    #[test]
    fn agent_ref_deserializes_legacy_blob_without_home_pubkey() {
        // Pre-home_pubkey JSON shape: agents that were serialized before
        // the field existed must still deserialize with home_pubkey = None
        // (the `#[serde(default)]` attribute).
        let legacy = r#"{"db_id":"sha256:abc","display_name":"alpha"}"#;
        let parsed: AgentRef = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.db_id, "sha256:abc");
        assert_eq!(parsed.display_name, "alpha");
        assert_eq!(parsed.home_pubkey, None);
    }

    #[test]
    fn agent_ref_round_trips_with_home_pubkey_set() {
        let original = AgentRef {
            db_id: "sha256:def".to_string(),
            display_name: "beta".to_string(),
            home_pubkey: Some("ed25519:AbCdEf".to_string()),
        };
        let s = serde_json::to_string(&original).unwrap();
        let parsed: AgentRef = serde_json::from_str(&s).unwrap();
        assert_eq!(parsed, original);
    }

    #[test]
    fn parse_mentions_basic() {
        assert_eq!(
            parse_mentions("hey @alpha can you help @beta?"),
            vec!["alpha", "beta"]
        );
        assert!(parse_mentions("no mentions here").is_empty());
        assert_eq!(parse_mentions("email a@b.com only"), Vec::<String>::new());
        assert_eq!(parse_mentions("@alpha-bot,"), vec!["alpha-bot"]);
    }

    #[test]
    fn trailing_agent_burst_counts_and_resets() {
        use chrono::Utc;

        let agents = ["alpha", "beta"];
        let is_agent = |name: &str| agents.contains(&name);
        let mk = |sender: &str, ty: EntryType| SessionEntry {
            sender: sender.to_string(),
            content: String::new(),
            timestamp: Utc::now(),
            entry_type: ty,
            metadata: None,
            routing: None,
        };

        // Empty / no trailing agent messages.
        assert_eq!(trailing_agent_message_burst(&[], is_agent), 0);
        assert_eq!(
            trailing_agent_message_burst(&[mk("patrick", EntryType::Message)], is_agent),
            0
        );

        // human → alpha → beta → alpha : burst of 3, human resets the run.
        let convo = vec![
            mk("patrick", EntryType::Message),
            mk("alpha", EntryType::Message),
            mk("beta", EntryType::Message),
            mk("alpha", EntryType::Message),
        ];
        assert_eq!(trailing_agent_message_burst(&convo, is_agent), 3);

        // Ack / ToolCall are transparent — don't reset.
        let with_noise = vec![
            mk("alpha", EntryType::Message),
            mk("server", EntryType::Ack),
            mk("alpha", EntryType::ToolCall),
            mk("beta", EntryType::Message),
        ];
        assert_eq!(trailing_agent_message_burst(&with_noise, is_agent), 2);

        // A Directive (scheduler/system) is a burst boundary.
        let after_directive = vec![
            mk("alpha", EntryType::Message),
            mk("scheduler", EntryType::Directive),
            mk("beta", EntryType::Message),
        ];
        assert_eq!(trailing_agent_message_burst(&after_directive, is_agent), 1);

        // Trailing human message → burst is 0 (handled via the human path).
        let human_last = vec![
            mk("alpha", EntryType::Message),
            mk("patrick", EntryType::Message),
        ];
        assert_eq!(trailing_agent_message_burst(&human_last, is_agent), 0);
    }

    /// Entries persisted before the `routing` field existed have no
    /// `routing` key in their stored JSON. They must still deserialize
    /// (to `routing: None`) so the schema change is backward-compatible
    /// with already-synced session DBs.
    #[test]
    fn legacy_entry_without_routing_deserializes_to_none() {
        let legacy = r#"{
            "sender": "patrick",
            "content": "hi",
            "timestamp": "2026-06-08T00:00:00Z",
            "entry_type": "Message"
        }"#;
        let entry: SessionEntry = serde_json::from_str(legacy).unwrap();
        assert!(entry.routing.is_none());
        assert_eq!(entry.sender, "patrick");
    }

    /// A local entry (no routing) serializes without a `routing` key —
    /// `skip_serializing_if` keeps the common case from bloating, and the
    /// absence is what the legacy-read test above relies on.
    #[test]
    fn entry_without_routing_omits_the_field() {
        let entry = SessionEntry {
            sender: "patrick".to_string(),
            content: "hi".to_string(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert!(!json.contains("routing"), "got: {json}");
    }

    /// An inbound transport entry round-trips its `source` provenance,
    /// including the `login_id` that distinguishes shared from dedicated
    /// logins on the same transport.
    #[test]
    fn entry_with_source_round_trips() {
        let entry = SessionEntry {
            sender: "@alice:example.com".to_string(),
            content: "hi".to_string(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: Some(EntryRouting {
                source: Some(TransportRef {
                    transport: "matrix".to_string(),
                    login_id: "@bot:example.com".to_string(),
                    channel: "!room:example.com".to_string(),
                    sender: Some("@alice:example.com".to_string()),
                    sender_display: None,
                    message_id: Some("$evt".to_string()),
                }),
                ..Default::default()
            }),
        };
        let json = serde_json::to_string(&entry).unwrap();
        let back: SessionEntry = serde_json::from_str(&json).unwrap();
        let src = back.routing.unwrap().source.unwrap();
        assert_eq!(src.transport, "matrix");
        assert_eq!(src.login_id, "@bot:example.com");
        assert_eq!(src.channel, "!room:example.com");
        assert_eq!(src.message_id.as_deref(), Some("$evt"));
    }
    #[tokio::test]
    async fn matrix_reply_completion_atomically_commits_final_and_outbox() {
        let (_instance, _user, db) = test_session_db().await;
        let mut session = Session::new(ConversationId(db.root_id().to_string()), db.clone()).await;
        let request = session
            .add_entry(SessionEntry {
                sender: "@human:example".into(),
                content: "question".into(),
                timestamp: Utc::now(),
                entry_type: EntryType::Message,
                metadata: None,
                routing: None,
            })
            .await
            .unwrap();
        let attempt = session.start_turn_attempt(request).await.unwrap();
        let outbound = SessionEntry {
            sender: "agent".into(),
            content: "answer".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::MatrixSend,
            metadata: None,
            routing: Some(EntryRouting {
                destinations: vec![TransportRef {
                    transport: "matrix".into(),
                    login_id: "@bot:example".into(),
                    channel: "!room:example".into(),
                    sender: None,
                    sender_display: None,
                    message_id: Some("outbound-id".into()),
                }],
                ..Default::default()
            }),
        };
        let final_entry = SessionEntry {
            sender: "agent".into(),
            content: "answer".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: Some(EntryRouting {
                outbound_id: Some("outbound-id".into()),
                ..Default::default()
            }),
        };
        assert!(
            session
                .complete_turn_attempt_with_outbound(&attempt, None, Some(outbound.clone()), None)
                .await
                .is_err()
        );
        assert_eq!(session.entries().len(), 1);
        assert!(
            session
                .read_turn_attempts()
                .await
                .unwrap()
                .iter()
                .all(|(_, row)| row.status == TurnAttemptStatus::Started)
        );

        let mut mismatched = final_entry.clone();
        mismatched.content = "different answer".into();
        assert!(
            session
                .complete_turn_attempt_with_outbound(
                    &attempt,
                    Some(mismatched),
                    Some(outbound.clone()),
                    None,
                )
                .await
                .is_err()
        );
        assert_eq!(session.entries().len(), 1);
        session
            .complete_turn_attempt_with_outbound(&attempt, Some(final_entry), Some(outbound), None)
            .await
            .unwrap();
        let reloaded = Session::new(ConversationId(db.root_id().to_string()), db).await;
        assert_eq!(reloaded.entries().len(), 3);
        assert_eq!(
            reloaded
                .entries()
                .iter()
                .filter(|e| e.entry_type == EntryType::Message)
                .count(),
            2
        );
        assert_eq!(
            reloaded
                .entries()
                .iter()
                .filter(|e| e.entry_type == EntryType::MatrixSend)
                .count(),
            1
        );
        assert!(
            reloaded
                .read_turn_attempts()
                .await
                .unwrap()
                .iter()
                .any(|(_, row)| row.status == TurnAttemptStatus::Completed)
        );
    }
}
