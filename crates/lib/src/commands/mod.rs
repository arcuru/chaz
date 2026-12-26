//! Transport-neutral session command dispatch.
//!
//! Bridges (Matrix, TUI, future HTTP/etc.) parse their own syntax into a
//! `Command`, call `dispatch`, and render the `CommandOutcome` to their
//! transport. All the session/registry/scheduler/backend mutation logic
//! lives here — bridges are pure adapters.
//!
//! Transport-specific commands (e.g. Matrix room `rename`, TUI `/debug`)
//! stay in the bridge modules — this file is only for the session ops
//! that make sense across transports.
//!
//! Submodules group handlers by family:
//! - `session` — session CRUD, channels, compact/print, schedules, LLM config
//! - `agent`   — Living Agents participation + lifecycle (attach/detach/new/delete/import/share/...)
//!
//! Scheduling used to live here as session "heartbeat rules"; it now
//! lives in [`crate::extensions::schedule`] as agent-owned schedules.
//! There is no detach/delete sweep — a schedule whose owning agent is
//! gone self-skips at fire time.

use crate::backends::BackendManager;
use crate::security::SecretStore;
use crate::server::Server;
use crate::types::ConversationId;

use std::sync::Arc;

mod agent;
#[cfg(test)]
pub(crate) use agent::tests::fixture as command_fixture;
mod extensions;
mod parse;
mod session;
mod sharing;

pub use extensions::{ExtensionsAction, split_ext_scope};
pub use parse::{Parsed, parse};
pub use session::{
    collect_session_infos, load_session_metadata, sort_session_infos, try_load_session_metadata,
};

/// User-visible permission level for co-ownership grants on an Agent DB.
/// Stays separate from eidetica's `Permission` so the CLI grammar is
/// stable if eidetica's type evolves (e.g. more Admin tiers). `Admin`
/// grants `Permission::Admin(1)` — the creator's `Admin(0)` remains
/// exclusive and ungrantable via `/agent invite`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoOwnerPermission {
    Admin,
    Write,
    Read,
}

/// Parse a CLI permission token (admin | write | read). Empty token =>
/// `Admin` (the sensible default for `/agent invite`). Shared by TUI and
/// Matrix parsers so the grammar stays in one place.
/// Scope flag for `/agent rehost` — picks between rewriting the
/// per-session `AgentRef.home_pubkey` (default) and the agent-level
/// `home_pubkey` on the agent DB's meta store (`--agent`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RehostScope {
    Session,
    Agent,
}

pub fn parse_permission_token(tok: &str) -> Option<CoOwnerPermission> {
    match tok.to_ascii_lowercase().as_str() {
        "" | "admin" | "a" => Some(CoOwnerPermission::Admin),
        "write" | "w" => Some(CoOwnerPermission::Write),
        "read" | "r" => Some(CoOwnerPermission::Read),
        _ => None,
    }
}

/// Parsed, transport-neutral command intent.
#[derive(Debug)]
pub enum Command {
    // --- Session management ---
    /// Enumerate all known sessions (TUI opens a picker; Matrix renders text).
    ListSessions,
    /// Create a fresh session and switch to it. `Some(group)` names an
    /// `agent_groups:` entry whose roster auto-attaches instead of
    /// `default_agents`.
    NewSession(Option<String>),
    /// List the named agent groups this peer is configured with.
    ListAgentGroups,
    /// Resolve identifier (name | DB ID) and switch to it.
    SwitchSession(String),
    /// Show info about the current session.
    Info,
    /// Give the current session a human-friendly alias.
    NameSession(String),
    /// Remove the current session's alias.
    ClearSessionName,
    /// Set the current session's browse-only description.
    DescribeSession(String),
    /// Remove the current session's description.
    ClearSessionDescription,
    /// Generate a shareable ticket URL for the current session.
    Share,
    /// Stop sharing the current session — disable sync so the source peer
    /// stops serving it to ticket holders. Does not revoke any keys that
    /// may already be held by other peers.
    SessionUnshare,
    /// Sync a remote session via ticket URL.
    Sync(String),
    /// Summarize and compact the current session's context.
    Compact,
    /// Ask `session_naming` to (re)generate this session's name and
    /// description now, whether or not automatic naming is enabled.
    GenerateSessionMetadata,
    /// Dump the transcript of the current session.
    Print,
    /// Ask the executor to stop the turn running in the current session, by
    /// recording an [`EntryType::Cancel`](crate::session::EntryType::Cancel)
    /// entry. The client captures the active attempt; delayed events never
    /// affect another attempt.
    Stop,
    /// Aggregate LLM usage and cost across all sessions.
    ListCosts,
    /// Show interrupted turns in the current session. These are never replayed
    /// automatically because a model or tool effect may already have happened.
    Interrupted,
    /// Explicitly start a new attempt for an interrupted request.
    RetryInterrupted(String),

    // --- Matrix channel management ---
    /// List Matrix rooms currently attached to the current session.
    ListChannels,

    // --- Agents participating in the current session (Living Agents) ---
    /// Attach an agent (by name or DB ID) to the current session.
    AgentAdd(String),
    /// Detach an agent (by name or DB ID) from the current session.
    AgentRemove(String),
    /// Update an existing Agent config pin in the current session.
    AgentUpdatePin(String),
    /// List agents currently attached to the session.
    AgentsList,
    /// Multi-agent chat-room status: roster, host, burst-budget state.
    AgentRoom,
    /// Designate the "host agent" — answers when no @mention pins a turn.
    /// `Some(ref)` sets it; `None` clears it.
    AgentSetHost(Option<String>),
    /// Set/clear the per-session agent→agent burst budget override.
    /// `Some(n)` sets it (n ≥ 1); `None` clears it.
    AgentSetBurst(Option<usize>),

    // --- Agent lifecycle ---
    /// Create a new Living Agent DB. Optional `overrides` apply to the
    /// `AgentDbConfig` before the DB is written — e.g. `role`, `model`,
    /// `max_spawn_depth`, `tools`.
    AgentNew {
        name: String,
        overrides: Vec<(String, String)>,
    },
    /// Generate a DatabaseTicket URL for an agent DB so another peer can
    /// import it via `/agent import`.
    AgentShare(String),
    /// Request access to an agent DB via eidetica's bootstrap workflow. If
    /// the requester's pubkey is already authorized (preseed via
    /// `/agent invite`) the sync proceeds and the agent is registered
    /// locally. Otherwise a pending bootstrap request is queued for the
    /// owner to handle via `/sharing approve`. Default permission: write.
    AgentImport {
        ticket: String,
        permission: CoOwnerPermission,
    },
    /// List every Living Agent this peer hosts (from the `agents` index).
    AgentHosted,
    /// Unregister a Living Agent locally (index + runtime registry). The
    /// agent DB is preserved for archive — memory and history stay readable.
    AgentDelete(String),
    /// Stop sharing an agent DB — disable sync so this peer stops serving
    /// it. Does not revoke any keys held by peers who already imported it.
    AgentUnshare(String),
    /// Edit a single field on a Living Agent's DB config. Takes effect on
    /// the next message via live hydration — no restart needed.
    AgentSet {
        agent_ref: String,
        field: String,
        value: String,
    },
    /// Validate and replace the editable scope from a managed agent folder.
    AgentReload(Option<String>),
    /// Retry outward projection from accepted DB config (never import files).
    AgentProject(String),
    /// Print this peer's default pubkey so an agent owner can paste it
    /// into `/agent invite` on their peer.
    Pubkey,
    /// Grant a remote peer's pubkey access to an agent DB — admin (default),
    /// write, or read. Owner stays Admin(0); co-owner becomes Admin(1) and
    /// below.
    AgentInvite {
        agent_ref: String,
        pubkey: String,
        permission: CoOwnerPermission,
    },
    /// Revoke a previously-invited pubkey on an agent DB. Historical
    /// entries signed by the key remain verifiable; no new writes.
    AgentRevokePeer {
        agent_ref: String,
        pubkey: String,
    },
    /// Reassign the home peer that runs an agent. Default scope is the
    /// current session (per-session `AgentRef.home_pubkey`); `--agent`
    /// scope is the agent-level `home_pubkey` used for Fresh schedule
    /// fires. `--clear` removes the field (re-introduces the multi-peer
    /// race on the chosen scope).
    AgentRehost {
        agent_ref: String,
        /// Target pubkey; if `None`, defaults to "rehost to me" (this
        /// peer's pubkey on the agent DB).
        pubkey: Option<String>,
        scope: RehostScope,
        clear: bool,
    },
    /// Show the home-peer state for hosted agents — agent-level
    /// `home_pubkey` plus the per-session `home_pubkey` for each session
    /// the agent is attached to. With `None`, walks every locally-hosted
    /// agent.
    AgentHomeStatus(Option<String>),

    // --- Sharing queue ---
    /// List bootstrap requests on this peer's `_sync` DB that are still
    /// pending an admin's approval. Owner-side surface for `/sharing
    /// requests`. The output lists each request with the resource kind
    /// (agent/bank/session) and display name when known.
    SharingRequests,
    /// Approve a queued bootstrap request. Grants the requester's pubkey
    /// the permission they asked for on the target DB. Requires this
    /// peer to hold an Admin key on that DB. After approval, the
    /// requester must re-run their `/agent import` (or `/memory import`,
    /// or `/sync`) to actually pull the entries — eidetica doesn't push.
    SharingApprove(String),
    /// Reject a queued bootstrap request. Marks it Rejected; the
    /// requester's bootstrap retries will keep failing for the lifetime
    /// of the request entry.
    SharingReject(String),
    /// List every database this peer is currently sharing (sync enabled),
    /// grouped by kind (agent / memory bank / session). Shows display
    /// names when available and root IDs for unambiguous identification.
    SharingStatus,

    // --- Extension framework control ---
    /// Built-in `/extensions` command. Controls per-session activation
    /// and settings for the compile-time extensions registered on the
    /// hub. Not an extension command — removing the framework's own
    /// control surface would be a footgun.
    Extensions(ExtensionsAction),

    // --- LLM configuration (per-session) ---
    Model(Option<String>),
    /// Per-agent model override scoped to the current session. `Some(id)`
    /// pins that agent to the given model id; `None` clears the override
    /// so the agent falls back to the session-wide pin / its own default.
    /// `agent` matches `AgentRef.display_name` on the session meta.
    AgentModel {
        agent: String,
        model: Option<String>,
    },
    Role(Option<(String, Option<String>)>),
    SetBackend {
        name: String,
        url: String,
        api_key: String,
    },
    ListBackends,

    Quit,

    /// Slash command registered by a chaz extension (see `crate::extension`).
    /// Bridges produce this variant when a `/foo` doesn't match any
    /// built-in. `dispatch` looks `name` up in `Server::extensions().commands`
    /// and routes there; an unregistered name yields an "Unknown command"
    /// error.
    Extension {
        name: String,
        args: String,
    },
}

/// Built-in slash command names (without leading `/`). Used at hub
/// construction time to reserve names that extensions cannot shadow.
pub const BUILTIN_COMMAND_NAMES: &[&str] = &[
    "quit",
    "exit",
    "q",
    "sessions",
    "s",
    "share",
    "unshare",
    "compact",
    "stop",
    "schedules",
    "info",
    "costs",
    "interrupted",
    "retry",
    "print",
    "backends",
    "new",
    "name",
    "rename",
    "role",
    "model",
    "channels",
    "agents",
    "pubkey",
    "help",
    "?",
    "agent",
    "extensions",
    "sharing",
    "sync",
    "use",
    "switch",
];

/// Metadata about a session, used to render a picker or command listing.
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub session_db_id: String,
    pub agent_name: Option<String>,
    pub name: Option<String>,
    /// Browse-only description from session metadata; `None` until loaded.
    pub description: Option<String>,
    /// Normalized bridge-of-origin from the session catalog.
    pub bridge: crate::session::BridgeKind,
    /// Catalog creation timestamp. `None` for sessions that predate the
    /// catalog (legacy rows in the routing index).
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub status: crate::session::SessionStatus,
    /// `false` while mutable per-session metadata is still loading.
    pub loaded: bool,
}

impl SessionInfo {
    /// A row carrying catalog and peer-local name-index metadata. Agent data
    /// remains unloaded until a frontend asks for that row.
    pub fn placeholder(index: &crate::session::SessionIndex) -> Self {
        SessionInfo {
            session_db_id: index.session_db_id.clone(),
            agent_name: None,
            name: index.name.clone(),
            description: None,
            bridge: index.bridge,
            created_at: index.created_at,
            status: index.status,
            loaded: false,
        }
    }
}

/// Everything a command handler needs. Borrowed from the bridge.
pub struct CommandContext<'a> {
    pub server: &'a Arc<Server>,
    pub secrets: &'a SecretStore,
    pub backend: &'a BackendManager,
    /// The eidetica root ID of the currently active session.
    pub session_db_id: &'a str,
    pub session_db: &'a eidetica::Database,
    pub current_agent: &'a str,
    pub session_name: Option<&'a str>,
}

pub struct SessionSwitch {
    pub session_db_id: String,
    pub conv_id: ConversationId,
    pub db: eidetica::Database,
    pub agent_name: String,
    pub session_name: Option<String>,
}

pub enum CommandOutcome {
    Text(String),
    Error(String),
    SessionsList(Vec<SessionInfo>),
    SessionSwitched(Box<SessionSwitch>),
    Quit,
}

/// Ownership and hosted-index gates shared by every dispatch entry point.
async fn preflight(cmd: &Command, server: &Arc<Server>) -> Option<CommandOutcome> {
    if (service_owner_only(cmd) || extension_service_owner_only(cmd))
        && server.registry().instance().remote_connection().is_some()
    {
        return Some(CommandOutcome::Error(owner_redirect(cmd)));
    }
    let discovery = if matches!(cmd, Command::AgentReload(_) | Command::AgentProject(_)) {
        server.load_hosted_indices().await
    } else if command_needs_complete_hosted_indices(cmd) {
        server.ensure_hosted_indices_complete().await
    } else {
        Ok(())
    };
    if let Err(e) = discovery {
        return Some(CommandOutcome::Error(format!(
            "Failed to load hosted entities: {e}"
        )));
    }
    None
}

/// Whether [`dispatch_without_session`] can handle this command.
pub fn can_dispatch_without_session(cmd: &Command) -> bool {
    matches!(
        cmd,
        Command::NewSession(_)
            | Command::SwitchSession(_)
            | Command::AgentNew { .. }
            | Command::AgentImport { .. }
            | Command::AgentHosted
            | Command::AgentSet { .. }
            | Command::AgentReload(_)
            | Command::AgentProject(_)
    )
}

/// Run a command whose handler needs only the server, for a frontend with no
/// open conversation. Session-scoped commands come back as `Err` unchanged.
pub async fn dispatch_without_session(
    cmd: Command,
    server: &Arc<Server>,
) -> Result<CommandOutcome, Command> {
    if !can_dispatch_without_session(&cmd) {
        return Err(cmd);
    }
    if let Some(outcome) = preflight(&cmd, server).await {
        return Ok(outcome);
    }
    Ok(match cmd {
        Command::NewSession(group) => {
            Box::pin(session::new_session(group.as_deref(), server)).await
        }
        Command::SwitchSession(id) => Box::pin(session::switch_session(&id, server)).await,
        Command::AgentSet {
            agent_ref,
            field,
            value,
        } => Box::pin(agent::agent_set(&agent_ref, &field, &value, server)).await,
        Command::AgentReload(agent_ref) => {
            Box::pin(agent::agent_reload(agent_ref.as_deref(), server)).await
        }
        Command::AgentProject(agent_ref) => {
            Box::pin(agent::agent_project(&agent_ref, server)).await
        }
        Command::AgentNew { name, overrides } => {
            Box::pin(agent::agent_new(&name, &overrides, server)).await
        }
        Command::AgentImport { ticket, permission } => {
            Box::pin(agent::agent_import(&ticket, permission, server)).await
        }
        Command::AgentHosted => Box::pin(agent::agent_hosted(server)).await,
        _ => unreachable!("filtered above"),
    })
}

pub async fn dispatch(cmd: Command, ctx: &CommandContext<'_>) -> CommandOutcome {
    if let Some(outcome) = preflight(&cmd, ctx.server).await {
        return outcome;
    }
    // Keep command futures boxed: their combined unoptimized poll temporaries
    // otherwise overflow a default worker stack when nested in bridge sync.
    match cmd {
        Command::ListSessions => Box::pin(session::list_sessions(ctx)).await,
        Command::NewSession(group) => {
            Box::pin(session::new_session(group.as_deref(), ctx.server)).await
        }
        Command::ListAgentGroups => Box::pin(session::list_agent_groups(ctx)).await,
        Command::SwitchSession(id) => Box::pin(session::switch_session(&id, ctx.server)).await,
        Command::Info => Box::pin(session::info(ctx)).await,
        Command::ListCosts => Box::pin(session::list_costs(ctx)).await,
        Command::Interrupted => Box::pin(session::interrupted(ctx)).await,
        Command::RetryInterrupted(request) => {
            Box::pin(session::retry_interrupted(&request, ctx)).await
        }
        Command::NameSession(name) => Box::pin(session::name_session(&name, ctx)).await,
        Command::ClearSessionName => Box::pin(session::clear_session_name(ctx)).await,
        Command::DescribeSession(text) => {
            Box::pin(session::set_description(Some(&text), ctx)).await
        }
        Command::ClearSessionDescription => Box::pin(session::set_description(None, ctx)).await,
        Command::Share => Box::pin(session::share(ctx)).await,
        Command::SessionUnshare => Box::pin(session::unshare(ctx)).await,
        Command::Sync(ticket) => Box::pin(session::sync_ticket(&ticket, ctx)).await,
        Command::Compact => Box::pin(session::compact(ctx)).await,
        Command::GenerateSessionMetadata => Box::pin(session::generate_metadata(ctx)).await,
        Command::Print => Box::pin(session::print_transcript(ctx)).await,
        Command::Stop => Box::pin(session::stop(ctx)).await,
        Command::ListChannels => Box::pin(session::list_channels(ctx)).await,
        Command::AgentAdd(r) => Box::pin(agent::agent_add(&r, ctx)).await,
        Command::AgentRemove(r) => Box::pin(agent::agent_remove(&r, ctx)).await,
        Command::AgentUpdatePin(r) => Box::pin(agent::agent_update_pin(&r, ctx)).await,
        Command::AgentsList => Box::pin(agent::agents_list(ctx)).await,
        Command::AgentRoom => Box::pin(agent::agent_room(ctx)).await,
        Command::AgentSetHost(arg) => Box::pin(agent::agent_set_host(arg.as_deref(), ctx)).await,
        Command::AgentSetBurst(n) => Box::pin(agent::agent_set_burst(n, ctx)).await,
        Command::AgentNew { name, overrides } => {
            Box::pin(agent::agent_new(&name, &overrides, ctx.server)).await
        }
        Command::AgentShare(r) => Box::pin(agent::agent_share(&r, ctx)).await,
        Command::AgentUnshare(r) => Box::pin(agent::agent_unshare(&r, ctx)).await,
        Command::AgentImport { ticket, permission } => {
            Box::pin(agent::agent_import(&ticket, permission, ctx.server)).await
        }
        Command::AgentHosted => Box::pin(agent::agent_hosted(ctx.server)).await,
        Command::AgentDelete(r) => Box::pin(agent::agent_delete(&r, ctx)).await,
        Command::AgentSet {
            agent_ref,
            field,
            value,
        } => Box::pin(agent::agent_set(&agent_ref, &field, &value, ctx.server)).await,
        Command::AgentReload(agent_ref) => {
            Box::pin(agent::agent_reload(agent_ref.as_deref(), ctx.server)).await
        }
        Command::AgentProject(agent_ref) => {
            Box::pin(agent::agent_project(&agent_ref, ctx.server)).await
        }
        Command::Pubkey => Box::pin(agent::pubkey(ctx)).await,
        Command::AgentInvite {
            agent_ref,
            pubkey,
            permission,
        } => Box::pin(agent::agent_invite(&agent_ref, &pubkey, permission, ctx)).await,
        Command::AgentRevokePeer { agent_ref, pubkey } => {
            Box::pin(agent::agent_revoke_peer(&agent_ref, &pubkey, ctx)).await
        }
        Command::AgentRehost {
            agent_ref,
            pubkey,
            scope,
            clear,
        } => {
            Box::pin(agent::agent_rehost(
                &agent_ref,
                pubkey.as_deref(),
                scope,
                clear,
                ctx,
            ))
            .await
        }
        Command::AgentHomeStatus(r) => Box::pin(agent::agent_home_status(r.as_deref(), ctx)).await,
        Command::SharingRequests => Box::pin(sharing::sharing_requests(ctx)).await,
        Command::SharingApprove(id) => Box::pin(sharing::sharing_approve(&id, ctx)).await,
        Command::SharingReject(id) => Box::pin(sharing::sharing_reject(&id, ctx)).await,
        Command::SharingStatus => Box::pin(sharing::sharing_status(ctx)).await,
        Command::Extensions(action) => Box::pin(extensions::dispatch(action, ctx)).await,
        Command::Model(arg) => Box::pin(session::model(arg, ctx)).await,
        Command::AgentModel { agent, model } => {
            Box::pin(session::agent_model(&agent, model, ctx)).await
        }
        Command::Role(arg) => Box::pin(session::role(arg, ctx)).await,
        Command::SetBackend { name, url, api_key } => {
            Box::pin(session::set_backend(&name, &url, &api_key, ctx)).await
        }
        Command::ListBackends => Box::pin(session::list_backends(ctx)).await,
        Command::Quit => CommandOutcome::Quit,
        Command::Extension { name, args } => Box::pin(dispatch_extension(&name, &args, ctx)).await,
    }
}

fn command_needs_complete_hosted_indices(command: &Command) -> bool {
    match command {
        Command::AgentHosted
        | Command::AgentUpdatePin(_)
        | Command::AgentHomeStatus(None)
        | Command::SharingRequests
        | Command::SharingStatus => true,
        Command::Extension { name, .. } => matches!(name.as_str(), "memory" | "skills"),
        _ => false,
    }
}

/// Commands whose result is independent of the current session. Frontends may
/// dispatch these before resolving a session, avoiding an otherwise unused
/// create/attach cycle.
pub fn is_session_independent(command: &Command) -> bool {
    matches!(command, Command::ListSessions | Command::Quit)
}

fn service_owner_only(command: &Command) -> bool {
    matches!(
        command,
        Command::Share
            | Command::Sync(_)
            | Command::AgentShare(_)
            | Command::AgentImport { .. }
            | Command::SharingRequests
            | Command::SharingApprove(_)
            | Command::SharingReject(_)
            | Command::SharingStatus
    )
}

fn extension_service_owner_only(command: &Command) -> bool {
    let Command::Extension { name, args } = command else {
        return false;
    };
    if !matches!(name.as_str(), "memory" | "skills") {
        return false;
    }
    let mut words = args.split_whitespace();
    match words.next() {
        Some("share" | "import") => true,
        Some("attach") => words
            .next()
            .is_some_and(|arg| arg.parse::<eidetica::sync::DatabaseTicket>().is_ok()),
        _ => false,
    }
}

fn owner_redirect(command: &Command) -> String {
    let action = match command {
        Command::Share => "create the session ticket",
        Command::Sync(_) => "bootstrap the session ticket",
        Command::AgentShare(_) => "create the agent ticket",
        Command::AgentImport { .. } => "bootstrap the agent ticket",
        Command::SharingRequests => "inspect bootstrap requests",
        Command::SharingApprove(_) => "approve the bootstrap request",
        Command::SharingReject(_) => "reject the bootstrap request",
        Command::SharingStatus => "inspect daemon sync state",
        Command::Extension { name, args } => match args.split_whitespace().next() {
            Some("share") => {
                return format!(
                    "This command controls daemon-owned Eidetica sync. Run it on the Eidetica owner to create the {name} bank ticket; this service client made no changes."
                );
            }
            Some("import" | "attach") => {
                return format!(
                    "This command controls daemon-owned Eidetica sync. Run it on the Eidetica owner to bootstrap the {name} bank ticket; this service client made no changes."
                );
            }
            _ => unreachable!("redirect called for service-capable extension command"),
        },
        _ => unreachable!("redirect called for service-capable command"),
    };
    format!(
        "This command controls daemon-owned Eidetica sync. Run it on the Eidetica owner to {action}; this service client made no changes."
    )
}

async fn dispatch_extension(name: &str, args: &str, ctx: &CommandContext<'_>) -> CommandOutcome {
    use crate::extension::{ExtensionCommandOutcome, HookContext};
    use crate::session::Session;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    let hub = ctx.server.extensions();
    if !hub.has_command(name) {
        return CommandOutcome::Error(format!(
            "Unknown command: /{name}. Type /help for available commands."
        ));
    }

    let active_extensions = ctx.server.active_extensions_for(ctx.session_db_id).await;

    // Surface a clearer error when the command exists but its owner
    // extension is inactive on this session — otherwise the dispatch
    // would just return None and the user sees a misleading "unknown
    // command" message.
    if let Some(owner) = hub.command_owner(name)
        && !active_extensions.contains(owner)
    {
        return CommandOutcome::Error(format!(
            "/{name} is provided by the '{owner}' extension, which is not \
             active on this session. Use `/extensions add {owner}` to enable it."
        ));
    }

    let conv_id = crate::types::ConversationId(ctx.session_db_id.to_string());
    let session = match Session::try_new(conv_id, ctx.session_db.clone()).await {
        Ok(session) => session,
        Err(e) => return CommandOutcome::Error(format!("Failed to read session: {e}")),
    };
    let hook_ctx = HookContext {
        agent_name: ctx.current_agent.to_string(),
        model: None,
        call_depth: 0,
        session: Arc::new(Mutex::new(session)),
        active_extensions,
        routine_engine: ctx.server.routine_engine().cloned(),
    };

    match hub.try_dispatch_command(name, args, &hook_ctx).await {
        Some(ExtensionCommandOutcome::Text(s)) => CommandOutcome::Text(s),
        Some(ExtensionCommandOutcome::Error(s)) => CommandOutcome::Error(s),
        None => CommandOutcome::Error(format!("Unknown command: /{name}")),
    }
}

#[cfg(test)]
mod capability_tests {
    use super::*;

    #[test]
    fn service_owner_commands_are_classified_before_dispatch() {
        for command in [
            Command::Share,
            Command::Sync("ticket".into()),
            Command::AgentShare("chaz".into()),
            Command::AgentImport {
                ticket: "ticket".into(),
                permission: CoOwnerPermission::Write,
            },
            Command::SharingRequests,
            Command::SharingApprove("request".into()),
            Command::SharingReject("request".into()),
            Command::SharingStatus,
        ] {
            assert!(service_owner_only(&command));
            let message = owner_redirect(&command);
            assert!(message.contains("Eidetica owner"));
            assert!(message.contains("made no changes"));
        }
        assert!(!service_owner_only(&Command::ListSessions));
        assert!(!service_owner_only(&Command::SessionUnshare));
        assert!(!service_owner_only(&Command::AgentUnshare("chaz".into())));
        assert!(!service_owner_only(&Command::AgentInvite {
            agent_ref: "chaz".into(),
            pubkey: "key".into(),
            permission: CoOwnerPermission::Write,
        }));
    }

    #[test]
    fn bank_commands_distinguish_preferences_from_owner_operations() {
        let ticket = eidetica::sync::DatabaseTicket::new(eidetica::entry::ID::from_bytes(
            b"bank-classification",
        ));
        for name in ["memory", "skills"] {
            for (args, owner_only) in [
                ("share bank".to_string(), true),
                ("import not-a-ticket".to_string(), true),
                (format!("attach {ticket}"), true),
                ("unshare bank".to_string(), false),
                ("  unshare   bank  ".to_string(), false),
                ("unshare".to_string(), false),
                ("attach existing-bank".to_string(), false),
                ("list".to_string(), false),
                (String::new(), false),
            ] {
                let command = Command::Extension {
                    name: name.into(),
                    args,
                };
                assert_eq!(
                    extension_service_owner_only(&command),
                    owner_only,
                    "{command:?}"
                );
                if owner_only {
                    let message = owner_redirect(&command);
                    assert!(message.contains("Eidetica owner"));
                    assert!(message.contains("made no changes"));
                }
            }
        }
    }
}
