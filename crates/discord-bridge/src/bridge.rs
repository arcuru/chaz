//! The Discord bridge: a bidirectional translator between one Discord
//! channel and its eidetica session DB, written entirely against the
//! `chaz_core` bridge SDK.
//!
//! Inbound (`EventHandler::message`): gate the message, resolve (or create) the
//! channel→session binding through the registry — which binds the channel into
//! the session DB, attaches the owning agent as host, and exposes the session
//! on this bridge — then stamp an inbound entry via
//! [`chaz_core::bridge::inbound_user_entry`]. The bridge never runs the agent;
//! the daemon, watching the exposed session, does.
//!
//! Outbound: [`chaz_core::bridge::delivery`] installs a durable reconciler
//! that converges the channel to DB state; the only Discord-specific part is
//! the `send` closure (`ChannelId::send_message` with an enforced nonce). The
//! reconcile rule, persisted per-channel progress, retry schedule, and the
//! `[guest]` prefixing all live in the lib — the same code the Matrix bridge
//! runs.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chaz_core::backends::BackendManager;
use chaz_core::bridge::delivery::{DeliveryBinding, DeliveryReconciler, DeliveryStore};
use chaz_core::bridge::outbound::{
    chunk_message_chars, is_transient_outbound_status, retry_outbound_chunk,
};
use chaz_core::bridge::process::OutboundScope;
use chaz_core::bridge::{ApprovalDecision, Bridge, inbound_user_entry};
use chaz_core::commands::{
    self, Command, CommandContext, CommandOutcome, ExtensionsAction, Parsed,
};
use chaz_core::config::Config;
use chaz_core::hosted_index::DbEntry;
use chaz_core::security::SecretStore;
use chaz_core::server::Server;
use chaz_core::session::Session;
use chaz_core::types::ConversationId;

use serenity::async_trait;
use serenity::builder::CreateMessage;
use serenity::http::Http;
use serenity::model::channel::{Message, Nonce, Reaction, ReactionType};
use serenity::model::gateway::Ready;
use serenity::model::id::{ChannelId, MessageId, UserId};
use serenity::prelude::*;

use tokio::sync::{Mutex, watch};
use tracing::{error, info};

use crate::credentials::DiscordCredentials;

/// A standalone Discord bridge bound to one login/agent. Credentials are
/// resolved (out of the bridge's own `BridgeDb`) before this is built; the
/// `login_id` / `owning_agent` pointer fields come from the bridge config.
pub struct DiscordBridge {
    pub login_id: String,
    pub owning_agent: String,
    pub creds: DiscordCredentials,
    pub config: Config,
    pub secrets: SecretStore,
    scope: OutboundScope,
}

impl DiscordBridge {
    pub fn new(
        login_id: String,
        owning_agent: String,
        creds: DiscordCredentials,
        config: Config,
        secrets: SecretStore,
        scope: OutboundScope,
    ) -> Self {
        Self {
            login_id,
            owning_agent,
            creds,
            config,
            secrets,
            scope,
        }
    }
}

impl Bridge for DiscordBridge {
    async fn run(self, server: Arc<Server>) -> anyhow::Result<()> {
        let token = self.creds.bot_token.clone();

        // MESSAGE_CONTENT is privileged — it must also be toggled on in the
        // Discord developer portal for the bot, or message bodies arrive empty.
        let intents = GatewayIntents::GUILD_MESSAGES
            | GatewayIntents::DIRECT_MESSAGES
            | GatewayIntents::MESSAGE_CONTENT
            | GatewayIntents::GUILD_MESSAGE_REACTIONS
            | GatewayIntents::DIRECT_MESSAGE_REACTIONS;

        let handler = Handler {
            scope: self.scope.clone(),
            server,
            login_id: self.login_id.clone(),
            owning_agent: self.owning_agent.clone(),
            secrets: self.secrets.clone(),
            config: self.config.clone(),
            allowed_users: self.creds.allowed_users.clone(),
            attached: Arc::new(Mutex::new(HashMap::new())),
            seen_messages: Arc::new(Mutex::new(HashSet::new())),
            message_counts: Arc::new(Mutex::new(HashMap::new())),
            // No timeout here: the daemon owns the clock and stamps each
            // request with its own deadline.
            pending: Arc::default(),
            bot_id: Arc::new(Mutex::new(None)),
        };

        let mut client = tokio::select! {
            biased;
            () = self.scope.stopped() => return Ok(()),
            client = Client::builder(&token, intents).event_handler(Gateway(Arc::new(handler))) => client?,
        };

        info!(
            login_id = %self.login_id,
            agent = %self.owning_agent,
            "Starting Discord bridge"
        );
        let shard_manager = client.shard_manager.clone();
        tokio::select! {
            biased;
            () = self.scope.stopped() => {
                info!("Discord bridge received shutdown signal");
                shard_manager.shutdown_all().await;
                Ok(())
            }
            result = client.start() => {
                result?;
                Ok(())
            }
        }
    }
}

/// Channels with outbound delivery installed, keyed by
/// `(channel, session_db_id)` — the binding delivery progress is persisted
/// under — and the reconciler owning each one's progress.
type AttachedChannels = Arc<Mutex<HashMap<(String, String), Arc<DeliveryReconciler>>>>;

/// All shared state the serenity event loop needs. serenity gives each handler
/// method an owned `Context` (with `ctx.http` for sends) but no per-callback
/// capture, so everything lives here behind `Arc`/`Clone`.
struct Handler {
    scope: OutboundScope,
    server: Arc<Server>,
    login_id: String,
    owning_agent: String,
    secrets: SecretStore,
    config: Config,
    allowed_users: HashSet<u64>,
    attached: AttachedChannels,
    /// Message ids already ingested this process. The gateway replays messages
    /// when the connection is resumed, and a replay must not write the inbound
    /// entry a second time or re-run a `!chaz approve` against a later prompt.
    seen_messages: Arc<Mutex<HashSet<MessageId>>>,
    /// Messages each Discord user has spent against `message_limit`, counted
    /// for the life of the process.
    message_counts: Arc<Mutex<HashMap<u64, u64>>>,
    /// Posted tool-approval prompts awaiting a reaction/command, keyed by the
    /// prompt message id.
    pending: PendingApprovals,
    /// This bot's user id, learned in `ready` — used to ignore its own seed
    /// reactions on approval prompts.
    bot_id: Arc<Mutex<Option<UserId>>>,
}

impl Handler {
    /// Resolve this login's owning agent to a [`DbEntry`]. `None` when the
    /// agent isn't hosted/synced yet.
    fn owning_agent_entry(&self) -> Option<DbEntry> {
        self.server.agent_index().find_by_name(&self.owning_agent)
    }

    /// Inbound path, fallible so the trait method can log uniformly. Returns
    /// `Ok(())` for ignored messages (bot/self/not-allowed).
    async fn handle_message(
        self: &Arc<Self>,
        http: &Arc<Http>,
        msg: &Message,
    ) -> anyhow::Result<()> {
        // Never react to bots (covers our own messages and other integrations).
        if msg.author.bot {
            return Ok(());
        }
        // Gateway redelivery: everything below this point either writes to the
        // session DB or resolves an approval, and neither is idempotent.
        if !first_delivery(&self.seen_messages, msg.id).await {
            return Ok(());
        }
        // Allow-list, when configured.
        if !self.allowed_users.is_empty() && !self.allowed_users.contains(&msg.author.id.get()) {
            return Ok(());
        }

        // Command channel: `!chaz` followed by a word boundary. A bare `!chazfoo`
        // is a plain message, not a command.
        if let Some(inner) = msg
            .content
            .trim_start()
            .strip_prefix("!chaz")
            .and_then(|r| {
                (r.is_empty() || r.starts_with(char::is_whitespace)).then(|| r.trim().to_string())
            })
        {
            return self.handle_command(http, msg, &inner).await;
        }

        // Per-user quota, the same `message_limit` the Matrix bridge enforces:
        // without it a single chatty channel can grow the session DB without
        // bound. Commands are exempt, as they are on Matrix.
        if let Some(limit) = charge_message_quota(
            &self.message_counts,
            msg.author.id.get(),
            self.config.message_limit,
        )
        .await
        {
            error!(user = %msg.author.id, "Discord user is over their message limit of {limit}");
            if let Some(result) = until_fenced(
                self.scope.receiver(),
                msg.channel_id.say(
                    http,
                    format!(
                        "!chaz Error: you have used up your message limit of {limit} messages."
                    ),
                ),
            )
            .await
            {
                result?;
            }
            return Ok(());
        }

        self.record_message(http.clone(), msg).await
    }

    // Creation can write long before add_entry. Admit the whole operation
    // once, not just the delivery registration inside it.
    async fn record_message(
        self: &Arc<Self>,
        http: Arc<Http>,
        msg: &Message,
    ) -> anyhow::Result<()> {
        let Some(agent_entry) = self.owning_agent_entry() else {
            error!(
                owning_agent = %self.owning_agent,
                "Owning agent not hosted; dropping Discord message"
            );
            return Ok(());
        };
        let channel_id = msg.channel_id;
        let channel = channel_id.get().to_string();
        let entry = inbound_user_entry(
            "discord",
            &self.login_id,
            &channel,
            &msg.author.name,
            msg.author.global_name.clone(),
            &msg.content,
            Some(msg.id.get().to_string()),
        );
        let handler = self.clone();
        self.scope
            .register(observe_inbound("record message", async move {
                let (id, db) = handler.channel_session(&agent_entry, &channel).await?;
                handler.attach_once(http, channel_id, &db, &id.0).await?;
                Session::try_new(id, db).await?.add_entry(entry).await?;
                Ok(())
            }))
            .await
    }

    async fn channel_session(
        &self,
        agent: &DbEntry,
        channel: &str,
    ) -> anyhow::Result<(ConversationId, eidetica::Database)> {
        self.server
            .registry()
            .get_or_create_channel_session(
                agent,
                &self.login_id,
                "discord",
                &self.login_id,
                channel,
            )
            .await
    }

    /// Install durable outbound delivery for `(channel, session)` exactly once
    /// per process. The reconcile rule and persisted progress live in
    /// `chaz_core`; the only Discord-specific part is the send closure, which
    /// posts each chunk under its stable nonce with enforcement on, so Discord
    /// collapses a chunk repeated after a lost acknowledgement within its
    /// deduplication window.
    async fn attach_once(
        &self,
        http: Arc<Http>,
        channel_id: ChannelId,
        session_db: &eidetica::Database,
        session_db_id: &str,
    ) -> anyhow::Result<()> {
        let key = (channel_id.get().to_string(), session_db_id.to_string());
        // Both callers already hold a generation permit. Don't require a
        // second admission to finish a write after the gateway closes.
        let mut attached = tokio::select! {
            biased;
            () = self.scope.stopped() => return Ok(()),
            attached = self.attached.lock() => attached,
        };
        if attached.contains_key(&key) {
            return Ok(());
        }
        let binding = DeliveryBinding::new("discord", &self.login_id, &key.0, session_db_id);
        let store = DeliveryStore::new(self.server.registry().chaz_peer().clone());
        let scope = self.scope.clone();
        // Same session DB, two watchers: deliver agent replies, and surface
        // tool-approval prompts the daemon proxied here.
        attach_approval_watcher(
            session_db,
            http.clone(),
            channel_id,
            self.pending.clone(),
            scope.clone(),
        )
        .await?;
        let reconciler = DeliveryReconciler::attach_scoped(
            scope.clone(),
            session_db.clone(),
            store,
            binding,
            self.server.agents_arc(),
            self.owning_agent.clone(),
            |body| chunk_message_chars(body, DISCORD_MESSAGE_LIMIT),
            move |chunk| {
                Box::pin(send_chunk(
                    scope.receiver(),
                    http.clone(),
                    channel_id,
                    chunk,
                ))
            },
        )
        .await?;
        info!(session_db_id = %key.1, "Discord outbound delivery installed");
        attached.insert(key, reconciler);
        Ok(())
    }

    /// On connect, reattach every Discord channel already bound to this login
    /// so the daemon's scheduled output is delivered with no inbound trigger.
    /// Discovered by walking the owning agent's session registry — the sessions
    /// exposed on this bridge — and reading each session's bindings. Mirrors
    /// the Matrix bridge's startup reattach.
    async fn reattach_existing_channels(self: &Arc<Self>, http: Arc<Http>) {
        let Some(agent_entry) = self.owning_agent_entry() else {
            info!("Owning agent not hosted yet; skipping startup reattach");
            return;
        };
        let agent_db = match self
            .server
            .registry()
            .open_agent_db(&agent_entry.db_id, None)
            .await
        {
            Ok(Some(db)) => db,
            _ => {
                info!("Owning agent DB not openable yet; skipping startup reattach");
                return;
            }
        };
        let refs = agent_db.list_session_refs().await.unwrap_or_default();
        for r in refs {
            if !r.exposed_on.iter().any(|b| b == &self.login_id) {
                continue;
            }
            let Ok((_c, db)) = self.server.registry().open_session(&r.session_db_id).await else {
                continue;
            };
            let bindings = chaz_core::session::transport_bindings(&db)
                .await
                .unwrap_or_default();
            for (transport, chan_login, channel) in bindings {
                if transport != "discord" || chan_login != self.login_id {
                    continue;
                }
                if let Err(e) = self
                    .reattach_channel(http.clone(), &channel, &r.session_db_id)
                    .await
                {
                    error!(channel = %channel, "Failed to reattach Discord channel: {e}");
                }
            }
        }
    }

    /// Install the response-delivery reconciler for an already-bound channel
    /// (no inbound entry, no agent run — the daemon runs the agent).
    async fn reattach_channel(
        self: &Arc<Self>,
        http: Arc<Http>,
        channel: &str,
        session_db_id: &str,
    ) -> anyhow::Result<()> {
        let channel_id = ChannelId::new(channel.parse::<u64>()?);
        let handler = self.clone();
        let id = session_db_id.to_owned();
        self.scope
            .register(observe_inbound("reattach channel", async move {
                let (_, db) = handler.server.registry().open_session(&id).await?;
                handler.attach_once(http, channel_id, &db, &id).await
            }))
            .await
    }

    /// Handle a `!chaz <inner>` command. The view-local `help` verb is checked
    /// first; everything else normalizes to `/<inner>` and runs through the
    /// shared parser/dispatch — the same grammar Matrix and the TUI use.
    async fn handle_command(
        self: &Arc<Self>,
        http: &Http,
        msg: &Message,
        inner: &str,
    ) -> anyhow::Result<()> {
        let verb = inner.split_whitespace().next().unwrap_or("");
        if verb.is_empty() || verb == "help" {
            if let Some(result) =
                until_fenced(self.scope.receiver(), msg.channel_id.say(http, help_text())).await
            {
                result?;
            }
            return Ok(());
        }
        if verb == "approve" || verb == "deny" {
            return resolve_pending_approval(
                &self.scope,
                http,
                msg.channel_id,
                &self.pending,
                msg.author.id.to_string(),
                verb == "approve",
            )
            .await;
        }

        // Shared vocabulary: `!chaz <rest>` → `/<rest>`.
        let slash = format!("/{inner}");
        let outcome = match commands::parse(&slash) {
            Parsed::Command(cmd) => self.dispatch_shared(cmd, msg.channel_id).await?,
            Parsed::Usage(usage) => CommandOutcome::Text(usage),
            // Unreachable: `slash` always has a leading `/`.
            Parsed::NotCommand => return Ok(()),
        };
        self.render_outcome(http, msg.channel_id, outcome).await;
        Ok(())
    }

    /// Run a parsed shared command against this channel's session.
    async fn dispatch_shared(
        self: &Arc<Self>,
        cmd: Command,
        channel_id: ChannelId,
    ) -> anyhow::Result<CommandOutcome> {
        let channel = channel_id.get().to_string();
        let Some(agent_entry) = self.owning_agent_entry() else {
            return Ok(CommandOutcome::Error(format!(
                "owning agent '{}' is not hosted yet",
                self.owning_agent
            )));
        };
        let handler = self.clone();
        let binding = observe_inbound("bind command channel", async move {
            handler.channel_session(&agent_entry, &channel).await
        });
        // Keep one admission across binding and a durable command's writes.
        // In particular, renaming commits the alias before updating metadata.
        if drains_shared_command(&cmd) {
            let handler = self.clone();
            return self
                .scope
                .register(async move {
                    let (_, db) = binding.await?;
                    Ok(handler.run_shared(cmd, db).await)
                })
                .await;
        }

        // Even a read-only command can create a binding, but its dispatch
        // (and every Discord reply) remains owned by the fenced callback.
        let (_, db) = self.scope.register(binding).await?;
        Ok(self.run_shared(cmd, db).await)
    }

    async fn run_shared(&self, cmd: Command, session_db: eidetica::Database) -> CommandOutcome {
        let session_db_id = session_db.root_id().to_string();
        let backend = BackendManager::new(&self.config.backends, self.secrets.clone());
        let meta = chaz_core::session::read_meta_from_db(&session_db).await;
        let agent = self
            .server
            .registry()
            .resolve_agent(&session_db_id, None, self.server.agent_index())
            .await;
        let ctx = CommandContext {
            server: &self.server,
            secrets: &self.secrets,
            backend: &backend,
            session_db_id: &session_db_id,
            session_db: &session_db,
            current_agent: agent.as_ref().map_or("", |agent| agent.name.as_str()),
            session_name: meta.name.as_deref(),
        };
        commands::dispatch(cmd, &ctx).await
    }

    /// Render a [`CommandOutcome`] to the channel.
    async fn render_outcome(&self, http: &Http, channel_id: ChannelId, outcome: CommandOutcome) {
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
                "!chaz Channel↔session binding is fixed per channel on Discord.".to_string()
            }
            CommandOutcome::Quit => return,
        };
        if let Some(Err(e)) = until_fenced(self.scope.receiver(), channel_id.say(http, text)).await
        {
            error!("Failed to send command response: {e}");
        }
    }
}

/// Local mutations that can finish without waiting for another peer or an
/// executor. Keep remote imports, executor result waits, and open-ended
/// extension dispatch out of the drain until their writes can be separated.
fn drains_shared_command(cmd: &Command) -> bool {
    matches!(
        cmd,
        Command::NewSession(_)
            | Command::NameSession(_)
            | Command::ClearSessionName
            | Command::DescribeSession(_)
            | Command::ClearSessionDescription
            | Command::Share
            | Command::SessionUnshare
            | Command::Stop
            | Command::AgentAdd(_)
            | Command::AgentRemove(_)
            | Command::AgentUpdatePin(_)
            | Command::AgentSetHost(_)
            | Command::AgentSetBurst(_)
            | Command::AgentNew { .. }
            | Command::AgentShare(_)
            | Command::AgentDelete(_)
            | Command::AgentUnshare(_)
            | Command::AgentSet { .. }
            | Command::AgentReload(_)
            | Command::AgentProject(_)
            | Command::AgentInvite { .. }
            | Command::AgentRevokePeer { .. }
            | Command::AgentRehost { .. }
            | Command::SharingApprove(_)
            | Command::SharingReject(_)
            | Command::Extensions(
                ExtensionsAction::MigrateSettings
                    | ExtensionsAction::Add(..)
                    | ExtensionsAction::Remove(..)
                    | ExtensionsAction::Set { .. }
                    | ExtensionsAction::Reset { .. }
            )
            | Command::Model(Some(_))
            | Command::AgentModel { .. }
            | Command::Role(Some(_))
            | Command::SetBackend { .. }
    )
}

fn is_transient_discord_send_error(error: &serenity::Error) -> bool {
    match error {
        serenity::Error::Http(http) => match http {
            serenity::http::HttpError::Request(error) => error.is_connect() || error.is_timeout(),
            _ => http
                .status_code()
                .is_some_and(|status| is_transient_outbound_status(status.as_u16())),
        },
        _ => false,
    }
}

// Run inside the parent task: Serenity may drop the only observer of the join.
// Storage errors can contain user data; expose only the failed operation.
fn observe_inbound<T>(
    operation: &'static str,
    work: impl Future<Output = anyhow::Result<T>>,
) -> impl Future<Output = anyhow::Result<T>> {
    // Keep the large session setup future off the callback's stack during handoff.
    let work = Box::pin(work);
    async move {
        work.await.map_err(|_| {
            error!(operation, "Discord inbound operation failed");
            anyhow::anyhow!("Discord inbound operation failed: {operation}")
        })
    }
}

/// Record `id` as handled, reporting whether this is its first delivery.
///
/// serenity replays gateway events when a dropped connection is resumed, so the
/// same message can arrive more than once. The inbound path is not idempotent —
/// it appends a session entry, and a replayed `!chaz approve` would resolve
/// whatever prompt is pending *now* rather than the one it answered — so a
/// replay is dropped here.
async fn first_delivery(seen: &Mutex<HashSet<MessageId>>, id: MessageId) -> bool {
    seen.lock().await.insert(id)
}

/// Spend one message from `user`'s `message_limit` quota.
///
/// Returns `None` when the message is within the cap — which also counts it —
/// and `Some(limit)` once the user has spent the cap, so the caller can name
/// the number it reports back to the channel. An unset limit never rejects.
async fn charge_message_quota(
    counts: &Mutex<HashMap<u64, u64>>,
    user: u64,
    limit: Option<u64>,
) -> Option<u64> {
    let limit = limit?;
    let mut counts = counts.lock().await;
    let spent = counts.entry(user).or_insert(0);
    if *spent < limit {
        *spent += 1;
        return None;
    }
    Some(limit)
}

/// Help text for `!chaz help` — the shared `/`-vocabulary plus the Discord-local
/// verbs, listed under the `!chaz ` prefix this transport uses.
fn help_text() -> String {
    [
        "**chaz commands** (prefix with `!chaz `):",
        "",
        "`sessions` · `info` · `print` · `compact` · `name [<alias>]` — session ops",
        "`agents` · `agent <add|remove|host|new|delete|share|import|set|reload|invite|rehost> …` — living agents",
        "`model [<id>|<agent> <id>]` · `role [<name> [prompt]]` · `backend <name> <url> <key>` · `backends` — LLM config",
        "`extensions <list|add|remove|settings|set> …` — per-session extensions",
        "`channels` — channels bound to this session",
        "",
        "In a channel the bot watches, just talk — no prefix needed.",
    ]
    .join("\n")
}

// ---------------------------------------------------------------------------
// Tool-approval relay over the session DB.
//
// The dumb bridge runs no agent, so an approval request arrives as an
// `ApprovalRequest` entry the daemon's proxy writes into the (synced) session
// DB. The watcher posts each new request to its channel with seeded ✅/❌/⏭️
// reactions; a human's reaction (or `!chaz approve`/`deny`) writes an
// `ApprovalDecision` entry back, which syncs to the daemon and unblocks the
// runtime. The bridge holds no oneshot — the session DB is the whole channel.
// ---------------------------------------------------------------------------

/// What a posted approval prompt resolves: the session DB to write the decision
/// into, the request it answers, and the channel (so a `!chaz approve` command
/// resolves the right channel's oldest pending prompt).
#[derive(Clone)]
struct PendingApproval {
    session_db: eidetica::Database,
    request_id: String,
    channel_id: ChannelId,
    /// Post order, so an untargeted `!chaz approve` answers the prompt the
    /// channel has had open longest rather than an arbitrary map entry.
    seq: u64,
}

/// The posted prompts awaiting an answer.
#[derive(Default)]
struct ApprovalRelay {
    slots: Mutex<HashMap<MessageId, PendingApproval>>,
    // Serialize check/write across text and reactions without blocking timeout removal.
    decisions: Mutex<()>,
}
type PendingApprovals = Arc<ApprovalRelay>;

const APPROVAL_WRITE_FAILED: &str =
    "Could not confirm that decision. If the prompt is still open, retry by reacting to it.";

impl ApprovalRelay {
    async fn decide(
        self: &Arc<Self>,
        scope: &OutboundScope,
        channel_id: ChannelId,
        message_id: Option<MessageId>,
        approver: String,
        decision: ApprovalDecision,
    ) -> anyhow::Result<Option<&'static str>> {
        // Bind before registration, without removing anything. Cancellation or
        // fencing before spawn leaves the slot intact. Only the parent consumes it.
        let target = {
            let slots = self.slots.lock().await;
            match message_id {
                Some(id) => slots
                    .get(&id)
                    .filter(|p| p.channel_id == channel_id)
                    .map(|p| (id, p.seq)),
                None => chaz_core::bridge::oldest_pending(
                    slots
                        .iter()
                        .map(|(id, p)| ((*id, p.seq), p.channel_id, p.seq)),
                    &channel_id,
                ),
            }
        };
        let relay = self.clone();
        scope
            .register(async move {
                let text = message_id.is_none();
                let Some((id, seq)) = target else {
                    return Ok(text.then_some("No pending approval requests"));
                };
                let _guard = relay.decisions.lock().await;
                let req = relay
                    .slots
                    .lock()
                    .await
                    .get(&id)
                    .filter(|p| p.seq == seq)
                    .cloned();
                let Some(req) = req else {
                    return Ok(text.then_some("That approval is no longer pending"));
                };
                let approve = matches!(decision, ApprovalDecision::Approve);
                let Ok(already) =
                    write_approval_decision(&req.session_db, &approver, &req.request_id, decision)
                        .await
                else {
                    // Never reinsert: the timeout watcher may have retired this prompt.
                    error!("Failed to record Discord approval decision");
                    return Ok(Some(APPROVAL_WRITE_FAILED));
                };
                let mut slots = relay.slots.lock().await;
                if slots.get(&id).is_some_and(|p| p.seq == seq) {
                    slots.remove(&id);
                }
                Ok(match already {
                    Some(ApprovalDecision::TimedOut) => {
                        Some("⌛ That approval had already expired — the tool was not run")
                    }
                    Some(_) => text.then_some("That approval had already been answered"),
                    None if !text => None,
                    None if approve => Some("✅ Approved"),
                    None => Some("❌ Denied"),
                })
            })
            .await
    }
}

/// Stamps [`PendingApproval::seq`]. Process-wide: prompts from every channel
/// share one order, and only their relative order matters.
static NEXT_PROMPT_SEQ: AtomicU64 = AtomicU64::new(0);

/// Render the approval prompt a human reacts to. The window comes off the
/// request itself, so the channel is told how long it has without this process
/// knowing anything about the daemon's configuration.
fn approval_body(req: &chaz_core::bridge::ApprovalRequestPayload) -> String {
    format!(
        "🔒 **Tool approval required**\n\n\
         **Tool:** `{}`\n\
         **Risk:** {}\n\
         **Args:** `{}`\n\
         **Expires:** {}\n\n\
         React: ✅ approve · ❌ deny · ⏭️ approve all\n\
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
) -> anyhow::Result<Option<ApprovalDecision>> {
    let sid = session_db.root_id().to_string();
    let mut session = Session::try_new(ConversationId(sid), session_db.clone()).await?;
    if let Some(already) = chaz_core::bridge::existing_decision(session.entries(), request_id) {
        info!(%request_id, ?already, "Request already resolved; not writing this answer");
        return Ok(Some(already));
    }
    session
        .add_entry(chaz_core::bridge::approval_decision_entry(
            approver, request_id, decision,
        ))
        .await?;
    Ok(None)
}

/// Drop the posted prompt for a request the daemon has given up on, and tell
/// the channel which tool it was.
///
/// The daemon owns the clock and has already written the `TimedOut` decision;
/// this only renders it, the same way the watcher renders the request itself.
async fn announce_timeout(
    gate: watch::Receiver<bool>,
    pending: &PendingApprovals,
    http: &Http,
    channel_id: ChannelId,
    req: &chaz_core::bridge::ApprovalRequestPayload,
) -> Option<()> {
    // Only the HTTP request belongs inside the per-poll watch borrow.
    pending
        .slots
        .lock()
        .await
        .retain(|_, p| p.request_id != req.request_id);
    until_fenced(
        gate,
        channel_id.say(
            http,
            format!(
                "⌛ Tool approval for `{}` expired with no answer — not approved",
                req.tool_name
            ),
        ),
    )
    .await
    .map(|_| ())
}

/// Install a per-session watcher that posts each new `ApprovalRequest` entry to
/// `channel_id` (seeding the ✅/❌/⏭️ reactions) and records it in `pending` so
/// a reaction/command can resolve it.
///
/// Renders only requests with no decision yet, not past their deadline, and not
/// already posted this process (`seen`); a failed post is left unseen so the
/// next session write retries it. Also posts a notice for each request the
/// daemon has timed out. Never commits to the session tree (the decision is
/// written later from the reaction handler, or by the daemon itself on expiry),
/// so it is safe inside `on_write`.
async fn attach_approval_watcher(
    session_db: &eidetica::Database,
    http: Arc<Http>,
    channel_id: ChannelId,
    pending: PendingApprovals,
    scope: OutboundScope,
) -> anyhow::Result<()> {
    let sid = session_db.root_id().to_string();
    let seen: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let announced: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let db = session_db.clone();
    // This watcher handles new requests and timeouts, not a replay of old
    // announcements when joining a channel again.
    let baseline = session_db.snapshot().await?;
    session_db
        .on_write(move |latest, _| {
            let changed = latest != &baseline;
            let http = http.clone();
            let pending = pending.clone();
            let seen = seen.clone();
            let announced = announced.clone();
            let sid = sid.clone();
            let db = db.clone();
            let scope = scope.clone();
            Box::pin(async move {
                if !changed {
                    return Ok(());
                }
                let Some(_active) = scope.enter().await else {
                    return Ok(());
                };
                while_open(scope.receiver(), async {
                    let session = Session::new(ConversationId(sid.clone()), db.clone()).await;
                    let mut seen = seen.lock().await;
                    let requests =
                        chaz_core::bridge::unrendered_approval_requests(session.entries(), &seen);
                    for req in requests {
                        seen.insert(req.request_id.clone());
                        let Some(result) = until_fenced(
                            scope.receiver(),
                            channel_id.say(&http, approval_body(&req)),
                        )
                        .await
                        else {
                            return;
                        };
                        match result {
                            Ok(posted) => {
                                for e in ["✅", "❌", "⏭️"] {
                                    if until_fenced(
                                        scope.receiver(),
                                        posted.react(&http, ReactionType::Unicode(e.to_string())),
                                    )
                                    .await
                                    .is_none()
                                    {
                                        return;
                                    }
                                }
                                pending.slots.lock().await.insert(
                                    posted.id,
                                    PendingApproval {
                                        session_db: db.clone(),
                                        request_id: req.request_id,
                                        channel_id,
                                        seq: NEXT_PROMPT_SEQ.fetch_add(1, Ordering::Relaxed),
                                    },
                                );
                            }
                            Err(e) => {
                                error!("Failed to post approval prompt: {e}");
                                seen.remove(&req.request_id); // retry on next write
                            }
                        }
                    }

                    let mut announced = announced.lock().await;
                    for req in
                        chaz_core::bridge::unannounced_timeouts(session.entries(), &announced)
                    {
                        announced.insert(req.request_id.clone());
                        info!(
                            session = %sid, request_id = %req.request_id, tool = %req.tool_name,
                            "Daemon timed out an approval; telling the channel"
                        );
                        if announce_timeout(scope.receiver(), &pending, &http, channel_id, &req)
                            .await
                            .is_none()
                        {
                            return;
                        }
                    }
                })
                .await;
                Ok(())
            })
        })
        .await?
        .detach();
    Ok(())
}

/// Approve or deny the oldest pending tool-approval request for a channel — the
/// `!chaz approve` / `!chaz deny` text path.
async fn resolve_pending_approval(
    scope: &OutboundScope,
    http: &Http,
    channel_id: ChannelId,
    pending: &PendingApprovals,
    approver: String,
    approve: bool,
) -> anyhow::Result<()> {
    let decision = if approve {
        ApprovalDecision::Approve
    } else {
        ApprovalDecision::Deny
    };
    if let Some(label) = pending
        .decide(scope, channel_id, None, approver, decision)
        .await?
    {
        let _ = until_fenced(scope.receiver(), channel_id.say(http, label)).await;
    }
    Ok(())
}

/// Resolve an approval decision arriving as an emoji reaction on a prompt,
/// ignoring the bot's own seed reactions.
async fn handle_approval_reaction(
    scope: &OutboundScope,
    add: Reaction,
    pending: &PendingApprovals,
    bot_id: Option<UserId>,
    allowed_users: &HashSet<u64>,
    http: &Http,
) -> anyhow::Result<()> {
    if add.user_id == bot_id {
        return Ok(());
    }
    // Same gate as the message path: when an allow-list is configured, only
    // those users may resolve an approval. Without this, any channel member
    // could ✅ a privileged tool call.
    let reactor = add.user_id.map(|u| u.get());
    if !allowed_users.is_empty() && !reactor.is_some_and(|u| allowed_users.contains(&u)) {
        return Ok(());
    }
    let ReactionType::Unicode(emoji) = &add.emoji else {
        return Ok(());
    };
    let decision = match emoji.as_str() {
        "✅" => ApprovalDecision::Approve,
        "❌" => ApprovalDecision::Deny,
        "⏭" | "⏭️" => ApprovalDecision::ApproveAll,
        _ => return Ok(()),
    };
    let channel_id = add.channel_id;
    let message_id = add.message_id;
    let approver = add
        .user_id
        .map(|u| u.to_string())
        .unwrap_or_else(|| "discord-user".to_string());
    let notice = pending
        .decide(scope, channel_id, Some(message_id), approver, decision)
        .await?;
    if let Some(notice) = notice {
        let _ = until_fenced(scope.receiver(), channel_id.say(http, notice)).await;
    }
    Ok(())
}

async fn send_chunk(
    gate: watch::Receiver<bool>,
    http: Arc<Http>,
    channel_id: ChannelId,
    chunk: chaz_core::bridge::delivery::OutboundChunk,
) -> anyhow::Result<()> {
    info!("→ Discord({channel_id}): {}", chunk.body.replace('\n', " "));
    let send = retry_outbound_chunk(
        || {
            let message = CreateMessage::new()
                .content(chunk.body.clone())
                .nonce(Nonce::String(chunk.idempotency_key.clone()))
                .enforce_nonce(true);
            let http = http.clone();
            async move { channel_id.send_message(&http, message).await.map(|_| ()) }
        },
        is_transient_discord_send_error,
    );
    until_fenced(gate, send)
        .await
        .ok_or_else(|| anyhow::anyhow!("Discord delivery fenced"))??;
    Ok(())
}

/// Discord rejects messages longer than 2000 characters (counted as Unicode
/// scalar values, not bytes). Outbound bodies are split to fit this ceiling.
const DISCORD_MESSAGE_LIMIT: usize = 2000;

async fn stopped(shutdown: &mut watch::Receiver<bool>) {
    // Drop the watch read guard before awaiting shard cleanup.
    let _ = shutdown.wait_for(|stop| *stop).await;
}

// Serialize each HTTP poll with the generation's watch write. A biased
// select alone leaves a gap between checking the fence and polling a send.
// Only wrap transport work here: never hold a watch borrow across an await
// or re-enter this same watch from within the polled future.
async fn until_fenced<T>(
    mut shutdown: watch::Receiver<bool>,
    request: impl Future<Output = T>,
) -> Option<T> {
    let gate = shutdown.clone();
    tokio::pin!(request);
    tokio::select! {
        biased;
        () = stopped(&mut shutdown) => None,
        result = std::future::poll_fn(|cx| {
            let fenced = gate.borrow();
            if *fenced {
                return std::task::Poll::Ready(None);
            }
            request.as_mut().poll(cx).map(Some)
        }) => result,
    }
}

// Serenity dispatches callbacks in separate tasks. Check the sticky fence
// before the first poll (including local commands that never touch the DB),
// and stop pending handlers while the shard manager closes the gateway.
async fn while_open(mut shutdown: watch::Receiver<bool>, event: impl Future<Output = ()>) {
    tokio::select! {
        biased;
        () = stopped(&mut shutdown) => {}
        () = event => {}
    }
}

// Serenity borrows its event handler. Keep an owned handle for work that
// must outlive the callback and its isolated transport runtime.
struct Gateway(Arc<Handler>);

#[async_trait]
impl EventHandler for Gateway {
    async fn message(&self, ctx: Context, msg: Message) {
        while_open(self.0.scope.receiver(), async {
            if let Err(e) = self.0.handle_message(&ctx.http, &msg).await {
                error!(channel = %msg.channel_id, "Discord inbound error: {e}");
            }
        })
        .await;
    }

    async fn ready(&self, ctx: Context, ready: Ready) {
        while_open(self.0.scope.receiver(), async {
            info!(bot = %ready.user.name, "Discord bridge connected");
            // Remember our own id so we ignore the seed reactions we post on
            // approval prompts.
            *self.0.bot_id.lock().await = Some(ready.user.id);
            // Reattach already-bound channels so the daemon's scheduled output
            // flows without an inbound message first.
            self.0.reattach_existing_channels(ctx.http.clone()).await;
        })
        .await;
    }

    /// ✅/❌/⏭️ on a posted approval prompt is the primary approve path. Look the
    /// reacted-to message up in `pending` and write the decision back into its
    /// session DB.
    async fn reaction_add(&self, ctx: Context, add: Reaction) {
        while_open(self.0.scope.receiver(), async {
            let bot_id = *self.0.bot_id.lock().await;
            let channel_id = add.channel_id;
            if let Err(e) = handle_approval_reaction(
                &self.0.scope,
                add,
                &self.0.pending,
                bot_id,
                &self.0.allowed_users,
                &ctx.http,
            )
            .await
            {
                error!(channel = %channel_id, "Discord approval reaction error: {e}");
            }
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use eidetica::{Instance, NewAccount, backend::database::InMemory, crdt::Doc};
    use reqwest::{Method, StatusCode};
    use serenity::http::{ErrorResponse, HttpError as SerenityHttpError};
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio::time::timeout;

    #[tokio::test]
    async fn gateway_fence_rejects_local_commands_even_in_late_callbacks() {
        let (stop, gate) = tokio::sync::watch::channel(false);
        let (started, ready) = tokio::sync::oneshot::channel();
        let (resume, pending) = tokio::sync::oneshot::channel();
        let worker = tokio::spawn(async move {
            let mut replies = Vec::new();
            super::while_open(gate.clone(), async { replies.push(super::help_text()) }).await;
            super::while_open(gate.clone(), async {
                started.send(()).unwrap();
                pending.await.unwrap();
                replies.push(super::help_text());
            })
            .await;
            super::while_open(gate, async { replies.push(super::help_text()) }).await;
            replies
        });
        ready.await.unwrap();
        stop.send_replace(true);
        let _ = resume.send(());
        assert_eq!(worker.await.unwrap(), [super::help_text()]);
    }

    const APPROVAL_TEST_DEADLINE: Duration = Duration::from_secs(5);
    const TEST_CHANNEL: ChannelId = ChannelId::new(7);
    const TEST_PROMPT: MessageId = MessageId::new(8);
    const TEST_REQUEST: &str = "test-request";

    async fn pending_prompt() -> (Instance, eidetica::Database, PendingApprovals) {
        let (instance, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("peer", "test-password"),
        )
        .await
        .unwrap();
        let key = user.get_default_key().unwrap();
        let db = user.create_database(Doc::new(), &key).await.unwrap();
        let pending = Arc::new(ApprovalRelay {
            decisions: Mutex::default(),
            slots: Mutex::new(HashMap::from([(
                TEST_PROMPT,
                PendingApproval {
                    session_db: db.clone(),
                    request_id: TEST_REQUEST.into(),
                    channel_id: TEST_CHANNEL,
                    seq: 0,
                },
            )])),
        });
        (instance, db, pending)
    }

    async fn approval_callback(
        scope: &OutboundScope,
        http: &Http,
        pending: &PendingApprovals,
        reaction: bool,
    ) -> anyhow::Result<()> {
        if reaction {
            let add = serenity::json::from_str(
                r#"{"user_id":"9","channel_id":"7","message_id":"8","emoji":{"name":"❌"},"burst":false,"type":0}"#,
            )
            .unwrap();
            handle_approval_reaction(
                scope,
                add,
                pending,
                Some(UserId::new(10)),
                &HashSet::from([9]),
                http,
            )
            .await
        } else {
            resolve_pending_approval(scope, http, TEST_CHANNEL, pending, "9".into(), true).await
        }
    }

    async fn offline_discord_http() -> (TcpListener, Http) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = serenity::http::HttpBuilder::new("offline")
            .proxy(format!("http://{}", listener.local_addr().unwrap()))
            .ratelimiter_disabled(true)
            .build();
        (listener, http)
    }

    async fn inbound_server() -> (Instance, Arc<Server>) {
        use chaz_core::{
            agent::{Agent, AgentRegistry},
            agent_db::{AgentDbConfig, AgentMeta, create_agent_db},
            extension::ExtensionHub,
            hosted_index::HostedIndex,
            security::{LeakDetector, LeakPolicy, SecurityContext},
            session::SessionRegistry,
            tool::{ToolPolicyRegistry, ToolRegistry},
            tool_host::NativeToolHost,
        };

        let (instance, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("inbound", "test-password"),
        )
        .await
        .unwrap();
        let config = AgentDbConfig::default();
        let (db, pubkey) = create_agent_db(
            &mut user,
            "default",
            &config,
            &AgentMeta {
                display_name: Some("default".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        instance.enable_sync().await.unwrap();
        let agents = Arc::new(AgentRegistry::default());
        agents
            .register(Agent::from_db_config("default", &config))
            .unwrap();
        let registry = Arc::new(
            SessionRegistry::new(instance.clone(), user, agents.clone())
                .await
                .unwrap(),
        );
        let index = HostedIndex::empty("agent");
        index.register(DbEntry {
            db_id: db.id(),
            pubkey,
            display_name: "default".into(),
        });
        let secrets = SecretStore::new(registry.chaz_peer().clone()).await;
        let server = Server::new(
            registry,
            agents,
            index,
            HostedIndex::empty("bank"),
            HostedIndex::empty("skill_bank"),
            Arc::new(ToolRegistry::new()),
            Arc::new(ToolPolicyRegistry::empty()),
            SecurityContext {
                leak_detector: LeakDetector::new(LeakPolicy::default()),
                auto_approved_tools: HashSet::new(),
                approval_callback: None,
            },
            HashMap::new(),
            Default::default(),
            Arc::new(NativeToolHost::new()),
            Arc::new(ExtensionHub::new()),
            BackendManager::new(&None, secrets),
            Arc::new(chaz_core::mcp::McpRegistry::new()),
            None,
        );
        (instance, server)
    }

    async fn inbound_handler(server: Arc<Server>) -> (watch::Sender<bool>, Arc<Handler>) {
        let (stop, gate) = watch::channel(false);
        let secrets = SecretStore::new(server.registry().chaz_peer().clone()).await;
        let handler = Handler {
            scope: OutboundScope::new(gate),
            server,
            login_id: "test-login".into(),
            owning_agent: "default".into(),
            secrets,
            config: Config::default(),
            allowed_users: Default::default(),
            attached: Default::default(),
            seen_messages: Default::default(),
            message_counts: Default::default(),
            pending: Arc::default(),
            bot_id: Default::default(),
        };
        (stop, Arc::new(handler))
    }

    fn inbound_message(id: u64, content: &str) -> Message {
        let mut msg = Message::default();
        msg.id = MessageId::new(id);
        msg.channel_id = TEST_CHANNEL;
        msg.author.id = UserId::new(9);
        msg.author.name = "test-user".into();
        msg.content = content.into();
        msg
    }

    #[tokio::test(flavor = "current_thread")]
    async fn canceled_name_command_drains_alias_and_metadata_without_reply() {
        timeout(Duration::from_secs(10), async {
            let (_instance, server) = inbound_server().await;
            let (listener, http) = offline_discord_http().await;
            let http = Arc::new(http);
            let (stop, handler) = inbound_handler(server.clone()).await;
            let msg = inbound_message(11, "!chaz name retained-alias");
            tokio::task::yield_now().await;
            let mut callback = Box::pin(while_open(handler.scope.receiver(), async {
                handler.handle_message(&http, &msg).await.unwrap();
            }));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            // Admit the real command, then fence before the parent task can
            // run. A binding-only handoff would lose the rename at this point.
            assert!(callback.as_mut().poll(&mut cx).is_pending());
            stop.send_replace(true);
            assert!(callback.as_mut().poll(&mut cx).is_ready());
            drop(callback);

            let mut drain = Box::pin(handler.scope.drain());
            assert!(drain.as_mut().poll(&mut cx).is_pending());
            drain.await;

            let registry = server.registry();
            let (_, db) = registry
                .find_channel_session(
                    &handler.owning_agent_entry().unwrap(),
                    &handler.login_id,
                    "discord",
                    &handler.login_id,
                    &TEST_CHANNEL.get().to_string(),
                )
                .await
                .unwrap()
                .expect("drain must leave a published session");
            assert_eq!(
                registry.find_by_name("retained-alias").await.unwrap(),
                Some(db.root_id().to_string())
            );
            assert_eq!(
                chaz_core::session::read_meta_from_db(&db)
                    .await
                    .name
                    .as_deref(),
                Some("retained-alias")
            );
            assert!(std::pin::pin!(listener.accept()).poll(&mut cx).is_pending());
        })
        .await
        .expect("fenced rename must drain without waiting for a Discord reply");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn canceled_message_callbacks_leave_admitted_inbounds_for_drain() {
        for after_publication in [false, true] {
            assert!(
                timeout(Duration::from_secs(10), canceled_inbound(after_publication))
                    .await
                    .is_ok(),
                "inbound timed out (after_publication={after_publication})"
            );
        }
    }

    async fn canceled_inbound(after_publication: bool) {
        let (_instance, server) = inbound_server().await;
        let (_listener, http) = offline_discord_http().await;
        let http = Arc::new(http);
        let (stop, handler) = inbound_handler(server.clone()).await;
        let agent = handler.owning_agent_entry().unwrap();
        let channel = TEST_CHANNEL.get().to_string();
        let registry = server.registry();
        let login = &handler.login_id;
        let find = || registry.find_channel_session(&agent, login, "discord", login, &channel);
        let gate = if after_publication {
            Some(handler.attached.lock().await)
        } else {
            None
        };

        let first = inbound_message(11, "first inbound");
        tokio::task::yield_now().await;
        let mut callback = Box::pin(while_open(handler.scope.receiver(), async {
            handler.record_message(http.clone(), &first).await.unwrap();
        }));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        // The first poll registers the work, but its spawned task cannot run
        // until this test yields on the current-thread runtime.
        assert!(callback.as_mut().poll(&mut cx).is_pending());
        let published = if after_publication {
            Some(loop {
                if let Some((conv, db)) = find().await.unwrap() {
                    let session = Session::try_new(conv, db.clone()).await.unwrap();
                    assert!(
                        session.entries().is_empty(),
                        "inbound must wait for attachment"
                    );
                    break db.root_id().to_string();
                }
                tokio::task::yield_now().await;
            })
        } else {
            None
        };
        stop.send_replace(true);
        assert!(callback.as_mut().poll(&mut cx).is_ready());
        drop(callback);
        let mut drained = Box::pin(handler.scope.drain());
        assert!(drained.as_mut().poll(&mut cx).is_pending());
        drop(gate);
        drained.await;

        let (_, db) = find()
            .await
            .unwrap()
            .expect("drain must leave a published session");
        let sid = db.root_id().to_string();
        if let Some(published) = published {
            assert_eq!(published, sid);
        }

        let second = inbound_message(12, "second inbound");
        assert!(handler.record_message(http.clone(), &second).await.is_err());
        let (_next_stop, next) = inbound_handler(server.clone()).await;
        next.record_message(http, &second).await.unwrap();
        let (conv, db) = find().await.unwrap().unwrap();
        assert_eq!(db.root_id().to_string(), sid);
        let session = Session::try_new(conv, db).await.unwrap();
        let inbounds: Vec<_> = session
            .entries()
            .iter()
            .filter_map(|entry| {
                let source = entry.routing.as_ref()?.source.as_ref()?;
                (source.transport == "discord"
                    && source.login_id == login.as_str()
                    && source.channel == channel)
                    .then_some((source.message_id.as_deref(), entry.content.as_str()))
            })
            .collect();
        assert_eq!(
            inbounds,
            [
                (Some("11"), "first inbound"),
                (Some("12"), "second inbound")
            ]
        );
        assert_eq!(
            registry
                .find_sessions_by_source(&format!("discord:{channel}"))
                .await
                .unwrap(),
            [sid],
        );
        server.shutdown().await;
    }

    #[tokio::test]
    async fn admitted_text_never_moves_to_a_replacement_prompt() {
        for reaction in [false, true] {
            let (_instance, db, pending) = pending_prompt().await;
            let (_listener, http) = offline_discord_http().await;
            let (stop, gate) = watch::channel(false);
            let scope = OutboundScope::new(gate);
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            // No yield on this current-thread runtime until both callbacks are
            // gone. The parent cannot have run either decision yet.
            if reaction {
                let mut deny = Box::pin(approval_callback(&scope, &http, &pending, true));
                assert!(deny.as_mut().poll(&mut cx).is_pending());
            }
            let mut approve = Box::pin(approval_callback(&scope, &http, &pending, false));
            assert!(approve.as_mut().poll(&mut cx).is_pending());
            drop(approve);
            {
                let mut slots = pending.slots.try_lock().unwrap();
                if !reaction {
                    // The timeout watcher retires the original before the parent runs.
                    slots.remove(&TEST_PROMPT);
                }
                slots.insert(
                    MessageId::new(11),
                    PendingApproval {
                        session_db: db.clone(),
                        request_id: "replacement".into(),
                        channel_id: TEST_CHANNEL,
                        seq: 1,
                    },
                );
            }
            stop.send_replace(true);
            timeout(APPROVAL_TEST_DEADLINE, scope.drain())
                .await
                .unwrap();
            let session = Session::new(ConversationId(db.root_id().to_string()), db).await;
            assert_eq!(
                chaz_core::bridge::existing_decision(session.entries(), "replacement"),
                None
            );
            assert_eq!(session.entries().len(), usize::from(reaction));
            assert!(pending.slots.lock().await.contains_key(&MessageId::new(11)));
        }
    }

    #[tokio::test]
    async fn fenced_approval_callbacks_leave_the_prompt_untouched() {
        let (_instance, db, pending) = pending_prompt().await;
        let (_listener, http) = offline_discord_http().await;
        let (_stop, gate) = watch::channel(true);
        let scope = OutboundScope::new(gate);
        for reaction in [false, true] {
            assert!(
                approval_callback(&scope, &http, &pending, reaction)
                    .await
                    .is_err()
            );
        }
        assert!(pending.slots.lock().await.contains_key(&TEST_PROMPT));
        let session = Session::try_new(ConversationId(db.root_id().to_string()), db)
            .await
            .unwrap();
        assert!(session.entries().is_empty());
    }

    #[tokio::test]
    async fn failed_approval_writes_do_not_acknowledge_or_consume_the_prompt() {
        let (instance, db, pending) = pending_prompt().await;
        let read_only = eidetica::Database::open(&instance, db.root_id())
            .await
            .unwrap();
        pending
            .slots
            .lock()
            .await
            .get_mut(&TEST_PROMPT)
            .unwrap()
            .session_db = read_only;
        check_detached_failure_logs(&pending).await;
        let (_stop, gate) = watch::channel(false);
        let scope = OutboundScope::new(gate);
        for id in [None, Some(TEST_PROMPT)] {
            let notice = pending
                .decide(
                    &scope,
                    TEST_CHANNEL,
                    id,
                    "9".into(),
                    ApprovalDecision::Approve,
                )
                .await
                .unwrap();
            assert_eq!(notice, Some(APPROVAL_WRITE_FAILED));
        }
        let sid = ConversationId(db.root_id().to_string());
        assert!(
            Session::try_new(sid.clone(), db.clone())
                .await
                .unwrap()
                .entries()
                .is_empty()
        );
        pending
            .slots
            .lock()
            .await
            .get_mut(&TEST_PROMPT)
            .unwrap()
            .session_db = db.clone();
        let notice = pending
            .decide(
                &scope,
                TEST_CHANNEL,
                None,
                "9".into(),
                ApprovalDecision::Deny,
            )
            .await
            .unwrap();
        assert_eq!(notice, Some("❌ Denied"));
        let session = Session::try_new(sid, db).await.unwrap();
        assert_eq!(
            chaz_core::bridge::existing_decision(session.entries(), TEST_REQUEST),
            Some(ApprovalDecision::Deny)
        );
    }

    // Exercise the detached failure before retrying the same read-only prompt,
    // so parallel tests don't race to register the same tracing callsite.
    async fn check_detached_failure_logs(pending: &PendingApprovals) {
        let (_listener, http) = offline_discord_http().await;
        let (stop, gate) = watch::channel(false);
        let scope = OutboundScope::new(gate);
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(log.reopen().unwrap())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        {
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            let mut inbound = Box::pin(scope.register(observe_inbound("record message", async {
                Err::<(), _>(anyhow::anyhow!("private-body"))
            })));
            let mut approval = Box::pin(approval_callback(&scope, &http, pending, false));
            assert!(inbound.as_mut().poll(&mut cx).is_pending());
            assert!(approval.as_mut().poll(&mut cx).is_pending());
        }
        stop.send_replace(true);
        timeout(APPROVAL_TEST_DEADLINE, scope.drain())
            .await
            .unwrap();
        let events = std::fs::read_to_string(log.path()).unwrap();
        assert!(events.contains("Discord inbound operation failed"));
        assert!(events.contains("Failed to record Discord approval decision"));
        assert!(!events.contains("private-body"));
        assert!(!events.contains(TEST_REQUEST));
    }

    #[tokio::test]
    async fn canceled_approval_callbacks_leave_admitted_decisions_for_drain() {
        for (reaction, expected) in [
            (false, ApprovalDecision::Approve),
            (true, ApprovalDecision::Deny),
        ] {
            let (_instance, db, pending) = pending_prompt().await;
            let (_listener, http) = offline_discord_http().await;
            let (stop, gate) = watch::channel(false);
            let scope = OutboundScope::new(gate);
            // Poll once without yielding to the registered parent task.
            let mut callback = Box::pin(approval_callback(&scope, &http, &pending, reaction));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(callback.as_mut().poll(&mut cx).is_pending());
            drop(callback);
            stop.send_replace(true);
            let mut drained = Box::pin(scope.drain());
            assert!(drained.as_mut().poll(&mut cx).is_pending());
            assert!(pending.slots.try_lock().unwrap().contains_key(&TEST_PROMPT));
            timeout(APPROVAL_TEST_DEADLINE, drained).await.unwrap();
            assert!(pending.slots.lock().await.is_empty());
            let session = Session::new(ConversationId(db.root_id().to_string()), db).await;
            assert_eq!(
                chaz_core::bridge::existing_decision(session.entries(), TEST_REQUEST),
                Some(expected),
            );
        }
    }

    #[tokio::test]
    async fn fencing_cancels_inflight_approval_replies_without_the_callback_guard() {
        use tokio::io::AsyncReadExt;

        for (reaction, has_prompt) in [(false, false), (false, true), (true, true)] {
            let (_instance, db, pending) = pending_prompt().await;
            if reaction {
                // Reactions only reply if the daemon already timed out the request.
                assert_eq!(
                    write_approval_decision(
                        &db,
                        "daemon",
                        TEST_REQUEST,
                        ApprovalDecision::TimedOut
                    )
                    .await
                    .unwrap(),
                    None,
                );
            } else if !has_prompt {
                pending.slots.lock().await.clear();
            }
            let (listener, http) = offline_discord_http().await;
            let (stop, gate) = watch::channel(false);
            let scope = OutboundScope::new(gate);
            let mut callback = Box::pin(approval_callback(&scope, &http, &pending, reaction));
            // Hold the HTTP response back and fence only once a real POST is in flight.
            // Poll the inner callback directly so while_open cannot hide an unfenced send.
            let _socket = timeout(APPROVAL_TEST_DEADLINE, async {
                let request = async {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut method = [0; 5];
                    socket.read_exact(&mut method).await.unwrap();
                    assert_eq!(&method, b"POST ");
                    socket
                };
                tokio::select! {
                    socket = request => socket,
                    result = &mut callback => panic!("approval callback exited before POST: {result:?}"),
                }
            }).await.unwrap();
            stop.send_replace(true);
            timeout(APPROVAL_TEST_DEADLINE, callback)
                .await
                .unwrap()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn fence_stops_approval_writes_seed_reactions_and_chunk_sends() {
        use chaz_core::bridge::{approval_request_entry, delivery::OutboundChunk};
        use chaz_core::tool::{RiskLevel, ToolApprovalInfo};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (instance, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("peer", "test-password"),
        )
        .await
        .unwrap();
        let key = user.get_default_key().unwrap();
        // Both abnormal fencing and ordinary stop publish the same sticky bit.
        for seed in [false, true] {
            let db = user.create_database(Doc::new(), &key).await.unwrap();
            let (listener, http) = offline_discord_http().await;
            let http = Arc::new(http);
            let (stop, gate) = watch::channel(false);
            let scope = OutboundScope::new(gate.clone());
            let pending = Arc::new(ApprovalRelay::default());
            let channel = ChannelId::new(7);
            attach_approval_watcher(&db, http.clone(), channel, pending.clone(), scope.clone())
                .await
                .unwrap();
            let request = || {
                approval_request_entry(
                    "default",
                    &ToolApprovalInfo {
                        name: "test".into(),
                        arguments_display: "{}".into(),
                        risk_level: RiskLevel::High,
                    },
                    Duration::from_secs(300),
                )
                .1
            };
            let mut session =
                Session::new(ConversationId(db.root_id().to_string()), db.clone()).await;
            let entry = request();
            let writer = tokio::spawn(async move {
                session.add_entry(entry).await.unwrap();
                session
            });
            let accept = async || {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = [0; 4096];
                let size = socket.read(&mut bytes).await.unwrap();
                (socket, String::from_utf8_lossy(&bytes[..size]).into_owned())
            };
            let deadline = Duration::from_secs(5);
            let (mut prompt, head) = timeout(deadline, accept()).await.unwrap();
            assert!(head.starts_with("POST "));
            let _reaction = if seed {
                let mut message = Message::default();
                message.id = MessageId::new(8);
                message.channel_id = channel;
                let body = serenity::json::to_string(&message).unwrap();
                prompt.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                let (socket, head) = timeout(deadline, accept()).await.unwrap();
                assert!(head.starts_with("PUT ") && head.contains("/reactions/"));
                Some(socket)
            } else {
                None
            };
            let chunk = || OutboundChunk {
                body: "reply".into(),
                idempotency_key: "nonce".into(),
                matrix_reply: None,
            };
            let sending = tokio::spawn(send_chunk(gate.clone(), http.clone(), channel, chunk()));
            let (_socket, head) = timeout(deadline, accept()).await.unwrap();
            assert!(head.starts_with("POST "));
            stop.send_replace(true);
            timeout(deadline, scope.drain()).await.unwrap();
            assert!(timeout(deadline, sending).await.unwrap().unwrap().is_err());
            let mut session = timeout(deadline, writer).await.unwrap().unwrap();
            session.add_entry(request()).await.unwrap();
            assert!(send_chunk(gate, http, channel, chunk()).await.is_err());
            assert!(pending.slots.lock().await.is_empty());
            assert!(
                timeout(Duration::from_millis(100), listener.accept())
                    .await
                    .is_err()
            );
        }
        drop(instance);
    }

    /// Build a `serenity::Error` shaped as the SDK surfaces a failed send:
    /// `Http(UnsuccessfulRequest(ErrorResponse))` carrying the given status.
    /// `ErrorResponse` is `#[non_exhaustive]` with an async-only constructor, so
    /// this goes through `from_response` on a synthesized `reqwest::Response`
    /// (converted from an `http::Response`; reqwest supplies a placeholder URL).
    async fn discord_http_error(status: StatusCode) -> serenity::Error {
        let body = r#"{"code": 0, "message": "synthesized", "errors": []}"#;
        let http_response = http::Response::builder()
            .status(status)
            .body(body.to_owned())
            .expect("static response parts");
        let response: reqwest::Response = http_response.into();
        let error_response = ErrorResponse::from_response(response, Method::POST).await;
        serenity::Error::Http(SerenityHttpError::UnsuccessfulRequest(error_response))
    }

    #[tokio::test]
    async fn a_user_spends_their_message_quota_and_is_then_refused() {
        let counts = Mutex::new(HashMap::new());

        assert_eq!(charge_message_quota(&counts, 1, Some(2)).await, None);
        assert_eq!(charge_message_quota(&counts, 1, Some(2)).await, None);
        // Third message is over the cap, and stays over.
        assert_eq!(charge_message_quota(&counts, 1, Some(2)).await, Some(2));
        assert_eq!(charge_message_quota(&counts, 1, Some(2)).await, Some(2));
        // The quota is per user, so a second user still has their own.
        assert_eq!(charge_message_quota(&counts, 2, Some(2)).await, None);
    }

    #[tokio::test]
    async fn an_unset_limit_never_refuses_and_a_zero_limit_always_does() {
        let counts = Mutex::new(HashMap::new());
        for _ in 0..100 {
            assert_eq!(charge_message_quota(&counts, 1, None).await, None);
        }
        assert_eq!(charge_message_quota(&counts, 1, Some(0)).await, Some(0));
    }

    #[tokio::test]
    async fn a_replayed_message_is_only_delivered_once() {
        let seen = Mutex::new(HashSet::new());
        let replayed = MessageId::new(42);

        assert!(first_delivery(&seen, replayed).await);
        // Resuming the gateway session redelivers the same event.
        assert!(!first_delivery(&seen, replayed).await);
        // A different message is unaffected.
        assert!(first_delivery(&seen, MessageId::new(43)).await);
        assert!(!first_delivery(&seen, MessageId::new(43)).await);
    }

    #[test]
    fn a_generic_io_error_is_permanent() {
        // A local I/O failure (disk, pipe, …) says nothing about the Discord
        // transport: retrying it would burn attempts on a problem retries
        // cannot fix, so it must surface as permanent.
        let error = serenity::Error::Io(std::io::Error::other("local I/O hiccup"));
        assert!(!is_transient_discord_send_error(&error));
    }

    #[tokio::test]
    async fn rate_limit_and_server_overload_statuses_are_transient() {
        for status in [429, 503, 504] {
            let error =
                discord_http_error(StatusCode::from_u16(status).expect("valid status")).await;
            assert!(
                is_transient_discord_send_error(&error),
                "status {status} should be transient"
            );
        }
    }

    #[tokio::test]
    async fn permanent_http_statuses_are_not_transient() {
        for status in [400, 401, 403, 404, 500, 502] {
            let error =
                discord_http_error(StatusCode::from_u16(status).expect("valid status")).await;
            assert!(
                !is_transient_discord_send_error(&error),
                "status {status} should be permanent"
            );
        }
    }

    #[tokio::test]
    async fn a_reqwest_connect_error_is_transient() {
        // `reqwest::Error` has no public constructor, so the connect arm can
        // only be pinned with a real failed request; nothing listens on port 1
        // and the refusal is immediate even inside the Nix sandbox.
        let error = reqwest::get("http://127.0.0.1:1/").await.unwrap_err();
        let error = serenity::Error::Http(SerenityHttpError::Request(error));
        assert!(is_transient_discord_send_error(&error));
    }

    #[tokio::test]
    async fn a_reqwest_request_timeout_is_transient() {
        // TCP can connect to the listener, but no HTTP response will arrive.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local address");
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(100))
            .build()
            .expect("test client");
        let error = client
            .get(format!("http://{addr}/"))
            .send()
            .await
            .expect_err("a stalled send must hit the request timeout");
        assert!(
            error.is_timeout(),
            "expected a request timeout, got: {error:?}"
        );
        assert!(!error.is_connect(), "must exercise the timeout-only arm");
        let error = serenity::Error::Http(SerenityHttpError::Request(error));
        assert!(is_transient_discord_send_error(&error));
    }

    #[tokio::test]
    async fn other_reqwest_transport_errors_stay_permanent() {
        // Redirect-policy failures must not consume the transient retry budget.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local address");
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::limited(0))
            .build()
            .expect("test client");
        let (response, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                client.get(format!("http://{addr}/")).send(),
                serve_redirect(listener)
            )
        })
        .await
        .expect("loopback redirect exchange must finish");
        let error = response.expect_err("a denied redirect must fail the request");
        assert!(
            error.is_redirect(),
            "expected a redirect error, got: {error:?}"
        );
        let error = serenity::Error::Http(SerenityHttpError::Request(error));
        assert!(!is_transient_discord_send_error(&error));
    }

    /// Serve one redirect for the permanent-error check.
    async fn serve_redirect(listener: tokio::net::TcpListener) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut socket, _) = listener.accept().await.expect("accept");
        // Drain the request head so the response cannot race the request.
        let mut head = Vec::new();
        let mut chunk = [0u8; 512];
        loop {
            let read = socket.read(&mut chunk).await.expect("read request");
            head.extend_from_slice(&chunk[..read]);
            if read == 0 || head.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        socket
            .write_all(b"HTTP/1.1 302 Found\r\nLocation: /elsewhere\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .expect("write redirect response");
        let _ = socket.shutdown().await;
    }
}
