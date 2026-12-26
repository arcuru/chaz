#[cfg(test)]
mod attachment_tests;
mod bootstrap;
mod clear;
pub(crate) mod client;
mod commands;
mod feedback;
mod history;
mod room_info;
mod threads;
mod typing;
mod workspace;

use futures::FutureExt;

use chaz_core::bridge::delivery::{DeliveryBinding, DeliveryReconciler, DeliveryStore};
#[cfg(unix)]
use chaz_core::bridge::matrix_image::{ImageHandoff, ImageRoute};
use chaz_core::bridge::outbound::{
    chunk_message_bytes, is_transient_outbound_status, retry_outbound_chunk,
};
use chaz_core::bridge::{ApprovalDecision, Bridge};
use chaz_core::bridge_db::BridgeDb;
use chaz_core::commands::{
    self as shared_commands, Command, CommandContext, CommandOutcome, Parsed,
};
use chaz_core::config::Config;
use chaz_core::hosted_index::DbEntry;
use chaz_core::security::SecretStore;
use chaz_core::server::Server;
use chaz_core::session::{
    MatrixParticipation, Session, ambient_participation_receipt, read_meta_from_db,
    transport_bindings, update_meta_on_db,
};

use crate::credentials::MatrixCredentials;

use matrix_sdk::ruma::api::client::typing::create_typing_event::v3::{
    Request as TypingRequest, Typing, TypingInfo,
};
use matrix_sdk::ruma::events::reaction::OriginalSyncReactionEvent;
use matrix_sdk::ruma::events::reaction::RedactedSyncReactionEvent;
use matrix_sdk::ruma::events::room::encrypted::{
    EncryptedEventScheme, OriginalSyncRoomEncryptedEvent,
};
use matrix_sdk::ruma::events::room::member::MembershipState;
use matrix_sdk::ruma::events::room::member::OriginalSyncRoomMemberEvent;
use matrix_sdk::ruma::events::room::message::{
    MessageType, OriginalSyncRoomMessageEvent, RedactedSyncRoomMessageEvent, Relation,
    RoomMessageEventContent,
};
use matrix_sdk::ruma::events::room::redaction::SyncRoomRedactionEvent;
use matrix_sdk::ruma::{OwnedEventId, OwnedTransactionId};
use matrix_sdk::{Room, RoomState};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinSet;
use tracing::{debug, error, info, warn};

use bootstrap::{JoinHistory, STARTUP_GRACE, StartupRooms};
use client::is_allowed;
pub(crate) use client::{Login, MatrixClient};
use commands::{get_backend, rate_limit};
use threads::{
    RoomMode, RoomTarget, continued_thread_root, opened_thread_root, parse_thread_channel,
    read_room_mode, thread_channel, write_room_mode,
};

pub struct MatrixBridge {
    /// The resolved Matrix credentials this bridge signs in as: homeserver,
    /// username, password, plus the per-login allow_list / room_size_limit
    /// filters. Read out of the bridge's own `BridgeDb` (opaque to chaz-core)
    /// before this bridge is built. One bridge runs per login.
    creds: MatrixCredentials,
    /// Resolved on-disk state directory for this login's matrix client
    /// (sync token, session): the per-login directory under
    /// `{base}/matrix/` that [`crate::login_state`] resolved for this login,
    /// so logins never collide on disk.
    state_dir: Option<String>,
    /// Broader bot configuration (backends, limits) shared across all logins.
    /// The matrix *identity* comes from `creds`, not here.
    config: Config,
    secrets: SecretStore,
    /// Stable id of the login this bridge runs (`login.login_id`).
    /// Stamped into every inbound entry's `TransportRef::login_id`, used as the
    /// `login_id` dimension of every channel binding, and as this bridge's
    /// label in the agent's session registry (`exposed_on`). Since a login
    /// belongs to one agent, it doubles as that agent's transport identity.
    login_id: String,
    /// The agent that owns this login. The bridge attaches it to each of this
    /// login's sessions as the host (so the daemon's resolver routes to it),
    /// but never runs it — the daemon does. Resolved to a [`DbEntry`] against
    /// the (ticket-synced) agent index at message time.
    owning_agent: String,
    /// This bridge's own settings DB. Durable operator state that is neither a
    /// credential nor part of any session's LLM context lives here — currently
    /// the per-`(login, room)` [`RoomMode`].
    bridge_db: BridgeDb,
    history: Option<Arc<history::on_demand::Service>>,
    /// Cooperative shutdown signal. When the parent (typically `main` after
    /// the TUI exits) calls `notify_waiters`, the sync loop returns `Ok(())`
    /// instead of looping on the client sync.
    shutdown: Arc<Notify>,
}

impl MatrixBridge {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        creds: MatrixCredentials,
        login_id: String,
        owning_agent: String,
        state_dir: Option<String>,
        config: Config,
        secrets: SecretStore,
        bridge_db: BridgeDb,
        shutdown: Arc<Notify>,
    ) -> anyhow::Result<Self> {
        if creds.homeserver_url.is_empty() {
            anyhow::bail!("homeserver_url is required for Matrix bridge");
        }
        if creds.username.is_empty() {
            anyhow::bail!("username is required for Matrix bridge");
        }
        Ok(Self {
            creds,
            state_dir,
            config,
            secrets,
            login_id,
            owning_agent,
            bridge_db,
            history: None,
            shutdown,
        })
    }

    pub fn with_history(
        mut self,
        endpoint: chaz_core::session::fixed_call::FixedCall,
        journal: std::path::PathBuf,
    ) -> anyhow::Result<Self> {
        self.history = Some(Arc::new(history::on_demand::Service::new(
            endpoint,
            journal,
            &self.login_id,
        )?));
        Ok(self)
    }
}

/// Resolve this login's owning agent to a [`DbEntry`] against the peer's agent
/// index. Missing or ambiguous ownership cannot authorize room provisioning.
fn owning_agent_entry(server: &Server, owning_agent: &str) -> Option<DbEntry> {
    match server.agent_index().find_unique_by_name(owning_agent) {
        Ok(entry) => entry,
        Err(error) => {
            error!(agent = owning_agent, "Cannot route Matrix login: {error}");
            None
        }
    }
}

/// Whether `root` names a Matrix thread this bridge already manages a session
/// for — i.e. one that has a durable `(login, room, root event)` binding.
///
/// The durable binding, not in-process bookkeeping, is the source of truth: a
/// thread opened before a restart is still managed after it, and a thread in a
/// room whose mode has since been set back to `normal` stays reachable instead
/// of being stranded.
async fn is_managed_thread(
    server: &Arc<Server>,
    owning_agent: &str,
    login_id: &str,
    room: &Room,
    root: &matrix_sdk::ruma::EventId,
) -> anyhow::Result<bool> {
    let agent_entry = owning_agent_entry(server, owning_agent)
        .ok_or_else(|| anyhow::anyhow!("owning agent is not hosted yet"))?;
    let channel = thread_channel(room.room_id().as_str(), root);
    Ok(server
        .registry()
        .find_channel_session(&agent_entry, login_id, "matrix", login_id, &channel)
        .await?
        .is_some())
}

/// Every outbound effect revalidates the exact room/session identity. The
/// shared gate also drains in-flight delivery/approval posts before detach
/// reports success; old callbacks and posted approvals cannot revive a route.
struct ChannelRoute {
    registry: std::sync::Weak<chaz_core::session::SessionRegistry>,
    agent: DbEntry,
    login_id: String,
    channel: String,
    session_db_id: String,
    active: Mutex<bool>,
    stop: tokio::sync::watch::Sender<bool>,
    feedback: std::sync::Weak<Mutex<feedback::Feedback>>,
    #[cfg(unix)]
    image: Option<(ImageHandoff, ImageRoute)>,
}
impl ChannelRoute {
    async fn guard(&self) -> anyhow::Result<tokio::sync::MutexGuard<'_, bool>> {
        let active = self.active.lock().await;
        anyhow::ensure!(*active, "Matrix route stopped");
        let registry = self
            .registry
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("Matrix registry stopped"))?;
        let found = registry
            .find_channel_session(
                &self.agent,
                &self.login_id,
                "matrix",
                &self.login_id,
                &self.channel,
            )
            .await?;
        anyhow::ensure!(
            found.is_some_and(|(_, db)| db.root_id().to_string() == self.session_db_id),
            "Matrix room binding changed or detached"
        );
        Ok(active)
    }
}

/// Installed routes keyed by `(channel, session_db_id)`.
struct AttachedChannel {
    delivery: Arc<DeliveryReconciler>,
    typing: typing::Watcher,
    approval: ApprovalWatcher,
    route: Arc<ChannelRoute>,
    // Callbacks/retries hold only a weak Room until active sends drain.
    _target: Arc<RoomTarget>,
}
impl AttachedChannel {
    async fn finish(self) {
        // Cancel a pending approval read/post before draining its route gate.
        self.route.stop.send_replace(true);
        self.delivery.shutdown().await;
        *self.route.active.lock().await = false;
        self.approval.finish().await;
        self.typing.finish().await;
    }
}
struct Channels {
    bindings: Mutex<Option<HashMap<(String, String), AttachedChannel>>>,
    stopped: tokio::sync::watch::Receiver<bool>,
    observer_tasks: Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>>,
    feedback: Arc<Mutex<feedback::Feedback>>,
    #[cfg(unix)]
    image_handoff: Option<ImageHandoff>,
}
type AttachedChannels = Arc<Channels>;

/// Also stops observers if the bridge future is cancelled during teardown.
struct ChannelLifetime {
    stop: tokio::sync::watch::Sender<bool>,
    tasks: Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>>,
}
impl Drop for ChannelLifetime {
    fn drop(&mut self) {
        self.stop.send_replace(true);
        // Forced generation teardown cannot await async cleanup. Abort owned
        // observers too, so an old final release cannot race a new lease.
        for task in self.tasks.lock().unwrap().drain(..) {
            task.abort();
        }
    }
}

/// Install durable outbound delivery and the approval watcher for a Matrix
/// delivery target.
///
/// Thin transport adapter over [`chaz_core::bridge::delivery`]: the
/// reconcile rule, persisted progress, retry schedule, and `[guest]`
/// prefixing live in the lib; this only supplies the Matrix `send` closure —
/// render markdown and hand it to the target under the chunk's stable
/// transaction ID, which lets the homeserver collapse a chunk repeated after
/// a lost acknowledgement. This is the bridge's whole outbound path: the
/// executor writes the agent's reply into the session DB, the callback fires
/// here, and the reply lands on the target — the room's main timeline for a
/// room-wide session, or inside its own thread for a thread session.
async fn attach_response_callback(
    session_db: &eidetica::Database,
    target: Arc<RoomTarget>,
    server: &Server,
    login_id: &str,
    owning_agent: String,
    pending: PendingApprovals,
    route: Arc<ChannelRoute>,
) -> anyhow::Result<(Arc<DeliveryReconciler>, ApprovalWatcher)> {
    // Same session DB, two watchers: deliver agent replies, and surface tool
    // approval prompts the daemon proxied here.
    let approval =
        attach_approval_watcher(session_db, (*target).clone(), pending, route.clone()).await?;
    let binding = DeliveryBinding::new(
        "matrix",
        login_id,
        target.channel(),
        session_db.root_id().to_string(),
    );
    let weak_target = Arc::downgrade(&target);
    let delivery = DeliveryReconciler::attach(
        session_db.clone(),
        DeliveryStore::new(server.registry().chaz_peer().clone()),
        binding,
        server.agents_arc(),
        owning_agent,
        |body| chunk_message_bytes(body, MATRIX_MESSAGE_LIMIT),
        move |chunk| {
            let target = weak_target.upgrade();
            let route = route.clone();
            Box::pin(async move {
                let target = target.ok_or_else(|| anyhow::anyhow!("Matrix channel shut down"))?;
                send_response_chunk((*target).clone(), route, chunk).await
            })
        },
    )
    .await?;
    Ok((delivery, approval))
}

async fn send_response_chunk(
    target: RoomTarget,
    route: Arc<ChannelRoute>,
    chunk: chaz_core::bridge::delivery::OutboundChunk,
) -> anyhow::Result<()> {
    if let Some(image) = &chunk.image {
        #[cfg(unix)]
        return send_generated_image(&target, &route, image, &chunk.idempotency_key).await;
        #[cfg(not(unix))]
        return Err(chaz_core::bridge::matrix_image::ImageRefused(
            "Matrix image handoff is unsupported on this host".into(),
        )
        .into());
    }
    info!(channel = %route.channel, body_bytes = chunk.body.len(), "Delivering Matrix response");
    let content = RoomMessageEventContent::text_markdown(&chunk.body);
    let txn_id = OwnedTransactionId::from(chunk.idempotency_key);
    retry_outbound_chunk(
        || {
            let target = target.clone();
            let content = content.clone();
            let txn_id = txn_id.clone();
            let route = route.clone();
            let reply = chunk.matrix_reply.as_ref();
            async move {
                // Re-check on each retry as well as each chunk. A sync or
                // detach during backoff must not send to an obsolete route.
                let _guard = route.guard().await?;
                let cache = route.feedback.upgrade();
                let reserved = if let (Some(cache), Some(reply)) = (&cache, reply)
                    && feedback::plaintext(target.room())
                {
                    cache.lock().await.reserve(reply, &route)
                } else {
                    false
                };
                let id = target
                    .send_with_transaction_id(content, &txn_id)
                    .await
                    .map_err(anyhow::Error::new)?;
                if reserved && let (Some(cache), Some(reply)) = (cache, reply) {
                    let mut cache = cache.lock().await;
                    if feedback::plaintext(target.room()) {
                        cache.acknowledge(reply, &route, id);
                    } else {
                        cache.reset_room(target.room().room_id());
                    }
                }
                Ok(())
            }
        },
        |error: &anyhow::Error| {
            error
                .downcast_ref::<matrix_sdk::Error>()
                .is_some_and(is_transient_matrix_send_error)
        },
    )
    .await
}

#[cfg(unix)]
async fn send_generated_image(
    target: &RoomTarget,
    route: &ChannelRoute,
    reference: &chaz_core::bridge::matrix_image::ImageReference,
    transaction: &str,
) -> anyhow::Result<()> {
    use chaz_core::bridge::matrix_image::ImageRefused;
    use matrix_sdk::ruma::events::room::{
        ImageInfo,
        message::{ImageMessageEventContent, MessageType},
    };

    let refuse = |message: &str| ImageRefused(message.to_owned());
    let (handoff, _) = route
        .image
        .as_ref()
        .filter(|(_, origin)| {
            target.thread_root().is_some()
                && origin.stamp(&reference.origin_event) == reference.route
        })
        .ok_or_else(|| {
            refuse("Matrix image origin is not part of the current live thread binding")
        })?;
    let _guard = route.guard().await?;
    let (handoff, reference) = (handoff.clone(), reference.clone());
    let png = tokio::task::spawn_blocking(move || handoff.resolve(&reference)).await??;
    let room = target.room();
    if !room.latest_encryption_state().await?.is_encrypted() || !png.is_fresh() {
        return Err(
            refuse("Matrix image requires an encrypted room and an unexpired artifact").into(),
        );
    }
    // Use the existing device, but never permit the SDK's attachment helper
    // to select a plaintext upload. Only encrypt-and-upload is called here.
    let file = room
        .client()
        .upload_encrypted_file(&mut png.bytes.as_slice())
        .await
        .map_err(classify_image_upload_error)?;
    let mut info = ImageInfo::new();
    info.mimetype = Some("image/png".into());
    info.width = Some(png.width.into());
    info.height = Some(png.height.into());
    info.size = (png.bytes.len() as u64).try_into().ok();
    let content = RoomMessageEventContent::new(MessageType::Image(
        ImageMessageEventContent::encrypted("generated.png".into(), file)
            .info(Some(Box::new(info))),
    ));
    // Upload can outlast a sync or detach. Recheck before exposing the file
    // key in the encrypted room event, and use only the existing RoomTarget.
    drop(_guard);
    let _guard = route.guard().await?;
    if !png.is_fresh() || !room.latest_encryption_state().await?.is_encrypted() {
        return Err(refuse("Matrix image artifact expired or room is not encrypted").into());
    }
    target
        .send_with_transaction_id(content, &OwnedTransactionId::from(transaction))
        .await?;
    Ok(())
}

#[cfg(unix)]
fn classify_image_upload_error(error: matrix_sdk::Error) -> anyhow::Error {
    use matrix_sdk::{Error, HttpError};

    let retryable_status = |status: u16| matches!(status, 408 | 429 | 500..=599);
    let retry = match &error {
        Error::Http(http) => match http.as_ref() {
            HttpError::Reqwest(error) => error.status().map_or_else(
                || !error.is_builder() && !error.is_redirect(),
                |status| retryable_status(status.as_u16()),
            ),
            // Ruma preserves the status even for non-JSON proxy replies.
            HttpError::Api(_) => http
                .as_client_api_error()
                .is_some_and(|error| retryable_status(error.status_code.as_u16())),
            _ => false,
        },
        _ => false,
    };
    if retry {
        error.into()
    } else {
        chaz_core::bridge::matrix_image::ImageRefused(format!(
            "encrypted image upload rejected: {error}"
        ))
        .into()
    }
}

// Give the server ample time beyond the renewal interval; the SDK typing_notice
// helper uses a four-second timeout and suppresses sends within three seconds.
const TYPING_LEASE: std::time::Duration = std::time::Duration::from_secs(10);
const TYPING_RENEWAL: std::time::Duration = std::time::Duration::from_secs(3);

fn turn_typing(active: bool) -> Typing {
    if active {
        Typing::Yes(TypingInfo::new(TYPING_LEASE))
    } else {
        Typing::No
    }
}

async fn send_turn_typing(room: &Room, active: bool) -> matrix_sdk::Result<()> {
    room.client()
        .send(TypingRequest::new(
            room.own_user_id().to_owned(),
            room.room_id().to_owned(),
            turn_typing(active),
        ))
        .await
        .map(|_| ())
        .map_err(Into::into)
}

/// True renews the lease; false releases it once, retrying failed sends.
async fn update_typing<E, F, Fut>(typing: &mut bool, active: bool, send: F) -> Result<(), E>
where
    F: FnOnce(bool) -> Fut,
    Fut: std::future::Future<Output = Result<(), E>>,
{
    // True is renewed on every timer pass; false is sent once on release.
    if active || *typing {
        send(active).await?;
        *typing = active;
    }
    Ok(())
}

fn is_transient_matrix_send_error(error: &matrix_sdk::Error) -> bool {
    match error {
        matrix_sdk::Error::Http(http) => match http.as_ref() {
            matrix_sdk::HttpError::Reqwest(error) => error.is_connect() || error.is_timeout(),
            matrix_sdk::HttpError::Api(_) => http
                .as_client_api_error()
                .is_some_and(|error| is_transient_outbound_status(error.status_code.as_u16())),
            _ => false,
        },
        _ => false,
    }
}

/// Matrix homeservers limit event content, so outbound reply bodies must be
/// delivered as separate events. Markdown carries both plain and formatted
/// bodies; this byte ceiling leaves room for both fields and the event envelope.
const MATRIX_MESSAGE_LIMIT: usize = 8_000;

/// Dispatch a shared command against the session that owns a Matrix target —
/// the room-wide session on the main timeline, or a thread's own session when
/// the command was sent inside a managed thread. Output goes back to the same
/// target, so a thread-local `!chaz info` answers in its thread.
#[allow(clippy::too_many_arguments)]
async fn dispatch_in_target(
    cmd: Command,
    target: RoomTarget,
    server: Arc<Server>,
    config: Arc<Config>,
    secrets: SecretStore,
    login_id: &str,
    owning_agent: &str,
    managed_session: Option<&str>,
) -> anyhow::Result<()> {
    let channel = target.channel();

    let Some(agent_entry) = owning_agent_entry(&server, owning_agent) else {
        anyhow::bail!("owning agent '{owning_agent}' is not hosted on this bridge yet");
    };
    let (_conv_id, session_db) = if let Some(expected) = managed_session {
        resolve_workspace_session(&server, &agent_entry, login_id, &channel, expected).await?
    } else {
        server
            .registry()
            .get_or_create_conversational_channel_session(
                &agent_entry,
                login_id,
                "matrix",
                login_id,
                &channel,
            )
            .await?
    };
    let session_db_id = session_db.root_id().to_string();
    let backend = get_backend(Some(&session_db), &config, &secrets).await;
    let meta = chaz_core::session::read_meta_from_db(&session_db).await;
    let agent = server
        .registry()
        .resolve_agent(&session_db_id, None, server.agent_index())
        .await;
    let ctx = CommandContext {
        server: &server,
        secrets: &secrets,
        backend: &backend,
        session_db_id: &session_db_id,
        session_db: &session_db,
        current_agent: agent.as_ref().map_or("", |agent| agent.name.as_str()),
        session_name: if target.thread_root().is_some() {
            None
        } else {
            meta.name.as_deref()
        },
    };

    let hide_name = target.thread_root().is_some() && matches!(cmd, Command::NameSession(_));
    let outcome = shared_commands::dispatch(cmd, &ctx).await;
    let outcome = match outcome {
        CommandOutcome::Text(_) if hide_name => {
            CommandOutcome::Text("Session name updated.".into())
        }
        // Auto-naming and explicit naming are local session metadata, not a
        // Matrix thread title. Do not add those labels to room session lists.
        CommandOutcome::SessionsList(mut list) => {
            for info in &mut list {
                if info.name.is_some()
                    && !server
                        .registry()
                        .channels_for_session(&info.session_db_id)
                        .await
                        .is_ok_and(|channels| {
                            !channels.iter().any(|(transport, _, channel)| {
                                transport == "matrix" && parse_thread_channel(channel).is_some()
                            })
                        })
                {
                    info.name = None;
                }
            }
            CommandOutcome::SessionsList(list)
        }
        outcome => outcome,
    };
    render_outcome_to_target(&target, outcome).await;
    Ok(())
}

const MANAGED_SESSION_UNAVAILABLE: &str = "This workspace chat's session is not available on \
     this bridge right now. Nothing was sent, and no replacement session was created.";

async fn render_outcome_to_target(target: &RoomTarget, outcome: CommandOutcome) {
    let text = match outcome {
        CommandOutcome::Text(t) => t,
        CommandOutcome::Error(e) => format!("!chaz Error: {e}"),
        CommandOutcome::SessionsList(list) => {
            if list.is_empty() {
                "No sessions found.".to_string()
            } else {
                let mut s = String::from("Sessions:");
                for info in &list {
                    let agent = info.agent_name.as_deref().unwrap_or("default");
                    let name = info
                        .name
                        .as_deref()
                        .map(|n| format!(" \"{n}\""))
                        .unwrap_or_default();
                    s.push_str(&format!("\n  {}{} ({})", info.session_db_id, name, agent));
                }
                s
            }
        }
        CommandOutcome::SessionSwitched(_) => {
            "!chaz To bind this room to a different session, use `!chaz attach <session>`."
                .to_string()
        }
        CommandOutcome::Quit => return,
    };

    if let Err(e) = target
        .send(RoomMessageEventContent::notice_plain(text))
        .await
    {
        tracing::error!("Failed to send command response: {e}");
    }
}

/// Post a plain notice to a target, discarding the event ID. The bridge's
/// one-line answers (usage, refusals, mode reports) all go out this way.
async fn notice(target: &RoomTarget, text: impl Into<String>) {
    if let Err(e) = target
        .send(RoomMessageEventContent::notice_plain(text.into()))
        .await
    {
        tracing::error!("Failed to send notice: {e}");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RoomKind {
    Direct,
    Group,
    Unknown,
}

fn classify_room(is_direct: Option<bool>, members: Result<usize, ()>) -> RoomKind {
    match (is_direct, members) {
        (Some(true), _) | (Some(false), Ok(0..=2)) => RoomKind::Direct,
        (Some(false), Ok(_)) => RoomKind::Group,
        _ => RoomKind::Unknown,
    }
}

async fn room_kind(room: &Room) -> RoomKind {
    // The sync summary count can be absent even in a populated room. The SDK
    // fetches members only while its local member list is unsynced.
    let direct = room.is_direct().await.ok();
    if direct != Some(false) {
        return classify_room(direct, Err(()));
    }
    let members = room
        .members(matrix_sdk::RoomMemberships::JOIN)
        .await
        .map(|members| members.len())
        .map_err(|_| ());
    classify_room(direct, members)
}

fn participation_sender_allowed(allow_list: Option<&str>, sender: &str, bot_uid: &str) -> bool {
    allow_list.is_some_and(|list| !list.trim().is_empty())
        && is_allowed(allow_list, sender, bot_uid)
}

/// Participation is bridge-local; enabling requires the executor's synced
/// generation receipt before the room is told it is active.
async fn handle_participation(
    args: &str,
    room: &Room,
    server: &Server,
    login_id: &str,
    owning_agent: &str,
    allow_list: Option<&str>,
    sender: &str,
) -> anyhow::Result<String> {
    if !participation_sender_allowed(
        allow_list,
        sender,
        room.client().user_id().map(|id| id.as_str()).unwrap_or(""),
    ) {
        return Ok("!chaz Error: participation requires an explicit allowlisted sender".into());
    }
    if room_kind(room).await != RoomKind::Group {
        return Ok("!chaz Error: participation is only available in group rooms".into());
    }
    let Some(agent) = owning_agent_entry(server, owning_agent) else {
        anyhow::bail!("owning agent not hosted");
    };
    let room_id = room.room_id().to_string();
    let db = match args {
        "on" => Some(
            server
                .registry()
                .get_or_create_conversational_channel_session(
                    &agent, login_id, "matrix", login_id, &room_id,
                )
                .await?
                .1,
        ),
        "off" | "status" => server
            .registry()
            .find_channel_session(&agent, login_id, "matrix", login_id, &room_id)
            .await?
            .map(|(_, db)| db),
        _ => return Ok("Usage: !chaz participation <on|off|status>".into()),
    };
    let Some(db) = db else {
        return Ok("Matrix participation: off".into());
    };
    let current = read_meta_from_db(&db).await.ambient_participation;
    if args == "status" {
        return Ok(if current
            .as_ref()
            .is_some_and(|p| p.matches(login_id, &room_id))
            && ambient_participation_receipt(&db).await?.as_deref()
                == current.as_ref().map(|p| p.generation.as_str())
        {
            "Matrix participation: on"
        } else {
            "Matrix participation: off"
        }
        .into());
    }
    if args == "off" {
        // Another room attached to this session must not disable its policy.
        if current
            .as_ref()
            .is_some_and(|p| p.matches(login_id, &room_id))
        {
            update_meta_on_db(&db, |meta| meta.ambient_participation = None).await?;
        }
        return Ok("Matrix participation: off".into());
    }
    if current
        .as_ref()
        .is_some_and(|p| !p.matches(login_id, &room_id))
    {
        return Ok("!chaz Error: another room is already participating on this session".into());
    }
    let policy = MatrixParticipation::new(login_id, &room_id);
    let generation = policy.generation.clone();
    update_meta_on_db(&db, |meta| meta.ambient_participation = Some(policy)).await?;
    for _ in 0..150 {
        if ambient_participation_receipt(&db).await?.as_deref() == Some(&generation)
            && read_meta_from_db(&db)
                .await
                .ambient_participation
                .as_ref()
                .is_some_and(|p| p.matches(login_id, &room_id) && p.generation == generation)
        {
            return Ok("Matrix participation: on".into());
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    // Never claim activation without executor observation. Do not clear a
    // newer setting installed while this request was waiting.
    if read_meta_from_db(&db)
        .await
        .ambient_participation
        .as_ref()
        .is_some_and(|p| p.generation == generation)
    {
        update_meta_on_db(&db, |meta| meta.ambient_participation = None).await?;
    }
    Ok("!chaz Error: executor did not confirm participation; mode is off".into())
}

/// Help text for `!chaz help` — the shared `/`-vocabulary plus the Matrix-local
/// verbs, listed under the `!chaz ` prefix this transport uses.
fn help_text() -> String {
    [
        "**chaz commands** (prefix with `!chaz `):",
        "",
        "`sessions` · `info` · `print` · `compact` · `name [<alias>]` — session ops",
        "`context` — context-window usage, shared with the agent's next turn",
        "`groups` — named agent rosters a new session can start with",
        "`agents` · `agent <add|remove|host|new|delete|share|import|set|reload|invite|rehost> …` — living agents",
        "`model [<id>|<agent> <id>]` · `role [<name> [prompt]]` · `backend <name> <url> <key>` · `backends` — LLM config",
        "`share` · `unshare` · `sync <ticket>` · `sharing <status|requests|approve|reject>` — sharing",
        "`extensions <list|add|remove|settings|set> …` — per-session extensions",
        "`channels` — rooms bound to this session",
        "",
        "Matrix-local: `attach <session>` · `detach [<exact-session-db-id>]` · `participation <on|off|status>` · `send <msg>` · `rename` · `party`",
        "`clear` starts a fresh session in the same room, keeping the old session and Matrix history. Use it on the main timeline; workspace chats require the configured manager.",
        "Workspace: `workspace help` — personal Space, command-only Lobby and named chats",
        "`room mode [normal|threaded-sessions]` — how this room routes messages",
        "",
        "In a DM or when @mentioned, just talk — no prefix needed.",
    ]
    .join("\n")
}

/// `!chaz room mode` / `!chaz room mode <mode>` — report or set how this room
/// routes inbound messages, durably for this login.
///
/// Enabling `threaded-sessions` detaches an existing room-wide binding so new
/// top-level traffic opens threads instead of feeding the old session; the old
/// session itself is kept and stays reachable through chaz's session UI.
/// Selecting `normal` again stops *new* threads without stranding existing
/// ones, and does not re-attach the detached session.
#[allow(clippy::too_many_arguments)]
async fn handle_room_mode(
    arg: &str,
    target: &RoomTarget,
    server: &Arc<Server>,
    bridge_db: &BridgeDb,
    login_id: &str,
    owning_agent: &str,
    attached: &AttachedChannels,
    pending: &PendingApprovals,
) {
    let room_id = target.room().room_id().to_string();

    // A mode command belongs to the room, not to one of its threads: a thread
    // has no mode of its own, and answering in-thread would hide the change
    // from the room it applies to.
    if target.thread_root().is_some() {
        notice(
            target,
            "`room mode` applies to the whole room — send it on the main timeline, \
             not in a thread.",
        )
        .await;
        return;
    }

    let arg = arg.trim();
    if arg.is_empty() {
        let mode = match read_room_mode(bridge_db, login_id, &room_id).await {
            Ok(mode) => mode,
            Err(e) => {
                notice(target, format!("!chaz Error: {e}")).await;
                return;
            }
        };
        notice(
            target,
            format!(
                "This room's mode is `{}`. Change it with \
                 `!chaz room mode <normal|threaded-sessions>`.",
                mode.as_str()
            ),
        )
        .await;
        return;
    }

    let Some(mode) = RoomMode::parse(arg) else {
        let hint = if arg == "threaded-replies" {
            " `threaded-replies` is not supported in this build."
        } else {
            ""
        };
        notice(
            target,
            format!("Unknown room mode `{arg}`. Valid modes: `normal`, `threaded-sessions`.{hint}"),
        )
        .await;
        return;
    };

    // Detach before committing the mode: a failure is visible and retryable,
    // never reported as a successful enable with the old binding still active.
    let detached = if mode == RoomMode::ThreadedSessions {
        match detach_room_binding(
            server,
            login_id,
            owning_agent,
            &room_id,
            None,
            attached,
            pending,
        )
        .await
        {
            Ok(sid) => sid,
            Err(e) => {
                notice(
                    target,
                    format!("!chaz Error: could not detach room session: {e}"),
                )
                .await;
                return;
            }
        }
    } else {
        None
    };
    if let Err(e) = write_room_mode(bridge_db, login_id, &room_id, mode).await {
        notice(
            target,
            format!("!chaz Error: could not store room mode: {e}"),
        )
        .await;
        return;
    }
    info!(room_id, login_id, mode = mode.as_str(), "Room mode set");
    let mut text = format!("Room mode set to `{}`.", mode.as_str());
    if let Some(sid) = detached {
        text.push_str(&format!(
            " Detached the room-wide session {sid}; it is kept in the session UI."
        ));
    }
    text.push_str(match mode {
        RoomMode::ThreadedSessions => {
            " Every new top-level message now starts its own session, answered in its own \
             thread."
        }
        RoomMode::Normal => {
            " New top-level messages use the room-wide session again. Existing threads keep \
             working; a previously detached session is not re-attached."
        }
    });
    notice(target, text).await;
}

/// Unbind this room's main-timeline session from the room, without deleting the
/// session. Returns the session id that was detached, or `None` when the room
/// had no room-wide binding.
async fn detach_room_binding(
    server: &Server,
    login_id: &str,
    owning_agent: &str,
    room_id: &str,
    expected: Option<&str>,
    attached: &AttachedChannels,
    pending: &PendingApprovals,
) -> anyhow::Result<Option<String>> {
    let agent = owning_agent_entry(server, owning_agent)
        .ok_or_else(|| anyhow::anyhow!("owning agent not available"))?;
    // Keep installation behind the complete detach, including the old
    // observers' final release, so reattach cannot reuse a dying route.
    let mut bindings = attached.bindings.lock().await;
    let removed = server
        .registry()
        .detach_channel_session(&agent, login_id, "matrix", login_id, room_id, expected)
        .await?;
    if let Some(sid) = &removed {
        finish_detached_route(&mut bindings, room_id, sid, pending).await;
    }
    Ok(removed)
}

async fn finish_detached_route(
    bindings: &mut Option<HashMap<(String, String), AttachedChannel>>,
    room_id: &str,
    session: &str,
    pending: &PendingApprovals,
) {
    if let Some(channel) = bindings
        .as_mut()
        .and_then(|channels| channels.remove(&(room_id.to_owned(), session.to_owned())))
    {
        channel.finish().await;
    }
    pending.slots.lock().await.retain(|_, request| {
        request.route.channel != room_id || request.session_db.root_id().to_string() != session
    });
}

/// `!chaz attach <session>` — bind this room to a specific session and install
/// the response callback so future writes reach the room. Bridge-local because
/// it touches the live attached-channel map and matrix `Room`.
#[allow(clippy::too_many_arguments)]
async fn handle_attach(
    arg: &str,
    target: &RoomTarget,
    server: Arc<Server>,
    login_id: &str,
    owning_agent: &str,
    attached_channels: AttachedChannels,
    pending: PendingApprovals,
) {
    let arg = arg.trim();
    if arg.is_empty() {
        notice(target, "Usage: !chaz attach <session-name-or-id>").await;
        return;
    }
    let room = target.room().clone();
    let room_id = room.room_id().to_string();
    let (_cv, target_db) = match server.registry().resolve_session(arg).await {
        Ok(r) => r,
        Err(e) => {
            notice(target, format!("!chaz Error: unknown session '{arg}': {e}")).await;
            return;
        }
    };
    let target_sid = target_db.root_id().to_string();

    let Some(agent_entry) = owning_agent_entry(&server, owning_agent) else {
        let _ = room
            .send(RoomMessageEventContent::notice_plain(
                "!chaz Error: owning agent not available",
            ))
            .await;
        return;
    };
    if let Err(e) = server
        .registry()
        .attach_conversational_channel_session(
            &agent_entry,
            login_id,
            "matrix",
            login_id,
            &room_id,
            &target_db,
        )
        .await
    {
        notice(target, format!("!chaz Error: failed to bind room: {e}")).await;
        return;
    }

    // Install outbound delivery on the newly-attached session so future
    // writes (the daemon's replies, scheduler fires) reach this room.
    if let Err(e) = attach_once(
        &attached_channels,
        &target_db,
        target.clone(),
        &server,
        login_id,
        owning_agent,
        pending.clone(),
    )
    .await
    {
        let _ = room
            .send(RoomMessageEventContent::notice_plain(format!(
                "!chaz Error: binding recorded but delivery setup failed: {e}; retry attach",
            )))
            .await;
        return;
    }

    notice(
        target,
        format!("Attached this room to session {target_sid}."),
    )
    .await;
}

/// `!chaz detach [<exact-session-db-id>]` — remove only this room's binding.
#[allow(clippy::too_many_arguments)]
async fn handle_detach(
    arg: &str,
    room: Room,
    server: Arc<Server>,
    login_id: &str,
    owning_agent: &str,
    attached: AttachedChannels,
    pending: PendingApprovals,
    workspace_rooms: workspace::RoomIndex,
    startup_rooms: StartupRooms,
) {
    let room_id = room.room_id().to_string();
    let result: anyhow::Result<&str> = async {
        let removed = detach_room_binding(
            &server,
            login_id,
            owning_agent,
            &room_id,
            (!arg.is_empty()).then_some(arg),
            &attached,
            &pending,
        )
        .await?;
        if removed.is_some() {
            // Startup may have refused all observers for a legacy conflict.
            // Reinstall now-valid routes without waiting for another inbound
            // message or restarting the bridge. Still-ambiguous routes refuse.
            attach_registered_channels(
                &server,
                &room.client(),
                &attached,
                login_id,
                owning_agent,
                pending.clone(),
                &workspace_rooms,
                &startup_rooms,
                false,
            )
            .await;
            Ok("Room detached. Future messages will create a fresh session.")
        } else {
            Ok("This room isn't bound to a session.")
        }
    }
    .await;
    let message = match result {
        Ok(message) => message.to_string(),
        Err(error) => format!("!chaz Error: {error}"),
    };
    let _ = room
        .send(RoomMessageEventContent::notice_plain(message))
        .await;
}

/// Why a room-wide verb (`attach`, `detach`, `participation`) is refused where
/// thread-scoped behavior would be needed, or `None` when the verb may proceed.
///
/// These verbs change or read a *room-wide* binding. In a managed thread that
/// binding is not the session the sender is looking at, and at the top level of
/// a `threaded-sessions` room it is a binding the mode deliberately detached.
/// Either way, doing the room-wide thing silently is the wrong answer;
/// thread-scoped rebinding is a separate design.
fn rebinding_refusal(target: &RoomTarget, mode: RoomMode) -> Option<&'static str> {
    if target.thread_root().is_some() {
        return Some(
            "`attach`/`detach`/`participation` act on this room's main-timeline session, \
             not a thread's session, so they are refused inside a thread. Thread-scoped \
             rebinding isn't designed yet; use `!chaz info` here to see which session this \
             thread is.",
        );
    }
    if mode == RoomMode::ThreadedSessions {
        return Some(
            "This room runs in `threaded-sessions` mode, where each thread has its own \
             session and the room-wide binding is deliberately detached, so \
             `attach`/`detach`/`participation` are refused here. Switch the room back with \
             `!chaz room mode normal` first if you want a room-wide session.",
        );
    }
    None
}

impl Bridge for MatrixBridge {
    async fn run(self, server: Arc<Server>) -> anyhow::Result<()> {
        let creds = self.creds;
        let login_id = self.login_id.clone();
        let owning_agent = self.owning_agent.clone();
        let state_dir = self.state_dir;
        let secrets = self.secrets;
        let config = Arc::new(self.config);
        let bridge_db = self.bridge_db;
        let shutdown = self.shutdown;
        let stopping = shutdown.notified();
        tokio::pin!(stopping);
        let history_service = self.history;

        let allow_list = creds
            .allow_list
            .clone()
            .or_else(|| config.allow_list.clone());
        let room_size_limit = creds.room_size_limit.or(config.room_size_limit);

        // --- Connect: login/restore, auto-join, prime the sync token ---
        let login = Login {
            homeserver_url: creds.homeserver_url.clone(),
            username: creds.username.clone(),
            password: creds.password.clone(),
        };
        let mut mc =
            MatrixClient::login(&login, state_dir.as_deref(), "chaz", Some(&login_id)).await?;
        mc.ensure_cross_signed(&login).await?;

        mc.install_autojoin(allow_list.clone(), room_size_limit);

        // Initial sync primes the token *before* the message handlers are
        // installed, so room history is not replayed through them on startup.
        mc.initial_sync().await;

        // Rooms with outbound delivery installed, and the reconciler that
        // owns each one's persisted progress.
        let (typing_stop, stopped) = tokio::sync::watch::channel(false);
        let observer_tasks = Arc::new(std::sync::Mutex::new(Vec::new()));
        let typing_lifetime = ChannelLifetime {
            stop: typing_stop,
            tasks: observer_tasks.clone(),
        };
        let attached_channels: AttachedChannels = Arc::new(Channels {
            bindings: Mutex::new(Some(HashMap::new())),
            stopped,
            observer_tasks,
            feedback: Arc::new(Mutex::new(feedback::Feedback::new(
                mc.client().subscribe_to_all_room_updates(),
            ))),
            #[cfg(unix)]
            image_handoff: config
                .matrix_image
                .as_ref()
                .map(|image| ImageHandoff::open(image.handoff_dir.clone()))
                .transpose()?,
        });

        // Posted tool-approval prompts awaiting a reaction/command, keyed by the
        // prompt's event id. Shared across the startup attach, the message
        // handler, and the reaction handler.
        let pending_approvals: PendingApprovals = Arc::new(ApprovalRelay {
            // No timeout here: the daemon owns the clock and stamps each
            // request with its own deadline.
            slots: Mutex::new(HashMap::new()),
        });

        // The personal workspace record for this login. A malformed record
        // stops the bridge rather than letting its rooms fall back to
        // ordinary session bootstrap.
        let workspace = Arc::new(
            workspace::Workspace::open(
                workspace::WorkspaceStore::new(server.registry().chaz_peer().clone(), &login_id),
                workspace::live::LiveMatrix::new(mc.client().clone()),
                workspace::live::LiveSessions {
                    server: server.clone(),
                    client: mc.client().clone(),
                    attached: attached_channels.clone(),
                    pending: pending_approvals.clone(),
                    login_id: login_id.clone(),
                    owning_agent: owning_agent.clone(),
                },
                login_id.clone(),
                owning_agent.clone(),
                creds.workspace_manager.clone(),
            )
            .await?,
        );
        let workspace_rooms = workspace.index();

        let history = Arc::new(JoinHistory::new(
            server.clone(),
            bridge_db.clone(),
            config.clone(),
            login_id.clone(),
            owning_agent.clone(),
            workspace_rooms.clone(),
        ));
        let mut startup = JoinSet::new();
        let startup_rooms: StartupRooms = Arc::new(
            mc.client()
                .joined_rooms()
                .into_iter()
                .map(|room| {
                    let room_id = room.room_id().to_string();
                    let gate = Arc::new(bootstrap::StartupRoom::default());
                    gate.start(&mut startup, history.clone(), room);
                    (room_id, gate)
                })
                .collect(),
        );
        // Don't move healthy input ahead of its join cutoff on a normal
        // restart. A slow room keeps working, but doesn't own readiness.
        let _ = tokio::time::timeout(STARTUP_GRACE, async {
            while let Some(result) = startup.join_next().await {
                if let Err(error) = result {
                    error!(%error, "Matrix startup join worker failed");
                }
            }
        })
        .await;
        let history_retries = Arc::new(std::sync::Mutex::new(JoinSet::new()));

        // Subsequent joins (including invite auto-joins) bootstrap at join.
        // A quarantined startup room retries without joining the sync future.
        {
            let history = history.clone();
            let history_service = history_service.clone();
            let startup_rooms = startup_rooms.clone();
            let retries = Arc::downgrade(&history_retries);
            mc.client()
                .add_event_handler(move |event: OriginalSyncRoomMemberEvent, room: Room| {
                    let history = history.clone();
                    let history_service = history_service.clone();
                    let startup_rooms = startup_rooms.clone();
                    let retries = retries.clone();
                    async move {
                        if room.client().user_id() == Some(event.state_key.as_ref())
                            && let Some(service) = history_service.filter(|service| service.matches(&room))
                        {
                            Box::pin(service.invalidate()).await;
                        }
                        if room.client().user_id() != Some(event.state_key.as_ref())
                            || event.content.membership != MembershipState::Join
                        {
                            return;
                        }
                        if let Some(gate) = startup_rooms.get(room.room_id().as_str()).filter(|gate| !gate.ready()) {
                            if let Some(jobs) = retries.upgrade() {
                                gate.start(&mut jobs.lock().unwrap(), history, room);
                            }
                        } else if let Err(error) = history.bootstrap(&room).await {
                            error!(room_id = %room.room_id(), "Matrix join cutoff unavailable: {error:#}");
                        }
                    }
                });
        }

        // The SDK decrypts before dispatch, so a message the bridge can read
        // reaches the handler below as an ordinary `m.room.message`. What
        // arrives here is an event it could not decrypt: no room key yet, a
        // withheld key, or a sender device that is not cross-signed. Name it,
        // so an encrypted room that gets no reply is diagnosable from the log.
        {
            let allow_list = allow_list.clone();
            mc.client().add_event_handler(
                move |event: OriginalSyncRoomEncryptedEvent, room: Room| {
                    let allow_list = allow_list.clone();
                    async move {
                        let Some(bot_uid) = room.client().user_id().map(|u| u.to_string()) else {
                            return;
                        };
                        let session_id = match &event.content.scheme {
                            EncryptedEventScheme::MegolmV1AesSha2(c) => c.session_id.as_str(),
                            _ => "",
                        };
                        if is_allowed(allow_list.as_deref(), event.sender.as_str(), &bot_uid) {
                            warn!(
                                room_id = %room.room_id(),
                                sender = %event.sender,
                                event_id = %event.event_id,
                                session_id,
                                "Could not decrypt a message; it is ignored. The sender's \
                                 device must be cross-signed and must share its room key \
                                 with this device"
                            );
                        } else {
                            debug!(
                                room_id = %room.room_id(),
                                sender = %event.sender,
                                event_id = %event.event_id,
                                "Could not decrypt a message from a sender outside the allow list"
                            );
                        }
                    }
                },
            );
        }

        info!("The client is ready! Listening to new messages…");

        if let Some(service) = &history_service {
            let service = service.clone();
            let client = mc.client().clone();
            startup.spawn(async move { service.run(client).await });
        }
        // --- Startup: install response callbacks for every room this login
        //     already has a session bound to. This is what makes the daemon's
        //     replies (including scheduler fires) deliver when no user has
        //     recently spoken in the room. We discover them by walking the
        //     owning agent's session registry — the sessions exposed on this
        //     bridge — and reading each session's transport bindings. ---
        {
            let server = server.clone();
            let client = mc.client().clone();
            let attached_channels = attached_channels.clone();
            let login_id = login_id.clone();
            let owning_agent = owning_agent.clone();
            let pending_approvals = pending_approvals.clone();
            let workspace_rooms = workspace_rooms.clone();
            let startup_rooms = startup_rooms.clone();
            startup.spawn(async move {
                attach_registered_channels(
                    &server,
                    &client,
                    &attached_channels,
                    &login_id,
                    &owning_agent,
                    pending_approvals,
                    &workspace_rooms,
                    &startup_rooms,
                    true,
                )
                .await;
            });
        }

        // === Unified message handler ===
        //
        // One handler replaces headjack's ~20 per-command registrations plus the
        // free-text handler. A `!chaz ` prefix is the command channel: Matrix-
        // local verbs are checked first, then the line is normalized to the
        // shared `/`-grammar and routed through `chaz_core::commands::parse`.
        // Everything else is a plain message — written to the session when the
        // bot is addressed (DM or @mention). The bridge never runs an agent;
        // writing the inbound entry is enough — the daemon, watching the
        // exposed session, runs the agent and writes the reply back.
        {
            let server = server.clone();
            let config = config.clone();
            let secrets = secrets.clone();
            let login_id = login_id.clone();
            let owning_agent = owning_agent.clone();
            let allow_list = allow_list.clone();
            let attached_channels = Arc::downgrade(&attached_channels);
            let startup_rooms = startup_rooms.clone();
            let history = history.clone();
            let retries = Arc::downgrade(&history_retries);
            let message_counts: Arc<Mutex<HashMap<String, u64>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let seen_events: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
            // Per-process pilot ceiling; persist a room budget if this
            // mode becomes a long-lived feature across bridge restarts.
            let participation_counts: Arc<Mutex<HashMap<String, u64>>> =
                Arc::new(Mutex::new(HashMap::new()));
            // Serialize setting commands so an expired enable cannot clear a
            // newer enable (or undo an off) while waiting for its receipt.
            let participation_command_lock = Arc::new(Mutex::new(()));
            let pending_approvals = pending_approvals.clone();
            let workspace = Arc::downgrade(&workspace);
            let workspace_rooms = workspace_rooms.clone();
            let bridge_db = bridge_db.clone();
            let history_service = history_service.clone();

            mc.client().add_event_handler(
                move |event: OriginalSyncRoomMessageEvent, room: Room, encryption: Option<matrix_sdk::deserialized_responses::EncryptionInfo>| {
                    let server = server.clone();
                    let config = config.clone();
                    let secrets = secrets.clone();
                    let login_id = login_id.clone();
                    let owning_agent = owning_agent.clone();
                    let allow_list = allow_list.clone();
                    let attached_channels = attached_channels.upgrade();
                    let message_counts = message_counts.clone();
                    let startup_rooms = startup_rooms.clone();
                    let history = history.clone();
                    let retries = retries.clone();
                    let seen_events = seen_events.clone();
                    let participation_counts = participation_counts.clone();
                    let participation_command_lock = participation_command_lock.clone();
                    let pending_approvals = pending_approvals.clone();
                    let workspace = workspace.upgrade();
                    let workspace_rooms = workspace_rooms.clone();
                    let bridge_db = bridge_db.clone();
                    let history_service = history_service.clone();
                    async move {
                        let (Some(attached_channels), Some(workspace)) = (attached_channels, workspace) else { return; };
                        let handle = async move {
                        if room.state() != RoomState::Joined {
                            return;
                        }
                        let MessageType::Text(text_content) = &event.content.msgtype else {
                            return;
                        };
                        // History treats a visible clear marker as a stop
                        // even if the command itself doesn't get executed.
                        if history::is_clear_marker(&event.content, &text_content.body)
                            && let Some(service) = history_service.filter(|service| service.matches(&room))
                        {
                            Box::pin(service.invalidate()).await;
                        }
                        let Some(bot_uid) = room.client().user_id().map(|u| u.to_string()) else {
                            return;
                        };
                        if !is_allowed(allow_list.as_deref(), event.sender.as_str(), &bot_uid) {
                            return;
                        }

                        let room_id = room.room_id().to_string();
                        // Workspace rooms are routed before any bootstrap or
                        // session lookup: the Space and Lobby never reach an
                        // agent, and a chat is chat-capable only once ready.
                        let place = workspace_rooms.get(&room_id);
                        let managed_chat = matches!(place, Some(workspace::Place::Chat { .. }));
                        let raw = text_content.body.trim_start();
                        let command_inner = raw.strip_prefix("!chaz").and_then(|r| {
                            (r.is_empty() || r.starts_with(char::is_whitespace))
                                .then(|| r.trim().to_string())
                        });
                        {
                            let marked = place.is_some() || workspace::live::has_marker(&room).await;
                            let routed = workspace::route(place.as_ref(), marked, command_inner.as_deref());
                            // Unmanaged-room workspace commands go through the
                            // join cutoff below like every other command.
                            if routed != workspace::Route::Normal
                                && !(place.is_none() && routed == workspace::Route::Workspace)
                            {
                                if routed == workspace::Route::Ignore
                                    || !seen_events.lock().await.insert(event.event_id.to_string())
                                {
                                    return;
                                }
                                if let workspace::Route::Notice(text) = routed {
                                    let _ = room.send(RoomMessageEventContent::notice_plain(text)).await;
                                    return;
                                }
                                let origin = workspace::Origin::Managed(place.unwrap());
                                spawn_workspace_command(&workspace, &attached_channels, &room, &event, origin, command_inner);
                                return;
                            }
                        }
                        let managed_session = match &place {
                            Some(workspace::Place::Chat { session_db_id: Some(id), .. }) => Some(id.as_str()),
                            Some(workspace::Place::Chat { .. }) => {
                                let _ = room.send(RoomMessageEventContent::notice_plain(MANAGED_SESSION_UNAVAILABLE)).await;
                                return;
                            }
                            _ => None,
                        };
                        // Apply the join cutoff before commands or address checks:
                        // delayed history must not execute an old command either.
                        let verb = command_inner.as_deref().and_then(|inner| inner.split_whitespace().next());
                        let binding_command = matches!(verb, Some("attach" | "detach"));
                        let clear_command = verb == Some("clear");
                        if let Some(gate) = startup_rooms.get(&room_id).filter(|gate| !gate.ready()) {
                            // Only explicit repair proceeds to the cutoff checks.
                            // Never route the event that triggers a startup retry.
                            if !gate.can_repair(verb) {
                                if let Some(jobs) = retries.upgrade() {
                                    gate.start(&mut jobs.lock().unwrap(), history, room);
                                }
                                debug!(room_id, "Matrix event ignored while join cutoff is unavailable");
                                return;
                            }
                        }
                        // Don't wait on a quarantined startup read: this lock
                        // is also held by the per-room startup worker above.
                        let slot = history.room(&room_id);
                        let mut room_history = slot.lock().await;
                        if seen_events.lock().await.contains(event.event_id.as_str()) {
                            return;
                        }
                        let clear_record = match history.clears.read(&room_id).await {
                            Ok(record) => record,
                            Err(e) => {
                                error!(room_id, "Matrix clear state unreadable: {e}");
                                return;
                            }
                        };
                        let clear_pending = clear_record.as_ref().is_some_and(clear::Record::is_pending);
                        // A clear (including a retry after unbinding) performs
                        // its own exact checks. Normal routing is unchanged.
                        if let Some(expected) = managed_session.filter(|_| !clear_command && !clear_pending) {
                            let Some(agent) = owning_agent_entry(&server, &owning_agent) else { return; };
                            if let Err(e) = resolve_workspace_session(&server, &agent, &login_id, &room_id, expected).await {
                                error!(room_id, "Workspace binding unavailable: {e}");
                                let _ = room.send(RoomMessageEventContent::notice_plain(MANAGED_SESSION_UNAVAILABLE)).await;
                                return;
                            }
                        }
                        if let Err(e) = history.bootstrap_locked(
                            &room, !binding_command && !clear_command && !clear_pending, &mut room_history,
                        ).await {
                            error!(room_id, "Matrix join cutoff unavailable: {e:#}");
                            return;
                        }
                        if room_history.is_prejoin(event.event_id.as_str()) {
                            return;
                        }

                        // --- Thread routing, decided before anything else ---
                        //
                        // Two independent facts: the room's durable mode, and
                        // whether this event arrived inside a Matrix thread the
                        // bridge already manages a session for. A reply in a
                        // managed thread continues that thread's session even
                        // after the room's mode changed, which is what keeps a
                        // mode switch from stranding live conversations.
                        //
                        let mode = if managed_chat {
                            RoomMode::Normal
                        } else {
                            match read_room_mode(&bridge_db, &login_id, &room_id).await {
                                Ok(mode) => mode,
                                Err(e) => {
                                    error!(room_id, "Room mode unreadable: {e}");
                                    return;
                                }
                            }
                        };
                        let inbound_thread_root = match &event.content.relates_to {
                            Some(Relation::Thread(thread)) if !managed_chat => Some(thread.event_id.clone()),
                            _ => None,
                        };
                        let thread_is_managed =
                            if let Some(root) = inbound_thread_root.as_ref().filter(|_| mode == RoomMode::Normal) {
                                match is_managed_thread(
                                    &server,
                                    &owning_agent,
                                    &login_id,
                                    &room,
                                    root,
                                )
                                .await
                                {
                                    Ok(managed) => managed,
                                    Err(e) => {
                                        notice(
                                            &RoomTarget::thread(room.clone(), root.clone()),
                                            format!(
                                                "!chaz Error: could not resolve this thread: {e}"
                                            ),
                                        )
                                        .await;
                                        return;
                                    }
                                }
                            } else {
                                false
                            };
                        // The thread this event continues, if any. A top-level
                        // event continues nothing, so both a command and the
                        // chat path start from the main timeline here; only the
                        // chat path below may *open* a thread.
                        let continued_root = continued_thread_root(
                            mode,
                            inbound_thread_root.as_deref(),
                            thread_is_managed,
                        );
                        let target = match &continued_root {
                            Some(root) => RoomTarget::thread(room.clone(), root.clone()),
                            // An unmanaged thread reply (including any thread in
                            // an ordinary room) keeps the pre-existing
                            // main-timeline behavior.
                            None => RoomTarget::timeline(room.clone()),
                        };

                        if clear_command && (mode == RoomMode::ThreadedSessions
                            || matches!(event.content.relates_to, Some(Relation::Thread(_))))
                        {
                            seen_events.lock().await.insert(event.event_id.to_string());
                            notice(&target, "`clear` resets a room-wide session. Use it on the main timeline of a normal room, not in a thread or a `threaded-sessions` room.").await;
                            return;
                        }
                        // Thread sessions have their own history and are not
                        // subject to a main-timeline clear. In normal rooms an
                        // unmanaged thread still uses the main-timeline session.
                        let uses_timeline = continued_root.is_none() && mode == RoomMode::Normal;
                        if let Some(record) = clear_record.as_ref().filter(|_| uses_timeline) {
                            if !(clear_pending && clear_command && record.event_id == event.event_id) {
                                match room_history.cutoff.allows(&room, record, event.event_id.as_str()).await {
                                    Ok(true) => {}
                                    Ok(false) => {
                                        debug!(room_id, event_id = %event.event_id, "Matrix event not after clear");
                                        return;
                                    }
                                    Err(e) => {
                                        error!(room_id, "Could not check Matrix clear boundary: {e:#}");
                                        return;
                                    }
                                }
                            }
                            if clear_pending && !clear_command {
                                if command_inner.is_some() {
                                    notice(&target, "Clear is incomplete. Send `!chaz clear` again to finish it.").await;
                                }
                                return;
                            }
                        }

                        if let Some(inner) = command_inner {
                            seen_events.lock().await.insert(event.event_id.to_string());
                            if place.is_none() && workspace::is_workspace_command(&inner) {
                                if target.thread_root().is_some() {
                                    notice(&target, "Workspace commands must be sent on the main timeline.").await;
                                    return;
                                }
                                let origin = if room_kind(&room).await == RoomKind::Direct {
                                    workspace::Origin::Direct
                                } else {
                                    workspace::Origin::Other
                                };
                                spawn_workspace_command(&workspace, &attached_channels, &room, &event, origin, Some(inner));
                                return;
                            }
                            let verb = inner.split_whitespace().next().unwrap_or("");
                            // View-local Matrix verbs, checked before the
                            // shared parser. These either need bridge state
                            // (response-callback install) or are Matrix-only.
                            match verb {
                                "" | "help" => {
                                    let _ = target
                                        .send(RoomMessageEventContent::text_markdown(help_text()))
                                        .await;
                                    return;
                                }
                                "party" => {
                                    notice(&target, ".🎉🎊🥳 let's PARTY!! 🥳🎊🎉").await;
                                    return;
                                }
                                "clear" => {
                                    let clear = clear::Clear {
                                        store: &history.clears,
                                        server: &server,
                                        owning_agent: &owning_agent,
                                        attached: &attached_channels,
                                        approvals: &pending_approvals,
                                    };
                                    let text = match clear.run(
                                        &target, managed_chat.then_some(workspace.as_ref()),
                                        event.sender.as_str(), &event.event_id, clear_record,
                                    ).await {
                                        Ok(id) => {
                                            if let Some(gate) = startup_rooms.get(&room_id).filter(|gate| !gate.ready())
                                                && let Some(jobs) = retries.upgrade()
                                            {
                                                gate.after_clear(&mut jobs.lock().unwrap(), history.clone(), room.clone());
                                            }
                                            format!("Started a fresh Chaz session: {id}. The previous session and Matrix history were kept.")
                                        },
                                        Err(e) => format!("!chaz Error: clear did not finish: {e:#}"),
                                    };
                                    notice(&target, text).await;
                                    return;
                                }
                                "room" => {
                                    if managed_chat {
                                        notice(&target, workspace::FIXED_BINDING).await;
                                        return;
                                    }
                                    // `room mode [<mode>]` is the only
                                    // sub-verb. A word boundary is required so
                                    // `room modex` is a usage error rather than
                                    // an unknown mode named `x`.
                                    let rest = inner.strip_prefix("room").unwrap_or("").trim();
                                    let arg = rest.strip_prefix("mode").filter(|tail| {
                                        tail.is_empty() || tail.starts_with(char::is_whitespace)
                                    });
                                    match arg.map(str::trim) {
                                        Some(arg) => {
                                            handle_room_mode(
                                                arg,
                                                &target,
                                                &server,
                                                &bridge_db,
                                                &login_id,
                                                &owning_agent,
                                                &attached_channels,
                                                &pending_approvals,
                                            )
                                            .await
                                        }
                                        None => {
                                            notice(
                                                &target,
                                                "Usage: !chaz room mode [normal|threaded-sessions]",
                                            )
                                            .await
                                        }
                                    }
                                    return;
                                }
                                "send" | "rename" if target.thread_root().is_some() || mode == RoomMode::ThreadedSessions => {
                                    notice(&target, "`send` and `rename` use whole-room history, so they are unavailable in thread contexts. Use a plain message or `!chaz name` inside a thread instead.").await;
                                    return;
                                }
                                "send" => {
                                    let _ = commands::send(
                                        event.sender.clone(),
                                        raw.to_string(),
                                        room.clone(),
                                        &config,
                                        &message_counts,
                                        &secrets,
                                        clear_record.as_ref().map(|record| record.event_id.as_ref()),
                                    )
                                    .await;
                                    return;
                                }
                                "rename" => {
                                    let _ = commands::rename(
                                        event.sender.clone(),
                                        raw.to_string(),
                                        room.clone(),
                                        &config,
                                        &message_counts,
                                        &secrets,
                                        clear_record.as_ref().map(|record| record.event_id.as_ref()),
                                    )
                                    .await;
                                    return;
                                }
                                "approve" | "deny" => {
                                    resolve_pending_approval(
                                        &pending_approvals,
                                        &target,
                                        event.sender.as_str(),
                                        verb == "approve",
                                    )
                                    .await;
                                    return;
                                }
                                "participation" | "attach" | "detach" if rebinding_refusal(&target, mode).is_some() => {
                                    if let Some(refusal) = rebinding_refusal(&target, mode) {
                                        notice(&target, refusal).await;
                                    }
                                    return;
                                }
                                "participation" => {
                                    let args = inner.strip_prefix("participation").unwrap_or("").trim();
                                    let _guard = participation_command_lock.lock().await;
                                    let result = handle_participation(
                                        args, &room, &server, &login_id, &owning_agent,
                                        allow_list.as_deref(), event.sender.as_str(),
                                    ).await.unwrap_or_else(|e| format!("!chaz Error: {e}"));
                                    notice(&target, result).await;
                                    return;
                                }
                                "attach" => {
                                    let arg = inner.strip_prefix("attach").unwrap_or("").trim();
                                    handle_attach(
                                        arg,
                                        &target,
                                        server.clone(),
                                        &login_id,
                                        &owning_agent,
                                        attached_channels.clone(),
                                        pending_approvals.clone(),
                                    )
                                    .await;
                                    return;
                                }
                                "detach" => {
                                    handle_detach(
                                        inner.strip_prefix("detach").unwrap_or("").trim(),
                                        room.clone(),
                                        server.clone(),
                                        &login_id,
                                        &owning_agent,
                                        attached_channels.clone(),
                                        pending_approvals.clone(),
                                        workspace_rooms.clone(),
                                        startup_rooms.clone(),
                                    )
                                    .await;
                                    return;
                                }
                                _ => {}
                            }

                            // Shared vocabulary: `!chaz <rest>` → `/<rest>`.
                            // `list` is a Matrix-only alias for `backends`
                            // (the shared grammar has no `/list`).
                            let slash = if verb == "list" {
                                "/backends".to_string()
                            } else {
                                format!("/{inner}")
                            };
                            match shared_commands::parse(&slash) {
                                Parsed::Command(cmd) => {
                                    // A session-scoped command needs a session.
                                    // On the top level of a `threaded-sessions`
                                    // room there deliberately isn't one, and
                                    // creating one here would silently
                                    // resurrect the room-wide binding the mode
                                    // detached.
                                    if target.thread_root().is_none()
                                        && mode == RoomMode::ThreadedSessions
                                    {
                                        notice(
                                            &target,
                                            "This room runs in `threaded-sessions` mode, so \
                                             there is no room-wide session for a session \
                                             command to act on. Send it inside a thread to act \
                                             on that thread's session, or use `!chaz help` / \
                                             `!chaz room mode` here.",
                                        )
                                        .await;
                                        return;
                                    }
                                    if let Err(e) = dispatch_in_target(
                                        cmd,
                                        target.clone(),
                                        server.clone(),
                                        config.clone(),
                                        secrets.clone(),
                                        &login_id,
                                        &owning_agent,
                                        managed_session,
                                    )
                                    .await
                                    {
                                        error!("Command dispatch failed: {e}");
                                    }
                                }
                                Parsed::Usage(msg) => notice(&target, msg).await,
                                // Unreachable: the input always has a leading `/`.
                                Parsed::NotCommand => {}
                            }
                            return;
                        }

                        // Which session this message belongs to, and where its
                        // reply goes: the thread it continues, else the thread a
                        // top-level message in a `threaded-sessions` room opens,
                        // else the room-wide session.
                        let thread_root = continued_root.or_else(|| {
                            opened_thread_root(
                                mode,
                                inbound_thread_root.as_deref(),
                                &event.event_id,
                            )
                        });
                        let target = match &thread_root {
                            Some(root) => RoomTarget::thread(room.clone(), root.clone()),
                            None => target,
                        };
                        let channel = target.channel();

                        // Plain messages are observed; only addressed or
                        // explicitly opted-in messages start a model turn.
                        let kind = room_kind(&room).await;
                        let is_direct = kind == RoomKind::Direct;
                        let mentions_bot = event
                            .content
                            .mentions
                            .as_ref()
                            .map(|mentions| {
                                mentions
                                    .user_ids
                                    .iter()
                                    .any(|mention| mention == room.client().user_id().unwrap())
                            })
                            .unwrap_or(false);
                        // Ambient participation is a room-wide session policy;
                        // a thread session is addressed by definition instead.
                        let participating = if kind == RoomKind::Group && thread_root.is_none() {
                            if let Some(agent) = owning_agent_entry(&server, &owning_agent) {
                                match server.registry().find_channel_session(
                                    &agent, &login_id, "matrix", &login_id, &room_id,
                                ).await {
                                    Ok(Some((_, db))) => {
                                        let policy = read_meta_from_db(&db).await.ambient_participation;
                                        if let Some(policy) = policy {
                                            policy.matches(&login_id, &room_id)
                                                && ambient_participation_receipt(&db).await.ok().flatten()
                                                    .as_deref() == Some(policy.generation.as_str())
                                        } else { false }
                                    }
                                    _ => false,
                                }
                            } else { false }
                        } else { false };
                        // A `threaded-sessions` room is dedicated to the bot, so
                        // a top-level message there is addressed to it by
                        // definition — and a reply inside a thread the bridge
                        // routes continues that conversation whether or not it
                        // re-mentions the bot.
                        let mut wake = is_direct || mentions_bot || participating || thread_root.is_some();
                        if participating && !mentions_bot && !is_direct {
                            let mut counts = participation_counts.lock().await;
                            let count = counts.entry(room_id.clone()).or_default();
                            if *count >= 20 {
                                tracing::warn!(room_id, "Ambient turn budget exhausted; recording without wake");
                                wake = false;
                            } else {
                                *count += 1;
                            }
                        }
                        if wake && rate_limit(&room, &event.sender, &config, &message_counts).await {
                            wake = false;
                        }

                        // Resolve an already attached session for observations.
                        // Do not create a session from unrelated room chatter.
                        // On create this binds the channel into the session DB,
                        // attaches the owning agent as host (delegating session
                        // auth to the agent DB), and exposes the session on this
                        // bridge — so the daemon discovers and runs it.
                        //
                        // Creation is idempotent per channel: chaz-core holds a
                        // per-channel lock across the lookup and the create, so
                        // duplicate sync delivery or two near-simultaneous
                        // replies to a brand-new root produce one session.
                        let Some(agent_entry) = owning_agent_entry(&server, &owning_agent) else {
                            error!(owning_agent, room_id, "Agent not hosted; dropping message");
                            return;
                        };
                        let resolved = if let Some(expected) = managed_session {
                            resolve_workspace_session(&server, &agent_entry, &login_id, &room_id, expected).await.map(Some)
                        } else if wake {
                            server.registry().get_or_create_conversational_channel_session(
                                &agent_entry, &login_id, "matrix", &login_id, &channel,
                            ).await.map(Some)
                        } else {
                            server.registry().find_channel_session(
                                &agent_entry, &login_id, "matrix", &login_id, &channel,
                            ).await
                        };
                        let (_conv_id, session_db) = match resolved {
                            Ok(Some(r)) => r,
                            Ok(None) if managed_chat => {
                                if wake {
                                    let _ = room
                                        .send(RoomMessageEventContent::notice_plain(
                                            MANAGED_SESSION_UNAVAILABLE,
                                        ))
                                        .await;
                                }
                                return;
                            }
                            Ok(None) => {
                                tracing::debug!(room_id, "Unbound Matrix room observation ignored");
                                return;
                            }
                            Err(e) => {
                                error!("Failed to get session for {channel}: {e}");
                                if thread_root.is_some() {
                                    notice(
                                        &target,
                                        "!chaz Error: could not open this session; retry your message.",
                                    )
                                    .await;
                                }
                                return;
                            }
                        };
                        let session_db_id = session_db.root_id().to_string();

                        // Install outbound delivery if we haven't already, so
                        // the daemon's reply reaches this room — or this thread.
                        if let Err(e) = attach_once(
                            &attached_channels,
                            &session_db,
                            target.clone(),
                            &server,
                            &login_id,
                            &owning_agent,
                            pending_approvals.clone(),
                        )
                        .await
                        {
                            error!("Failed to register response callback: {e}");
                            if thread_root.is_some() {
                                notice(
                                    &target,
                                    "!chaz Error: could not attach session delivery; \
                                     retry your message.",
                                )
                                .await;
                                return;
                            }
                        }

                        // Write the user entry to the session DB. This is the
                        // bridge's whole inbound job — the daemon, watching the
                        // exposed session, runs the agent and writes the reply,
                        // which the response callback above delivers back here.
                        let mut session = Session::new(
                            chaz_core::types::ConversationId(session_db_id.clone()),
                            session_db,
                        )
                        .await;
                        // A sync after rejoining or restarting can deliver
                        // events again. A recorded event ID is never another
                        // inbound request; this durable check also keeps a
                        // thread root or reply to one turn across restarts.
                        if session.entries().iter().any(|entry| {
                            entry.routing.as_ref()
                                .and_then(|routing| routing.source.as_ref())
                                .and_then(|source| source.message_id.as_deref())
                                == Some(event.event_id.as_str())
                        }) {
                            seen_events.lock().await.insert(event.event_id.to_string());
                            return;
                        }
                        // Stamp transport provenance so an agent's reply can
                        // be routed back to this channel on this login.
                        let mut entry = chaz_core::bridge::inbound_user_entry(
                            "matrix", &login_id, &channel,
                            event.sender.as_ref(), None, raw,
                            Some(event.event_id.to_string()),
                        );
                        if participating && wake {
                            entry.routing.as_mut().unwrap().ambient_candidate = true;
                        }
                        if !wake {
                            tracing::debug!(room_id, "Recorded unaddressed Matrix observation");
                        } else {
                            entry.routing.as_mut().unwrap().matrix_room =
                                room_info::observe(&room, managed_chat).await;
                            #[cfg(unix)]
                            if thread_root.is_some() && encryption.is_some() {
                                let routes = attached_channels.bindings.lock().await;
                                entry.routing.as_mut().unwrap().matrix_image_route = routes.as_ref()
                                    .and_then(|routes| routes.get(&(channel.clone(), session_db_id.clone())))
                                    .and_then(|entry| entry.route.image.as_ref())
                                    .map(|(_, origin)| origin.stamp(event.event_id.as_str()));
                            }
                        }
                        let actual_thread = match &event.content.relates_to {
                            Some(Relation::Thread(thread)) => Some(thread.event_id.as_ref()),
                            _ => None,
                        };
                        let addressed = is_direct || mentions_bot || thread_root.is_some();
                        let feedback_route = if wake
                            && (actual_thread == target.thread_root()
                                || (actual_thread.is_none() && target.thread_root() == Some(event.event_id.as_ref())))
                            && feedback::plaintext(&room)
                            && entry.routing.as_ref().and_then(|r| r.matrix_room.as_ref())
                                .and_then(|room| room.encrypted) == Some(false)
                        {
                            attached_channels.bindings.lock().await.as_ref()
                                .and_then(|bindings| bindings.get(&(channel.clone(), session_db_id.clone())))
                                .map(|binding| binding.route.clone())
                        } else { None };
                        // Sync callbacks run in timeline order. Also serialize
                        // this cut with send acknowledgements and resets from
                        // other tasks, so failed writes consume nothing.
                        let mut sampled = if let Some(route) = feedback_route.as_ref() {
                            let mut cache = attached_channels.feedback.lock().await;
                            let sample = if addressed { cache.sample(route, &session, &owning_agent) } else { Vec::new() };
                            entry.routing.as_mut().unwrap().matrix_reply_feedback = feedback::Feedback::snapshot(&sample);
                            Some((cache, sample, route))
                        } else { None };
                        match session.add_bridge_input(entry, wake).await {
                            Ok(request) => {
                                if let Some((mut cache, sample, route)) = sampled.take()
                                    && session.entries().last().is_some_and(|entry| entry.entry_type == chaz_core::session::EntryType::Message)
                                {
                                    cache.consume(route, sample);
                                    cache.accept_input(request.clone(), room.room_id(), route);
                                }
                                seen_events.lock().await.insert(event.event_id.to_string());
                                if managed_chat && session.entries().last().is_some_and(|entry| entry.entry_type == chaz_core::session::EntryType::Message) {
                                    workspace.remember_rename_request(event.sender.as_str(), &room_id, &session_db_id, request.as_str());
                                }
                            }
                            Err(e) => {
                                drop(sampled.take());
                                error!("Failed to record inbound message: {e}");
                                if thread_root.is_some() {
                                    notice(
                                        &target,
                                        "!chaz Error: could not record this message; retry it.",
                                    )
                                    .await;
                                }
                            }
                        }
                        };
                        // The SDK polls callbacks inline. A signed session write can
                        // exhaust the debug stack there. Await a separate task, and
                        // cancel it if this generation drops the handler.
                        let mut handler = JoinSet::new();
                        handler.spawn(handle);
                        if let Some(Err(e)) = handler.join_next().await {
                            error!("Matrix message handler task failed: {e}");
                        }
                    }
                },
            );
        }

        // === Reaction handler ===
        //
        // ✅/❌/⏭ on a posted approval prompt is the primary approve path. The
        // handler looks the reacted-to event up in `pending_approvals` and
        // writes the decision back into that prompt's session DB.
        {
            let pending_approvals = pending_approvals.clone();
            let allow_list = allow_list.clone();
            let workspace_rooms = workspace_rooms.clone();
            let startup_rooms = startup_rooms.clone();
            let server = server.clone();
            let login_id = login_id.clone();
            let owning_agent = owning_agent.clone();
            let feedback = Arc::downgrade(&attached_channels.feedback);
            mc.client()
                .add_event_handler(move |event: OriginalSyncReactionEvent, room: Room| {
                    let pending_approvals = pending_approvals.clone();
                    let allow_list = allow_list.clone();
                    let workspace_rooms = workspace_rooms.clone();
                    let startup_rooms = startup_rooms.clone();
                    let server = server.clone();
                    let login_id = login_id.clone();
                    let owning_agent = owning_agent.clone();
                    let feedback = feedback.upgrade();
                    async move {
                        // Same gate as the message path: only an allow-listed
                        // sender (never the bot itself) can resolve an approval.
                        // Without this, any room member could ✅ a privileged
                        // tool call.
                        let Some(bot_uid) = room.client().user_id().map(|u| u.to_string()) else {
                            return;
                        };
                        if !is_allowed(allow_list.as_deref(), event.sender.as_str(), &bot_uid) {
                            return;
                        }
                        match workspace_rooms.get(room.room_id().as_str()) {
                            Some(workspace::Place::Chat {
                                ready: true,
                                session_db_id: Some(expected),
                                ..
                            }) => {
                                let Some(agent) = owning_agent_entry(&server, &owning_agent) else {
                                    return;
                                };
                                if let Err(error) = resolve_workspace_session(
                                    &server,
                                    &agent,
                                    &login_id,
                                    room.room_id().as_str(),
                                    &expected,
                                )
                                .await
                                {
                                    error!(%error, "Workspace approval binding unavailable");
                                    return;
                                }
                            }
                            Some(_) => return,
                            None if workspace::live::has_marker(&room).await => return,
                            None => {}
                        }
                        if startup_rooms
                            .get(room.room_id().as_str())
                            .is_some_and(|gate| !gate.ready())
                        {
                            return;
                        }
                        if let Some(feedback) = feedback
                            && let Some(emoji) = chaz_core::session::MatrixEmoji::from_annotation(
                                &event.content.relates_to.key,
                            )
                            && feedback::plaintext(&room)
                        {
                            let target = &event.content.relates_to.event_id;
                            let route = feedback.lock().await.route_for(room.room_id(), target);
                            if let Some(route) = route {
                                if let Ok(_guard) = route.guard().await {
                                    if feedback::plaintext(&room) {
                                        feedback.lock().await.react(
                                            room.room_id(),
                                            &route,
                                            target,
                                            event.event_id,
                                            event.sender,
                                            emoji,
                                        );
                                    }
                                } else {
                                    feedback.lock().await.reset_channel(&route.channel);
                                }
                                return; // ordinary reply targets never enter the approval path
                            }
                        }
                        if let Some((scope, text)) = handle_approval_reaction(
                            event,
                            pending_approvals,
                            room.room_id().as_str(),
                        )
                        .await
                        {
                            notice(&scope_target(&room, &scope), text).await;
                        }
                    }
                });
        }
        // Removing a contribution or a target needs no Chaz sender grant.
        // The joined room's original/redacted timeline is the authority.
        {
            let feedback = Arc::downgrade(&attached_channels.feedback);
            let redactions = feedback.clone();
            mc.client()
                .add_event_handler(move |event: SyncRoomRedactionEvent, room: Room| {
                    let feedback = redactions.upgrade();
                    async move {
                        if let Some(feedback) = feedback
                            && feedback::plaintext(&room)
                        {
                            let info = room.clone_info();
                            let mut cache = feedback.lock().await;
                            if let Some(rules) =
                                info.room_version().and_then(|version| version.rules())
                                && let Some(target) = event.redacts(&rules.redaction)
                            {
                                cache.invalidate_event(room.room_id(), target);
                            } else {
                                cache.reset_room(room.room_id());
                            }
                        }
                    }
                });
            let redacted_events = feedback.clone();
            mc.client()
                .add_event_handler(move |event: RedactedSyncReactionEvent, room: Room| {
                    let feedback = redacted_events.upgrade();
                    async move {
                        if let Some(feedback) = feedback
                            && feedback::plaintext(&room)
                        {
                            feedback
                                .lock()
                                .await
                                .invalidate_event(room.room_id(), &event.event_id);
                        }
                    }
                });
            mc.client().add_event_handler(
                move |event: RedactedSyncRoomMessageEvent, room: Room| {
                    let feedback = feedback.upgrade();
                    async move {
                        if let Some(feedback) = feedback
                            && feedback::plaintext(&room)
                        {
                            feedback
                                .lock()
                                .await
                                .invalidate_event(room.room_id(), &event.event_id);
                        }
                    }
                },
            );
        }

        // Retry loop for transient sync errors. Returns Ok(()) on a clean
        // shutdown signal so the parent can drain background bridges
        // without surfacing a spurious error.
        loop {
            tokio::select! {
                biased;
                _ = &mut stopping => {
                    info!("Matrix bridge received shutdown signal");
                    break;
                }
                res = mc.run_sync_loop(|| {
                    let feedback = attached_channels.feedback.clone();
                    async move { feedback.lock().await.refresh() }
                }) => match res {
                    Ok(()) => break,
                    Err(e) => {
                        error!("Matrix sync error (retrying in 5s): {e}");
                        attached_channels.feedback.lock().await.reset_all();
                        tokio::select! {
                            _ = &mut stopping => {
                                info!("Matrix bridge received shutdown signal during backoff");
                                break;
                            }
                            _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
                        }
                    }
                }
            }
        }
        typing_lifetime.stop.send_replace(true);
        startup.shutdown().await;
        let mut history_retries = std::mem::take(&mut *history_retries.lock().unwrap());
        history_retries.shutdown().await;
        mc.shutdown().await;
        // Close admission before draining: late event handlers cannot install
        // observers onto a retired generation.
        let bindings = attached_channels
            .bindings
            .lock()
            .await
            .take()
            .unwrap_or_default();
        // Release concurrently: one slow homeserver send must not stretch
        // shutdown to one lease per room.
        let finishes = bindings.into_values().map(AttachedChannel::finish);
        futures::future::join_all(finishes).await;
        info!(%login_id, "Matrix room background work drained");
        Ok(())
    }
}

async fn resolve_workspace_session(
    server: &Server,
    agent: &chaz_core::hosted_index::DbEntry,
    login: &str,
    room: &str,
    expected: &str,
) -> anyhow::Result<(chaz_core::types::ConversationId, eidetica::Database)> {
    let found = server
        .registry()
        .find_unique_channel_session(agent, login, "matrix", login, room)
        .await?
        .ok_or_else(|| anyhow::anyhow!("workspace session is not enrolled/bound"))?;
    anyhow::ensure!(
        found.1.root_id().to_string() == expected,
        "workspace session identity changed; refusing"
    );
    Ok(found)
}

type LiveWorkspace =
    workspace::Workspace<workspace::live::LiveMatrix, workspace::live::LiveSessions>;

/// Run one workspace command off the sync callback (operations wait for room
/// echoes from sync) and post its reply into the room it came from.
fn spawn_workspace_command(
    workspace: &Arc<LiveWorkspace>,
    attached: &AttachedChannels,
    room: &Room,
    event: &OriginalSyncRoomMessageEvent,
    origin: workspace::Origin,
    command: Option<String>,
) {
    let (workspace, room) = (workspace.clone(), room.clone());
    let (sender, event_id) = (event.sender.to_string(), event.event_id.to_string());
    let command = command.unwrap_or_default();
    let mut tasks = attached.observer_tasks.lock().unwrap();
    if *attached.stopped.borrow() {
        return;
    }
    let task = tokio::spawn(async move {
        let request = workspace::Request {
            sender: &sender,
            event_id: &event_id,
            room_id: room.room_id().as_str(),
            origin,
            command: &command,
        };
        // Creation progress is saved before effects, so timeout/panic leaves
        // an explicit resumable operation, not a blind room/DB retry.
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(180),
            std::panic::AssertUnwindSafe(workspace.handle(request)).catch_unwind(),
        )
        .await;
        let text = match result {
            Ok(Ok(text)) => text,
            Ok(Err(_)) => {
                error!(event_id, "Workspace command panicked");
                Some("Workspace command interrupted. Check !chaz workspace status before continuing; no automatic retry was made.".into())
            }
            Err(_) => Some("Workspace command timed out. Check !chaz workspace status before continuing; no automatic retry was made.".into()),
        };
        if let Some(text) = text {
            use sha2::Digest;
            let digest = sha2::Sha256::digest(event_id.as_bytes());
            let txn: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            let send = room
                .send(RoomMessageEventContent::notice_plain(text))
                .with_transaction_id(OwnedTransactionId::from(format!("workspace-{txn}")));
            match tokio::time::timeout(std::time::Duration::from_secs(30), send).await {
                Ok(Ok(_)) => {}
                result => error!(?result, "Failed to send workspace reply"),
            }
        }
    });
    tasks.push(task.abort_handle());
}

/// Install outbound delivery for `(room, session)` exactly once per process.
/// A second call for the same binding is a no-op; the persisted progress is
/// what makes a repeat install after a restart resume rather than replay.
#[allow(clippy::too_many_arguments)]
async fn attach_once(
    attached: &AttachedChannels,
    session_db: &eidetica::Database,
    target: RoomTarget,
    server: &Arc<Server>,
    login_id: &str,
    owning_agent: &str,
    pending: PendingApprovals,
) -> anyhow::Result<()> {
    let key = (target.channel(), session_db.root_id().to_string());
    let mut guard = attached.bindings.lock().await;
    let attached_bindings = guard
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("Matrix generation stopped"))?;
    anyhow::ensure!(!*attached.stopped.borrow(), "Matrix generation stopped");
    if attached_bindings.contains_key(&key) {
        return Ok(());
    }
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let route = Arc::new(ChannelRoute {
        registry: Arc::downgrade(&server.registry_arc()),
        agent: owning_agent_entry(server, owning_agent)
            .ok_or_else(|| anyhow::anyhow!("owning agent not available"))?,
        login_id: login_id.to_owned(),
        channel: key.0.clone(),
        session_db_id: key.1.clone(),
        active: Mutex::new(true),
        stop,
        feedback: Arc::downgrade(&attached.feedback),
        #[cfg(unix)]
        image: attached
            .image_handoff
            .as_ref()
            .filter(|_| target.thread_root().is_some())
            .map(|handoff| ImageRoute::new().map(|origin| (handoff.clone(), origin)))
            .transpose()?,
    });
    drop(route.guard().await?);
    let typing = typing::attach(session_db, target.room().clone(), stopped).await?;
    {
        // Registration and forced cancellation share this lock. A handler
        // completing subscribe after teardown must not leave a new observer.
        let mut tasks = attached.observer_tasks.lock().unwrap();
        anyhow::ensure!(!*attached.stopped.borrow(), "Matrix generation stopped");
        tasks.push(typing.abort_handle());
    }
    let target = Arc::new(target);
    let (reconciler, approval) = attach_response_callback(
        session_db,
        target.clone(),
        server,
        login_id,
        owning_agent.to_string(),
        pending,
        route.clone(),
    )
    .await?;
    {
        // Forced generation cancellation must abort this observer too, not
        // just typing; normal detach uses its awaited per-route shutdown.
        let mut tasks = attached.observer_tasks.lock().unwrap();
        if *attached.stopped.borrow() {
            reconciler.stop();
            anyhow::bail!("Matrix generation stopped");
        }
        tasks.push(approval.0.abort_handle());
    }
    info!(
        session_db_id = %key.1,
        thread_root = target.thread_root().map(|root| root.as_str()),
        room_id = %target.room().room_id(),
        "Matrix outbound delivery installed"
    );
    attached_bindings.insert(
        key,
        AttachedChannel {
            delivery: reconciler,
            typing,
            approval,
            route,
            _target: target,
        },
    );
    Ok(())
}

/// Install the currently unambiguous routes after startup or explicit detach.
#[allow(clippy::too_many_arguments)]
async fn attach_registered_channels(
    server: &Arc<Server>,
    client: &matrix_sdk::Client,
    attached_channels: &AttachedChannels,
    login_id: &str,
    owning_agent: &str,
    pending_approvals: PendingApprovals,
    workspace_rooms: &workspace::RoomIndex,
    startup_rooms: &StartupRooms,
    await_history: bool,
) {
    use futures::{StreamExt, stream::FuturesUnordered};

    let Some(agent_entry) = owning_agent_entry(server, owning_agent) else {
        info!("Owning agent not hosted yet; skipping channel observer setup");
        return;
    };
    let agent_db = match server
        .registry()
        .open_agent_db(&agent_entry.db_id, None)
        .await
    {
        Ok(Some(db)) => db,
        _ => {
            info!("Owning agent DB not openable yet; skipping channel observer setup");
            return;
        }
    };
    let refs = agent_db.list_session_refs().await.unwrap_or_default();
    let mut attachments = FuturesUnordered::new();
    for r in refs {
        if !r.exposed_on.iter().any(|b| b == login_id) {
            continue;
        }
        let Ok((_c, db)) = server.registry().open_session(&r.session_db_id).await else {
            continue;
        };
        let bindings = transport_bindings(&db).await.unwrap_or_default();
        for (transport, chan_login, channel) in bindings {
            if transport != "matrix" || chan_login != login_id {
                continue;
            }
            let thread = parse_thread_channel(&channel);
            let room_id = thread.as_ref().map_or(channel.as_str(), |(id, _)| id);
            let Ok(id) = matrix_sdk::ruma::RoomId::parse(room_id) else {
                continue;
            };
            let Some(room) = client
                .get_room(&id)
                .filter(|room| room.state() == RoomState::Joined)
            else {
                debug!(room_id, "Not joined to room; skipping channel attach");
                continue;
            };
            if let Some(place) = workspace_rooms.get(room_id) {
                let workspace::Place::Chat {
                    session_db_id: Some(expected),
                    ..
                } = place
                else {
                    continue;
                };
                if thread.is_some() || expected != r.session_db_id {
                    continue;
                }
                if let Err(e) =
                    resolve_workspace_session(server, &agent_entry, login_id, room_id, &expected)
                        .await
                {
                    error!(room_id, "Workspace startup binding unavailable: {e}");
                    continue;
                }
            } else if workspace::live::has_marker(&room).await {
                continue;
            }
            let gate = startup_rooms.get(room_id);
            if !await_history && gate.is_some_and(|gate| !gate.ready()) {
                continue;
            }
            // Decode the durable channel, independent of the current mode.
            // Existing threads stay reachable even after reverting to normal.
            let target = match thread {
                Some((_, root)) => RoomTarget::thread(room, root),
                None => RoomTarget::timeline(room),
            };
            let (db, pending) = (db.clone(), pending_approvals.clone());
            attachments.push(async move {
                if let Some(gate) = gate {
                    gate.wait_ready().await;
                }
                if target.room().state() != RoomState::Joined {
                    return;
                }
                if let Err(e) = attach_once(
                    attached_channels,
                    &db,
                    target,
                    server,
                    login_id,
                    owning_agent,
                    pending,
                )
                .await
                {
                    error!(channel, "Failed to attach persisted channel: {e}");
                }
            });
        }
    }
    while attachments.next().await.is_some() {}
}

// ---------------------------------------------------------------------------
// Tool-approval relay over the session DB.
//
// The dumb bridge runs no agent, so an approval request arrives not over an
// in-process channel but as an `ApprovalRequest` entry the daemon's proxy
// writes into the (synced) session DB. The watcher renders each new request to
// its room; a human's reaction (or `!chaz approve`/`deny`) writes an
// `ApprovalDecision` entry back, which syncs to the daemon and unblocks the
// runtime. The bridge holds no oneshot — the session DB is the whole channel.
// ---------------------------------------------------------------------------

/// What a posted approval prompt resolves: the session DB to write the decision
/// into, the request it answers, and the conversation it was posted in (so a
/// `!chaz approve` text command resolves that conversation's oldest prompt).
struct PendingApproval {
    session_db: eidetica::Database,
    request_id: String,
    /// The actual Matrix room for reaction validation. Text decisions use
    /// the exact channel on the route (timeline or one particular thread).
    room_id: String,
    /// Post order, so an untargeted `!chaz approve` answers the prompt the
    /// conversation has had open longest rather than an arbitrary map entry.
    seq: u64,
    route: Arc<ChannelRoute>,
}

/// The posted prompts awaiting an answer.
struct ApprovalRelay {
    slots: Mutex<HashMap<OwnedEventId, PendingApproval>>,
}
type PendingApprovals = Arc<ApprovalRelay>;

/// Stamps [`PendingApproval::seq`]. Process-wide: prompts from every room share
/// one order, and only their relative order matters.
static NEXT_PROMPT_SEQ: AtomicU64 = AtomicU64::new(0);

/// Render the approval prompt a human reacts to. The window comes off the
/// request itself, so the room is told how long it has without this process
/// knowing anything about the daemon's configuration.
fn approval_notice(req: &chaz_core::bridge::ApprovalRequestPayload) -> String {
    format!(
        "🔒 **Tool approval required**\n\n\
         **Tool:** `{}`\n\
         **Risk:** {}\n\
         **Args:** `{}`\n\
         **Expires:** {}\n\n\
         React: ✅ approve · ❌ deny · ⏭ approve all\n\
         Or reply: `!chaz approve` / `!chaz deny`",
        req.tool_name,
        req.risk_level,
        req.arguments_display,
        chaz_core::bridge::render_approval_window(req.timeout_secs),
    )
}

/// Write an `ApprovalDecision` entry resolving `request_id` into the session DB.
/// The decision syncs to the daemon, whose proxy matches it back and unblocks
/// the runtime's `request_approval`.
///
/// Returns the decision already on record when there is one, in which case
/// nothing is written: the daemon has closed this request and the answer has
/// nothing left to resolve. Losing that race is harmless — `resolved_decisions`
/// resolves to the daemon's outcome whether or not a late answer got written.
async fn write_approval_decision(
    session_db: &eidetica::Database,
    approver: &str,
    request_id: &str,
    decision: ApprovalDecision,
) -> Option<ApprovalDecision> {
    let sid = session_db.root_id().to_string();
    let mut session = Session::new(chaz_core::types::ConversationId(sid), session_db.clone()).await;
    if let Some(already) = chaz_core::bridge::existing_decision(session.entries(), request_id) {
        info!(%request_id, ?already, "Request already resolved; not writing this answer");
        return Some(already);
    }
    if let Err(e) = session
        .add_entry(chaz_core::bridge::approval_decision_entry(
            approver, request_id, decision,
        ))
        .await
    {
        error!("Failed to write approval decision for {request_id}: {e}");
    }
    None
}

/// What the room is told when an answer arrives for a request that is already
/// closed. `None` when the answer simply lost a race with another human's,
/// which needs no explanation.
fn already_resolved_notice(already: &ApprovalDecision) -> Option<String> {
    matches!(already, ApprovalDecision::TimedOut)
        .then(|| "⌛ That approval had already expired — the tool was not run".to_string())
}

/// Drop the posted prompt for a request the daemon has given up on, and tell
/// the room which tool it was.
///
/// The daemon owns the clock and has already written the `TimedOut` decision;
/// this only renders it, the same way the watcher renders the request itself.
async fn announce_timeout(
    pending: &PendingApprovals,
    target: &RoomTarget,
    req: &chaz_core::bridge::ApprovalRequestPayload,
) {
    pending
        .slots
        .lock()
        .await
        .retain(|_, p| p.request_id != req.request_id);
    notice(
        target,
        format!(
            "⌛ Tool approval for `{}` expired with no answer — not approved",
            req.tool_name
        ),
    )
    .await;
}

struct ApprovalWatcher(tokio::task::JoinHandle<()>);
impl Drop for ApprovalWatcher {
    fn drop(&mut self) {
        self.0.abort();
    }
}
impl ApprovalWatcher {
    async fn finish(mut self) {
        if tokio::time::timeout(TYPING_LEASE, &mut self.0)
            .await
            .is_err()
        {
            self.0.abort();
            let _ = (&mut self.0).await;
        }
    }
}

/// The write callback only invalidates. One owned task serializes posts and
/// drops the subscription on detach or generation teardown.
async fn attach_approval_watcher(
    session_db: &eidetica::Database,
    target: RoomTarget,
    pending: PendingApprovals,
    route: Arc<ChannelRoute>,
) -> anyhow::Result<ApprovalWatcher> {
    use futures::FutureExt;
    let changed = Arc::new(Notify::new());
    let wake = changed.clone();
    let baseline = session_db.snapshot().await?;
    let mut announced = HashSet::new();
    if target.thread_root().is_some() {
        // Resume unresolved prompts in this thread, not historical expiries.
        let history = Session::new(
            chaz_core::types::ConversationId(session_db.root_id().to_string()),
            session_db.clone(),
        )
        .await;
        announced.extend(
            chaz_core::bridge::unannounced_timeouts(history.entries(), &announced)
                .into_iter()
                .map(|req| req.request_id),
        );
        changed.notify_one();
    }
    let subscription = session_db
        .on_write(move |latest, _| {
            if latest != &baseline {
                wake.notify_one();
            }
            async { Ok(()) }
        })
        .await?;
    let db = session_db.clone();
    let mut stopped = route.stop.subscribe();
    Ok(ApprovalWatcher(tokio::spawn(async move {
        let _subscription = subscription;
        let result = std::panic::AssertUnwindSafe(async {
            let mut seen = HashSet::new();
            loop {
                tokio::select! {
                    biased;
                    _ = stopped.changed() => break,
                    _ = changed.notified() => {},
                }
                if *stopped.borrow() {
                    break;
                }
                let scan = async {
                    let Ok(_guard) = route.guard().await else {
                        return;
                    };
                    let session = Session::new(
                        chaz_core::types::ConversationId(db.root_id().to_string()),
                        db.clone(),
                    )
                    .await;
                    for req in
                        chaz_core::bridge::unrendered_approval_requests(session.entries(), &seen)
                    {
                        let content = RoomMessageEventContent::text_markdown(approval_notice(&req));
                        let result = if target.thread_root().is_some() {
                            let txn =
                                OwnedTransactionId::from(format!("approval-{}", req.request_id));
                            target.send_with_transaction_id(content, &txn).await
                        } else {
                            target.send(content).await
                        };
                        match result {
                            Ok(event_id) => {
                                seen.insert(req.request_id.clone());
                                pending.slots.lock().await.insert(
                                    event_id,
                                    PendingApproval {
                                        session_db: db.clone(),
                                        request_id: req.request_id,
                                        room_id: target.room().room_id().to_string(),
                                        seq: NEXT_PROMPT_SEQ.fetch_add(1, Ordering::Relaxed),
                                        route: route.clone(),
                                    },
                                );
                            }
                            Err(error) => error!(%error, "Failed to post approval request"),
                        }
                    }
                    for req in
                        chaz_core::bridge::unannounced_timeouts(session.entries(), &announced)
                    {
                        announced.insert(req.request_id.clone());
                        announce_timeout(&pending, &target, &req).await;
                    }
                };
                tokio::select! {
                    biased;
                    _ = stopped.changed() => break,
                    _ = scan => {},
                }
            }
        })
        .catch_unwind()
        .await;
        if result.is_err() {
            error!("Matrix approval watcher panicked");
        }
    })))
}

/// Resolve an approval decision arriving as an emoji reaction on a prompt.
async fn handle_approval_reaction(
    event: OriginalSyncReactionEvent,
    pending: PendingApprovals,
    room_id: &str,
) -> Option<(String, String)> {
    let relates_to = &event.content.relates_to;
    let decision = match relates_to.key.as_str() {
        "✅" => ApprovalDecision::Approve,
        "❌" => ApprovalDecision::Deny,
        "⏭" | "⏭️" => ApprovalDecision::ApproveAll,
        _ => return None,
    };
    let req = {
        let mut slots = pending.slots.lock().await;
        if slots.get(&relates_to.event_id)?.room_id != room_id {
            return None;
        }
        slots.remove(&relates_to.event_id)?
    };
    let Ok(_guard) = req.route.guard().await else {
        return None;
    };
    info!(
        channel = %req.route.channel, request_id = %req.request_id, ?decision,
        "Approval decision via reaction"
    );
    let already = write_approval_decision(
        &req.session_db,
        event.sender.as_str(),
        &req.request_id,
        decision,
    )
    .await;
    already
        .as_ref()
        .and_then(already_resolved_notice)
        .map(|text| (req.route.channel.clone(), text))
}

/// Rebuild the delivery target a pending prompt was posted to from its stored
/// scope. Falls back to the room's main timeline when the scope is not a thread
/// channel, which is exactly the room-level case.
fn scope_target(room: &Room, scope: &str) -> RoomTarget {
    match parse_thread_channel(scope) {
        Some((_room_id, root)) => RoomTarget::thread(room.clone(), root),
        None => RoomTarget::timeline(room.clone()),
    }
}

/// Approve or deny the oldest pending tool-approval request in this
/// conversation — the `!chaz approve` / `!chaz deny` text path.
///
/// Scoped to the target, not the room: sent inside a thread it answers that
/// thread's oldest prompt, and it will not reach across to a sibling thread's or
/// the main timeline's.
async fn resolve_pending_approval(
    pending: &PendingApprovals,
    target: &RoomTarget,
    approver: &str,
    approve: bool,
) {
    let scope = target.channel();
    let resolved = {
        let mut p = pending.slots.lock().await;
        let event_id = chaz_core::bridge::oldest_pending(
            p.iter()
                .map(|(id, pa)| (id.clone(), pa.route.channel.as_str(), pa.seq)),
            &scope.as_str(),
        );
        event_id.and_then(|id| p.remove(&id))
    };
    let Some(req) = resolved else {
        notice(target, "No pending approval requests").await;
        return;
    };
    let Ok(_guard) = req.route.guard().await else {
        return;
    };
    let decision = if approve {
        ApprovalDecision::Approve
    } else {
        ApprovalDecision::Deny
    };
    let already =
        write_approval_decision(&req.session_db, approver, &req.request_id, decision).await;
    let label = match already.as_ref() {
        Some(already) => already_resolved_notice(already)
            .unwrap_or_else(|| "That approval had already been answered".to_string()),
        None if approve => "✅ Approved".to_string(),
        None => "❌ Denied".to_string(),
    };
    notice(target, label).await;
}

#[cfg(test)]
mod tests {
    #[test]
    fn command_dispatch_futures_stay_bounded() {
        fn future_size<F: std::future::Future>(
            _: impl FnOnce(
                super::Command,
                super::RoomTarget,
                std::sync::Arc<chaz_core::server::Server>,
                std::sync::Arc<chaz_core::config::Config>,
                chaz_core::security::SecretStore,
                &'static str,
                &'static str,
                Option<&'static str>,
            ) -> F,
        ) -> usize {
            std::mem::size_of::<F>()
        }

        fn dispatch_size<F: std::future::Future>(
            _: impl FnOnce(super::Command, &'static chaz_core::commands::CommandContext<'static>) -> F,
        ) -> usize {
            std::mem::size_of::<F>()
        }
        // Measure both the actual room -> dispatch -> render composition and
        // its shared dispatch child, without constructing or polling either.
        // Rust 1.96 / x86_64: 27,112 and 6,304 bytes respectively. Removing
        // command arm boxing grows the child to 21,824 bytes, but leaves the
        // parent's layout unchanged (another await dominates its state size).
        // These ceilings leave ~21% / ~30% headroom, not a poll-stack safety
        // guarantee. Keep Box::pin and default-stack transport tests as well.
        let dispatch_bytes = dispatch_size(super::shared_commands::dispatch);
        eprintln!("Shared command dispatch future: {dispatch_bytes} bytes");
        assert!(
            dispatch_bytes <= 8 * 1024,
            "Shared command dispatch future grew to {dispatch_bytes} bytes (limit: 8192); \
             inspect command arm boxing before raising the measured ceiling"
        );

        let bytes = future_size(super::dispatch_in_target);
        eprintln!("Matrix command dispatch future: {bytes} bytes");
        assert!(
            bytes <= 32 * 1024,
            "Matrix command dispatch future grew to {bytes} bytes (limit: 32768); \
             inspect shared command arm boxing before raising the measured ceiling"
        );
    }

    #[test]
    fn group_eligibility_uses_joined_members_not_sync_summary() {
        let group = super::classify_room;
        use super::RoomKind;
        // /sync can omit summary even though /joined_members reports three.
        assert_eq!(group(Some(false), Ok(3)), RoomKind::Group);
        assert_eq!(group(Some(false), Ok(2)), RoomKind::Direct);
        assert_eq!(group(Some(false), Ok(1)), RoomKind::Direct);
        assert_eq!(group(Some(true), Ok(3)), RoomKind::Direct);
        assert_eq!(group(None, Ok(3)), RoomKind::Unknown);
        assert_eq!(group(Some(false), Err(())), RoomKind::Unknown);
    }

    #[test]
    fn participation_requires_explicit_matching_allowlist() {
        let allowed = super::participation_sender_allowed;
        assert!(!allowed(None, "@human:test", "@bot:test"));
        assert!(!allowed(Some(""), "@human:test", "@bot:test"));
        assert!(!allowed(Some("  "), "@human:test", "@bot:test"));
        assert!(!allowed(Some("@alice:test"), "@other:test", "@bot:test"));
        assert!(!allowed(Some("@bot:test"), "@bot:test", "@bot:test"));
        assert!(allowed(Some("@alice:test"), "@alice:test", "@bot:test"));
    }

    #[test]
    fn matrix_typing_wire_lease_exceeds_renewal() {
        assert!(super::TYPING_LEASE > super::TYPING_RENEWAL * 2);
        assert_eq!(
            serde_json::to_value(super::turn_typing(true)).unwrap(),
            serde_json::json!({"typing": true, "timeout": 10000})
        );
        assert_eq!(
            serde_json::to_value(super::turn_typing(false)).unwrap(),
            serde_json::json!({"typing": false})
        );
    }

    #[tokio::test]
    async fn matrix_typing_renews_and_cancels_when_claim_released() {
        use chaz_core::session::{Session, TurnRequestId};
        use chaz_core::types::ConversationId;
        use eidetica::backend::database::InMemory;
        use eidetica::{Instance, NewAccount};

        let (_instance, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("typing-test", "test-password"),
        )
        .await
        .unwrap();
        let key = user.get_default_key().unwrap();
        let db = user
            .create_database(eidetica::crdt::Doc::new(), &key)
            .await
            .unwrap();
        let mut session = Session::new(ConversationId(db.root_id().to_string()), db).await;
        let mut sent = Vec::new();
        let mut typing = false;
        let attempt = session
            .start_turn_attempt(TurnRequestId::parse("message"))
            .await
            .unwrap();
        for _ in 0..2 {
            let active = !Session::active_turn_attempts(session.database())
                .await
                .unwrap()
                .is_empty();
            super::update_typing(&mut typing, active, |state| {
                sent.push(state);
                async { Ok::<(), ()>(()) }
            })
            .await
            .unwrap();
        }
        session.complete_turn_attempt(&attempt, None).await.unwrap();
        let active = !Session::active_turn_attempts(session.database())
            .await
            .unwrap()
            .is_empty();
        super::update_typing(&mut typing, active, |state| {
            sent.push(state);
            async { Ok::<(), ()>(()) }
        })
        .await
        .unwrap();
        assert_eq!(sent, [true, true, false]);
        assert!(!typing);
        let result = super::update_typing(&mut typing, true, |_| async { Err::<(), _>(()) }).await;
        assert!(result.is_err());
        assert!(
            !typing,
            "a failed Matrix request must be retried on the next tick"
        );
    }
    use super::{MATRIX_MESSAGE_LIMIT, is_transient_matrix_send_error};
    use chaz_core::bridge::outbound::chunk_message_bytes as chunk_message;
    use matrix_sdk::{Error as MatrixSdkError, HttpError};
    use ruma::api::{
        client::uiaa::UiaaResponse,
        error::{
            Error as RumaApiError, ErrorBody, ErrorKind, FromHttpResponseError, StandardErrorBody,
        },
    };
    use ruma::events::room::message::{MessageFormat, MessageType, RoomMessageEventContent};

    /// Build a `matrix_sdk::Error` shaped exactly as the SDK surfaces a
    /// homeserver error response: `Http(Api(Server(MatrixError)))` carrying the
    /// given status. Built from real ruma types so an SDK upgrade that reshapes
    /// these enums breaks this suite instead of silently un-pinning the retry
    /// classification.
    fn matrix_api_error(status: reqwest::StatusCode) -> MatrixSdkError {
        let ruma_error = RumaApiError::new(
            status,
            ErrorBody::Standard(StandardErrorBody::new(
                ErrorKind::Unknown,
                "synthesized homeserver error".to_owned(),
            )),
        );
        MatrixSdkError::Http(Box::new(HttpError::Api(Box::new(
            FromHttpResponseError::Server(UiaaResponse::MatrixError(ruma_error)),
        ))))
    }

    #[test]
    fn matrix_chunks_are_transport_sized_and_lossless() {
        let body = "🦀".repeat(MATRIX_MESSAGE_LIMIT / 4 + 1);
        let chunks = chunk_message(&body, MATRIX_MESSAGE_LIMIT);
        assert_eq!(chunks.len(), 2);
        assert!(
            chunks
                .iter()
                .all(|chunk| chunk.len() <= MATRIX_MESSAGE_LIMIT)
        );
        assert_eq!(chunks.concat(), body);
    }

    #[test]
    fn markdown_spans_crossing_chunks_render_independently() {
        let body = format!(
            "```rust\n{}\n```",
            "x".repeat(MATRIX_MESSAGE_LIMIT - "```rust\n".len())
        );
        let chunks = chunk_message(&body, MATRIX_MESSAGE_LIMIT);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks.concat(), body);

        // Matrix receives separate events, so its Markdown parser sees an
        // unclosed fence in the first event and its close in the second.
        let rendered: Vec<_> = chunks
            .iter()
            .map(RoomMessageEventContent::text_markdown)
            .collect();
        match &rendered[0].msgtype {
            MessageType::Text(text) => {
                assert_eq!(text.body, chunks[0]);
                let formatted = text
                    .formatted
                    .as_ref()
                    .expect("unclosed fence opener renders as HTML");
                assert_eq!(formatted.format, MessageFormat::Html);
                assert_eq!(
                    formatted.body,
                    "<pre><code class=\"language-rust\"></code></pre>\n"
                );
            }
            _ => panic!("text_markdown must produce a text event"),
        }
        match &rendered[1].msgtype {
            MessageType::Text(text) => {
                assert_eq!(text.body, chunks[1]);
                // The stray closing fence does not extend chunk 1's code
                // block; the x's render as a paragraph and the fence as an
                // empty code block. Pinned to current ruma output.
                let formatted = text
                    .formatted
                    .as_ref()
                    .expect("stray closing fence renders as HTML");
                assert_eq!(formatted.format, MessageFormat::Html);
                assert_eq!(
                    formatted.body,
                    format!(
                        "<p>{}</p>\n<pre><code></code></pre>\n",
                        "x".repeat(MATRIX_MESSAGE_LIMIT - "```rust\n".len())
                    )
                );
            }
            _ => panic!("text_markdown must produce a text event"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn encrypted_image_upload_refuses_proxy_413_and_retries_rate_limits() {
        use chaz_core::bridge::matrix_image::ImageRefused;

        let html = b"<html>Payload too large</html>";
        let proxy_error = RumaApiError::new(
            reqwest::StatusCode::PAYLOAD_TOO_LARGE,
            ErrorBody::NotJson {
                bytes: html.as_slice().to_vec().into(),
                deserialization_error: serde_json::from_slice::<serde_json::Value>(html)
                    .unwrap_err()
                    .into(),
            },
        );
        let proxy_error = MatrixSdkError::Http(Box::new(HttpError::Api(Box::new(
            FromHttpResponseError::Server(UiaaResponse::MatrixError(proxy_error)),
        ))));
        assert!(super::classify_image_upload_error(proxy_error).is::<ImageRefused>());
        for status in [
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            reqwest::StatusCode::BAD_GATEWAY,
        ] {
            assert!(
                super::classify_image_upload_error(matrix_api_error(status)).is::<MatrixSdkError>()
            );
        }
    }

    #[test]
    fn homeserver_overload_statuses_are_transient() {
        for status in [429, 503, 504] {
            assert!(
                is_transient_matrix_send_error(&matrix_api_error(
                    reqwest::StatusCode::from_u16(status).expect("valid status"),
                )),
                "status {status} should be transient"
            );
        }
    }

    #[test]
    fn permanent_http_statuses_are_not_transient() {
        for status in [400, 401, 403, 404, 500, 502] {
            assert!(
                !is_transient_matrix_send_error(&matrix_api_error(
                    reqwest::StatusCode::from_u16(status).expect("valid status"),
                )),
                "status {status} should be permanent"
            );
        }
    }

    #[test]
    fn an_error_outside_the_http_layer_is_permanent() {
        assert!(!is_transient_matrix_send_error(
            &MatrixSdkError::AuthenticationRequired
        ));
    }

    #[tokio::test]
    async fn a_reqwest_connect_error_is_transient() {
        // `reqwest::Error` has no public constructor, so the connect arm can
        // only be pinned with a real failed request; nothing listens on port 1
        // and the refusal is immediate even inside the Nix sandbox.
        let client = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
            .expect("test client");
        let error = client.get("http://127.0.0.1:1/").send().await.unwrap_err();
        let error = MatrixSdkError::Http(Box::new(HttpError::Reqwest(error)));
        assert!(is_transient_matrix_send_error(&error));
        #[cfg(unix)]
        assert!(super::classify_image_upload_error(error).is::<MatrixSdkError>());
    }

    #[tokio::test]
    async fn a_reqwest_request_timeout_is_transient() {
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::method("GET"))
            .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(1)))
            .mount(&server)
            .await;
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(100))
            .build()
            .expect("test client");
        let error = client
            .get(server.uri())
            .send()
            .await
            .expect_err("a stalled send must hit the request timeout");
        assert!(
            error.is_timeout(),
            "expected a request timeout, got: {error:?}"
        );
        assert!(!error.is_connect(), "must exercise the timeout-only arm");
        let error = MatrixSdkError::Http(Box::new(HttpError::Reqwest(error)));
        assert!(is_transient_matrix_send_error(&error));
    }

    #[tokio::test]
    async fn other_reqwest_transport_errors_stay_permanent() {
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Redirect-policy failures must not consume the transient retry budget.
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::method("GET"))
            .respond_with(ResponseTemplate::new(302).insert_header("Location", "/elsewhere"))
            .mount(&server)
            .await;
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::limited(0))
            .build()
            .expect("test client");
        let error = client
            .get(server.uri())
            .send()
            .await
            .expect_err("a denied redirect must fail the request");
        assert!(
            error.is_redirect(),
            "expected a redirect error, got: {error:?}"
        );
        let error = MatrixSdkError::Http(Box::new(HttpError::Reqwest(error)));
        assert!(!is_transient_matrix_send_error(&error));
    }
}
