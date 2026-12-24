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
use chaz_core::bridge::delivery::{
    DeliveryBinding, DeliveryReconciler, DeliveryStore, OutboundChunk,
};
use chaz_core::bridge::outbound::{
    chunk_message_chars, is_transient_outbound_status, retry_outbound_chunk,
};
use chaz_core::bridge::process::{DeliveryStopped, OutboundScope};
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

use tokio::sync::Mutex;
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
    outbound: OutboundScope,
}

impl DiscordBridge {
    pub fn new(
        login_id: String,
        owning_agent: String,
        creds: DiscordCredentials,
        config: Config,
        secrets: SecretStore,
        outbound: OutboundScope,
    ) -> Self {
        Self {
            login_id,
            owning_agent,
            creds,
            config,
            secrets,
            outbound,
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
            server,
            login_id: self.login_id.clone(),
            owning_agent: self.owning_agent.clone(),
            secrets: self.secrets.clone(),
            config: self.config.clone(),
            allowed_users: self.creds.allowed_users.clone(),
            attached: Arc::new(Mutex::new(HashMap::new())),
            outbound: self.outbound.clone(),
            seen_messages: Arc::new(Mutex::new(HashSet::new())),
            message_counts: Arc::new(Mutex::new(HashMap::new())),
            // No timeout here: the daemon owns the clock and stamps each
            // request with its own deadline.
            pending: Arc::default(),
            bot_id: Arc::new(Mutex::new(None)),
        };

        let mut client = tokio::select! {
            biased;
            () = self.outbound.stopped() => return Ok(()),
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
            () = self.outbound.stopped() => {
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
    server: Arc<Server>,
    login_id: String,
    owning_agent: String,
    secrets: SecretStore,
    config: Config,
    allowed_users: HashSet<u64>,
    attached: AttachedChannels,
    outbound: OutboundScope,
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
    async fn handle_message(self: &Arc<Self>, http: Arc<Http>, msg: Message) -> anyhow::Result<()> {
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
            return self.handle_command(&http, &msg, &inner).await;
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
            let text =
                format!("!chaz Error: you have used up your message limit of {limit} messages.");
            self.outbound
                .send_until_stopped(msg.channel_id.say(&http, text))
                .await
                .transpose()?;
            return Ok(());
        }

        // Resolve (or create) the session bound to this channel. On create this
        // binds the channel into the session DB, attaches the owning agent as
        // host (delegating session auth to the agent DB), and exposes the
        // session on this bridge — so the daemon discovers and runs it.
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
            msg.author.global_name,
            &msg.content,
            Some(msg.id.get().to_string()),
        );
        let handler = self.clone();
        self.outbound
            .register(observe_inbound("record message", async move {
                let (id, db) = handler.channel_session(&agent_entry, &channel).await?;
                // A fence can refuse nested delivery admission. The next
                // generation reattaches; this entry is already admitted.
                if let Err(error) = handler.attach_once(http, channel_id, &db, &id.0).await
                    && !error.is::<DeliveryStopped>()
                {
                    return Err(error);
                }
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
        let mut attached = tokio::select! {
            biased;
            () = self.outbound.stopped() => return Ok(()),
            attached = self.attached.clone().lock_owned() => attached,
        };
        if attached.contains_key(&key) {
            return Ok(());
        }
        // Same session DB, two watchers: deliver agent replies, and surface
        // tool-approval prompts the daemon proxied here.
        let watcher = attach_approval_watcher(
            session_db.clone(),
            http.clone(),
            channel_id,
            self.pending.clone(),
            self.outbound.clone(),
        );
        let scope = self.outbound.clone();
        let binding = DeliveryBinding::new("discord", &self.login_id, &key.0, session_db_id);
        let attach = DeliveryReconciler::attach_scoped(
            self.outbound.clone(),
            session_db.clone(),
            DeliveryStore::new(self.server.registry().chaz_peer().clone()),
            binding,
            self.server.agents_arc(),
            self.owning_agent.clone(),
            |body| chunk_message_chars(body, DISCORD_MESSAGE_LIMIT),
            move |chunk| Box::pin(send_chunk(scope.clone(), http.clone(), channel_id, chunk)),
        );
        // Keep the lock through delivery installation even if Serenity drops the handler.
        self.outbound
            .register(async move {
                watcher.await?;
                let reconciler = attach.await?;
                info!(session_db_id = %key.1, "Discord outbound delivery installed");
                attached.insert(key, reconciler);
                Ok(())
            })
            .await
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
        let handler = self.clone();
        let Some(agent_db) = read_in_generation(&self.outbound, async move {
            handler
                .server
                .registry()
                .open_agent_db(&agent_entry.db_id, None)
                .await
        })
        .await
        else {
            return;
        };
        let agent_db = match agent_db {
            Ok(Some(db)) => db,
            _ => {
                info!("Owning agent DB not openable yet; skipping startup reattach");
                return;
            }
        };
        let Some(refs) = read_in_generation(&self.outbound, async move {
            agent_db.list_session_refs().await.unwrap_or_default()
        })
        .await
        else {
            return;
        };
        let open_session = |id: &str| {
            let handler = self.clone();
            let id = id.to_owned();
            read_in_generation(&self.outbound, async move {
                handler.server.registry().open_session(&id).await
            })
        };
        for r in refs {
            if !r.exposed_on.iter().any(|b| b == &self.login_id) {
                continue;
            }
            let Some(db) = open_session(&r.session_db_id).await else {
                return;
            };
            let Ok((_c, db)) = db else {
                continue;
            };
            let Some(bindings) = read_in_generation(&self.outbound, async move {
                chaz_core::session::transport_bindings(&db)
                    .await
                    .unwrap_or_default()
            })
            .await
            else {
                return;
            };
            for (transport, chan_login, channel) in bindings {
                if transport != "discord" || chan_login != self.login_id {
                    continue;
                }
                let Some(db) = open_session(&r.session_db_id).await else {
                    return;
                };
                let attach = async {
                    let (_conv_id, session_db) = db?;
                    let channel_id = ChannelId::new(channel.parse::<u64>()?);
                    self.attach_once(http.clone(), channel_id, &session_db, &r.session_db_id)
                        .await
                };
                if let Err(e) = attach.await {
                    error!(channel = %channel, "Failed to reattach Discord channel: {e}");
                }
            }
        }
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
        if verb == "approve" || verb == "deny" {
            return resolve_pending_approval(
                &self.outbound,
                http,
                msg.channel_id,
                &self.pending,
                msg.author.id.to_string(),
                verb == "approve",
            )
            .await;
        }

        tokio::select! {
            biased;
            () = self.outbound.stopped() => Ok(()),
            result = self.command_reply(http, msg, inner, verb) => result,
        }
    }

    async fn command_reply(
        self: &Arc<Self>,
        http: &Http,
        msg: &Message,
        inner: &str,
        verb: &str,
    ) -> anyhow::Result<()> {
        if verb.is_empty() || verb == "help" {
            self.outbound
                .send_until_stopped(msg.channel_id.say(http, help_text()))
                .await
                .transpose()?;
            return Ok(());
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
                .outbound
                .register(async move {
                    let (_, db) = binding.await?;
                    Ok(handler.run_shared(cmd, db).await)
                })
                .await;
        }

        // Even a read-only command can create a binding, but its dispatch
        // (and every Discord reply) remains owned by the fenced callback.
        let (_, db) = self.outbound.register(binding).await?;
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
        if let Some(Err(e)) = self
            .outbound
            .send_until_stopped(channel_id.say(http, text))
            .await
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

fn observe_inbound<T>(
    operation: &'static str,
    work: impl Future<Output = anyhow::Result<T>>,
) -> impl Future<Output = anyhow::Result<T>> {
    // Keep the large session setup future off the callback's stack during handoff.
    let work = Box::pin(work);
    async move {
        work.await
            .inspect_err(|_| error!(operation, "Discord inbound operation failed"))
    }
}

async fn send_chunk(
    scope: OutboundScope,
    http: Arc<Http>,
    channel_id: ChannelId,
    chunk: OutboundChunk,
) -> anyhow::Result<()> {
    info!("→ Discord({channel_id}): {}", chunk.body.replace('\n', " "));
    let send = retry_outbound_chunk(
        || {
            let message = CreateMessage::new()
                .content(chunk.body.clone())
                .nonce(Nonce::String(chunk.idempotency_key.clone()))
                .enforce_nonce(true);
            async { channel_id.send_message(&http, message).await.map(|_| ()) }
        },
        is_transient_discord_send_error,
    );
    scope
        .send_until_stopped(send)
        .await
        .ok_or(DeliveryStopped)??;
    Ok(())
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
                if !text {
                    info!(channel = %channel_id, request_id = %req.request_id, ?decision, "Approval decision via reaction");
                }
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
    scope: &OutboundScope,
    pending: &PendingApprovals,
    http: &Http,
    channel_id: ChannelId,
    req: &chaz_core::bridge::ApprovalRequestPayload,
) {
    pending
        .slots
        .lock()
        .await
        .retain(|_, p| p.request_id != req.request_id);
    send_approval_notice(
        scope,
        http,
        channel_id,
        &format!(
            "⌛ Tool approval for `{}` expired with no answer — not approved",
            req.tool_name
        ),
    )
    .await;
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
    session_db: eidetica::Database,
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
            let scope = scope.clone();
            let http = http.clone();
            let pending = pending.clone();
            let seen = seen.clone();
            let announced = announced.clone();
            let sid = sid.clone();
            let db = db.clone();
            Box::pin(async move {
                if !changed {
                    return Ok(());
                }
                while_open(&scope, async {
                    let Some(session) = read_in_generation(
                        &scope,
                        Session::new(ConversationId(sid.clone()), db.clone()),
                    )
                    .await
                    else {
                        return;
                    };
                    let mut seen = seen.lock().await;
                    let requests =
                        chaz_core::bridge::unrendered_approval_requests(session.entries(), &seen);
                    for req in requests {
                        seen.insert(req.request_id.clone());
                        let Some(result) = scope
                            .send_until_stopped(channel_id.say(&http, approval_body(&req)))
                            .await
                        else {
                            return;
                        };
                        match result {
                            Ok(posted) => {
                                for e in ["✅", "❌", "⏭️"] {
                                    let reaction =
                                        posted.react(&http, ReactionType::Unicode(e.to_string()));
                                    if scope.send_until_stopped(reaction).await.is_none() {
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
                        announce_timeout(&scope, &pending, &http, channel_id, &req).await;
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
        send_approval_notice(scope, http, channel_id, label).await;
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
        send_approval_notice(scope, http, channel_id, notice).await;
    }
    Ok(())
}

// Only persistence belongs to the drain. Never wait on Discord during teardown.
async fn send_approval_notice(
    scope: &OutboundScope,
    http: &Http,
    channel: ChannelId,
    notice: &str,
) {
    let _ = scope.send_until_stopped(channel.say(http, notice)).await;
}

/// Discord rejects messages longer than 2000 characters (counted as Unicode
/// scalar values, not bytes). Outbound bodies are split to fit this ceiling.
const DISCORD_MESSAGE_LIMIT: usize = 2000;

// A canceled DB read can interrupt a request frame on the connection shared
// with admitted writes. Admit each read separately so a stopped callback
// leaves its current read to the drain but cannot start the next one.
async fn read_in_generation<T: Send + 'static>(
    scope: &OutboundScope,
    read: impl Future<Output = T> + Send + 'static,
) -> Option<T> {
    match scope.register(async move { Ok(read.await) }).await {
        Ok(value) => Some(value),
        Err(e) if e.is::<DeliveryStopped>() => None,
        Err(e) => {
            error!("Discord callback DB read task failed: {e}");
            None
        }
    }
}

// Cancel callback work, not the generation-owned DB operations it has admitted.
async fn while_open(scope: &OutboundScope, event: impl Future<Output = ()>) {
    tokio::select! {
        biased;
        () = scope.stopped() => (),
        () = event => (),
    }
}

struct Gateway(Arc<Handler>);

#[async_trait]
impl EventHandler for Gateway {
    async fn message(&self, ctx: Context, msg: Message) {
        while_open(&self.0.outbound, async {
            let channel = msg.channel_id;
            if let Err(e) = self.0.handle_message(ctx.http, msg).await {
                error!(%channel, "Discord inbound error: {e}");
            }
        })
        .await;
    }

    async fn ready(&self, ctx: Context, ready: Ready) {
        while_open(&self.0.outbound, async {
            info!(bot = %ready.user.name, "Discord bridge connected");
            // Remember our own id so we ignore the seed reactions we post on
            // approval prompts.
            *self.0.bot_id.lock().await = Some(ready.user.id);
            // Reattach already-bound channels so the daemon's scheduled output
            // flows without an inbound message first.
            self.0.reattach_existing_channels(ctx.http).await;
        })
        .await;
    }

    /// ✅/❌/⏭️ on a posted approval prompt is the primary approve path. Look the
    /// reacted-to message up in `pending` and write the decision back into its
    /// session DB.
    async fn reaction_add(&self, ctx: Context, add: Reaction) {
        while_open(&self.0.outbound, async {
            let bot_id = *self.0.bot_id.lock().await;
            if let Err(e) = handle_approval_reaction(
                &self.0.outbound,
                add,
                &self.0.pending,
                bot_id,
                &self.0.allowed_users,
                &ctx.http,
            )
            .await
            {
                error!("Discord approval reaction failed: {e}");
            }
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        APPROVAL_WRITE_FAILED, Config, DeliveryStopped, Handler, PendingApproval, Session,
        charge_message_quota, first_delivery, handle_approval_reaction,
        is_transient_discord_send_error, resolve_pending_approval,
    };

    use chaz_core::agent_db::ensure_agent_db;
    use chaz_core::bridge::process::BridgeGeneration;
    use chaz_core::bridge::{ApprovalDecision, approval_decision_entry, existing_decision};
    use chaz_core::config::{EideticaConfig, EideticaLoginConfig, ExecutionRole};
    use chaz_core::instance::{CleanupCause, ServiceGeneration};
    use chaz_core::server::{self, BuildOptions, McpReadiness};
    use chaz_core::types::ConversationId;
    use eidetica::{Instance, NewAccount, backend::database::InMemory};
    use reqwest::{Method, StatusCode};
    use serenity::http::{ErrorResponse, Http, HttpError as SerenityHttpError};
    use serenity::model::channel::Message;
    use serenity::model::id::{ChannelId, MessageId, UserId};
    use std::collections::{HashMap, HashSet};
    use std::path::Path;
    use std::sync::Arc;
    use std::task::{Context, Waker};
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio::sync::{Mutex, Notify};
    use tokio::time::timeout;

    const TEST_CHANNEL: ChannelId = ChannelId::new(7);
    const TEST_PROMPT: MessageId = MessageId::new(8);
    const TEST_REQUEST: &str = "test-request";

    async fn offline_discord_http() -> (TcpListener, Arc<Http>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = serenity::http::HttpBuilder::new("offline")
            .client(reqwest::Client::builder().no_proxy().build().unwrap())
            .proxy(format!("http://{}", listener.local_addr().unwrap()))
            .ratelimiter_disabled(true)
            .build();
        (listener, Arc::new(http))
    }

    #[tokio::test]
    async fn shutdown_joins_serenity_before_first_runner_and_drains_admitted_message() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let (mut generation, handler) = inbound_handler(dir.path(), None).await;
            let (listener, http) = offline_discord_http().await;
            let gateway = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut method = [0; 4];
                socket.read_exact(&mut method).await.unwrap();
                assert_eq!(&method, b"GET ");
                let body = r#"{"url":"ws://127.0.0.1:1"}"#;
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                listener
            });
            let attachment = handler.attached.lock().await;
            let (started, manager) = tokio::sync::oneshot::channel();
            let callback = handler.clone();
            generation.spawn_isolated(async move {
                let client = serenity::client::ClientBuilder::new_with_http(
                    Arc::try_unwrap(http).unwrap(), super::GatewayIntents::empty(),
                ).await?;
                assert!(client.shard_manager.runners.lock().await.is_empty());
                let mut message = Box::pin(callback.handle_message(client.http.clone(), inbound_message(11, "during shutdown")));
                assert!(message.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
                started.send(Arc::downgrade(&client.shard_manager)).unwrap();
                callback.outbound.stopped().await;
                client.shard_manager.shutdown_all().await;
                Ok(())
            });
            let manager = manager.await.unwrap();
            let _listener = gateway.await.unwrap();
            generation.shutdown(CleanupCause::Explicit).await.unwrap();
            drop(attachment);
            assert!(manager.upgrade().is_none(), "Serenity retained the shard manager");
            let (conv, db) = handler.server.registry().find_channel_session(
                &handler.owning_agent_entry().unwrap(), &handler.login_id, "discord", &handler.login_id, "7",
            ).await.unwrap().unwrap();
            assert_eq!(Session::try_new(conv, db).await.unwrap().entries().len(), 1);
        }).await.expect("gateway and writer must finish together");
    }

    #[tokio::test]
    async fn fence_cancels_discord_retry_and_rejects_late_callbacks_and_sends() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let (mut generation, handler) = inbound_handler(dir.path(), None).await;
            let (listener, http) = offline_discord_http().await;
            let send = || super::send_chunk(handler.outbound.clone(), http.clone(), TEST_CHANNEL, super::OutboundChunk {
                body: "reply".into(), idempotency_key: "stable".into(), matrix_reply: None,
            });
            let mut delivery = Box::pin(send());
            // Prove a transient error actually triggered a retry. Withhold its response.
            let retry = async {
                let post = async || {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut method = [0; 5];
                    socket.read_exact(&mut method).await.unwrap();
                    assert_eq!(&method, b"POST ");
                    socket
                };
                let mut first = post().await;
                first.write_all(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").await.unwrap();
                post().await
            };
            let _socket = tokio::select! {
                result = &mut delivery => panic!("delivery ended before retry: {result:?}"),
                socket = retry => socket,
            };
            generation.shutdown(CleanupCause::Explicit).await.unwrap();
            assert!(delivery.await.unwrap_err().is::<DeliveryStopped>());
            assert!(send().await.unwrap_err().is::<DeliveryStopped>());
            super::while_open(&handler.outbound, async {
                handler.handle_message(http.clone(), inbound_message(12, "!chaz help")).await.unwrap();
            }).await;
            assert!(handler.seen_messages.lock().await.is_empty());
            assert!(std::pin::pin!(listener.accept()).poll(&mut Context::from_waker(Waker::noop())).is_pending());
        }).await.expect("fencing must stop a pending retry without waiting on Discord");
    }

    #[tokio::test]
    async fn canceled_callback_leaves_admitted_db_read_for_drain() {
        use tokio::sync::oneshot;

        timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let (mut generation, handler) = inbound_handler(dir.path(), None).await;
            let scope = &handler.outbound;
            let (started, running) = oneshot::channel();
            let (release, wait) = oneshot::channel();
            let (finish, mut finished) = oneshot::channel();
            let mut callback = Box::pin(super::while_open(scope, async {
                super::read_in_generation(scope, async move {
                    started.send(()).unwrap();
                    wait.await.unwrap();
                    finish.send(()).unwrap();
                })
                .await;
                panic!("callback continued past the suspended read");
            }));
            tokio::select! {
                result = running => result.unwrap(),
                () = &mut callback => panic!("read did not suspend"),
            }

            let mut shutdown = Box::pin(generation.shutdown(CleanupCause::Explicit));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(shutdown.as_mut().poll(&mut cx).is_pending());
            assert!(callback.as_mut().poll(&mut cx).is_ready());
            drop(callback);
            assert_eq!(
                finished.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            );
            assert!(shutdown.as_mut().poll(&mut cx).is_pending());

            let late: Option<()> = super::read_in_generation(scope, async {
                panic!("read started after the shutdown fence");
            })
            .await;
            assert!(late.is_none());
            release.send(()).unwrap();
            shutdown.await.unwrap();
            assert_eq!(finished.try_recv(), Ok(()), "drain did not finish the read");
        })
        .await
        .expect("callback cancellation must not strand a DB read");
    }

    async fn inbound_handler(
        dir: &Path,
        previous: Option<Instance>,
    ) -> (BridgeGeneration, Arc<Handler>) {
        let (instance, user) = if let Some(instance) = previous {
            let user = instance
                .login_account("inbound", "test-password")
                .await
                .unwrap();
            (instance, user)
        } else {
            let (instance, mut user) = Instance::create_backend(
                Box::new(InMemory::new()),
                NewAccount::with_password("inbound", "test-password"),
            )
            .await
            .unwrap();
            ensure_agent_db(&mut user, "default").await.unwrap();
            instance.enable_sync().await.unwrap();
            (instance, user)
        };
        let mut config = Config {
            execution: Some(ExecutionRole::Client),
            eidetica: Some(EideticaConfig {
                connection: "memory://inbound".into(),
                login: EideticaLoginConfig {
                    username: "inbound".into(),
                    password: Some("test-password".into()),
                },
                sync: None,
            }),
            ..Default::default()
        };
        let built = server::build(
            &mut config,
            instance,
            user,
            BuildOptions {
                config_path: dir.join("config.yaml"),
                run_routine_engine: false,
                run_agent_loop: false,
                extra_auto_approved_tools: Vec::new(),
                mcp_readiness: McpReadiness::Deferred,
                targeted_session: None,
            },
        )
        .await
        .unwrap();
        let generation = BridgeGeneration::new(built, Arc::new(Notify::new()));
        let handler = Handler {
            outbound: generation.outbound_scope(),
            server: generation.server(),
            login_id: "test-login".into(),
            owning_agent: "default".into(),
            secrets: generation.secret_store(),
            config,
            allowed_users: Default::default(),
            attached: Default::default(),
            seen_messages: Default::default(),
            message_counts: Default::default(),
            pending: Arc::default(),
            bot_id: Default::default(),
        };
        (generation, Arc::new(handler))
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
            let dir = tempfile::tempdir().unwrap();
            let (listener, http) = offline_discord_http().await;
            let (mut generation, handler) = inbound_handler(dir.path(), None).await;
            let msg = inbound_message(11, "!chaz name retained-alias");
            tokio::task::yield_now().await;
            let mut callback = Box::pin(handler.handle_message(http, msg));
            let mut cx = Context::from_waker(Waker::noop());
            // Admit the real command, then fence and drop the callback before
            // its spawned work can run. Draining only the binding loses the rename.
            assert!(callback.as_mut().poll(&mut cx).is_pending());
            let mut shutdown = Box::pin(generation.shutdown(CleanupCause::Explicit));
            assert!(shutdown.as_mut().poll(&mut cx).is_pending());
            assert!(matches!(
                callback.as_mut().poll(&mut cx),
                std::task::Poll::Ready(Ok(()))
            ));
            drop(callback);
            shutdown.await.unwrap();

            let registry = handler.server.registry();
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
            assert!(
                std::pin::pin!(listener.accept()).poll(&mut cx).is_pending(),
                "a canceled rename must not send a Discord reply"
            );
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
        let dir = tempfile::tempdir().unwrap();
        let (listener, http) = offline_discord_http().await;
        let (mut generation, handler) = inbound_handler(dir.path(), None).await;
        let instance = generation.instance();
        let agent = handler.owning_agent_entry().unwrap();
        let channel = TEST_CHANNEL.get().to_string();
        let registry = handler.server.registry();
        let login = &handler.login_id;
        let find = || registry.find_channel_session(&agent, login, "discord", login, &channel);
        let attachment = if after_publication {
            Some(handler.attached.lock().await)
        } else {
            None
        };

        let first = inbound_message(11, "first inbound");
        tokio::task::yield_now().await;
        let mut callback = Box::pin(handler.handle_message(http.clone(), first));
        let mut cx = Context::from_waker(Waker::noop());
        // On this runtime the registered write cannot start until we yield.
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
        let mut shutdown = Box::pin(generation.shutdown(CleanupCause::Explicit));
        assert!(shutdown.as_mut().poll(&mut cx).is_pending());
        drop(callback);
        drop(attachment);
        shutdown.await.unwrap();

        let (conv, db) = find()
            .await
            .unwrap()
            .expect("drain must leave a published session");
        let sid = db.root_id().to_string();
        if let Some(published) = published {
            assert_eq!(published, sid);
        }
        let session = Session::try_new(conv, db).await.unwrap();
        assert_eq!(session.entries().len(), 1, "drain must commit the inbound");

        let late = inbound_message(13, "stale inbound");
        assert!(
            handler
                .handle_message(http.clone(), late)
                .await
                .unwrap_err()
                .is::<super::DeliveryStopped>()
        );

        let (mut next_generation, next) = inbound_handler(dir.path(), Some(instance)).await;
        let second = inbound_message(12, "second inbound");
        next.handle_message(http.clone(), second.clone())
            .await
            .unwrap();
        next.handle_message(http, second).await.unwrap();
        next_generation
            .shutdown(CleanupCause::Explicit)
            .await
            .unwrap();

        let registry = next.server.registry();
        let (conv, db) = registry
            .find_channel_session(&agent, login, "discord", login, &channel)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(db.root_id().to_string(), sid);
        let session = Session::try_new(conv, db).await.unwrap();
        assert_eq!(
            session.entries().len(),
            2,
            "stale and replayed inbounds must not write"
        );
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
        assert!(
            std::pin::pin!(listener.accept()).poll(&mut cx).is_pending(),
            "inbound drain must not send a Discord reply"
        );
    }

    async fn pending_prompt(handler: &Handler) -> eidetica::Database {
        let (_, db) = handler
            .channel_session(
                &handler.owning_agent_entry().unwrap(),
                &TEST_CHANNEL.get().to_string(),
            )
            .await
            .unwrap();
        handler.pending.slots.lock().await.insert(
            TEST_PROMPT,
            PendingApproval {
                session_db: db.clone(),
                request_id: TEST_REQUEST.into(),
                channel_id: TEST_CHANNEL,
                seq: 0,
            },
        );
        db
    }

    async fn approval_callback(
        handler: &Handler,
        http: &Http,
        reaction: bool,
    ) -> anyhow::Result<()> {
        if reaction {
            let add = serenity::json::from_str(
                r#"{"user_id":"9","channel_id":"7","message_id":"8","emoji":{"name":"❌"},"burst":false,"type":0}"#,
            )
            .unwrap();
            handle_approval_reaction(
                &handler.outbound,
                add,
                &handler.pending,
                Some(UserId::new(10)),
                &HashSet::from([9]),
                http,
            )
            .await
        } else {
            resolve_pending_approval(
                &handler.outbound,
                http,
                TEST_CHANNEL,
                &handler.pending,
                "9".into(),
                true,
            )
            .await
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn canceled_approval_callbacks_leave_admitted_decisions_for_drain() {
        timeout(Duration::from_secs(10), async {
            for (reaction, expected) in [
                (false, ApprovalDecision::Approve),
                (true, ApprovalDecision::Deny),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let (mut generation, handler) = inbound_handler(dir.path(), None).await;
                let db = pending_prompt(&handler).await;
                let (listener, http) = offline_discord_http().await;
                tokio::task::yield_now().await;
                let mut callback = Box::pin(approval_callback(&handler, &http, reaction));
                let mut cx = Context::from_waker(Waker::noop());
                let slots = &handler.pending.slots;
                // Register without yielding to the generation-owned write.
                assert!(callback.as_mut().poll(&mut cx).is_pending());
                drop(callback);
                assert!(slots.try_lock().unwrap().contains_key(&TEST_PROMPT));
                let mut shutdown = Box::pin(generation.shutdown(CleanupCause::Explicit));
                assert!(shutdown.as_mut().poll(&mut cx).is_pending());
                shutdown.await.unwrap();

                assert!(slots.lock().await.is_empty());
                let session = Session::try_new(ConversationId(db.root_id().to_string()), db)
                    .await
                    .unwrap();
                assert_eq!(session.entries().len(), 1);
                assert_eq!(
                    existing_decision(session.entries(), TEST_REQUEST),
                    Some(expected)
                );
                assert!(std::pin::pin!(listener.accept()).poll(&mut cx).is_pending());
            }
        })
        .await
        .expect("admitted approval decisions must drain without a Discord response");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn admitted_approvals_never_move_to_a_replacement_prompt() {
        timeout(Duration::from_secs(10), async {
            for reaction in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let (mut generation, handler) = inbound_handler(dir.path(), None).await;
                let db = pending_prompt(&handler).await;
                let (_listener, http) = offline_discord_http().await;
                tokio::task::yield_now().await;
                let mut cx = Context::from_waker(Waker::noop());
                // Both callbacks bind to the original before either parent can run.
                if reaction {
                    let mut deny = Box::pin(approval_callback(&handler, &http, true));
                    assert!(deny.as_mut().poll(&mut cx).is_pending());
                }
                let mut approve = Box::pin(approval_callback(&handler, &http, false));
                assert!(approve.as_mut().poll(&mut cx).is_pending());
                drop(approve);
                // With no competitor, retire the original and reuse its ID to
                // exercise the sequence check as well as the target binding.
                let replacement = if reaction {
                    MessageId::new(11)
                } else {
                    TEST_PROMPT
                };
                handler.pending.slots.try_lock().unwrap().insert(
                    replacement,
                    PendingApproval {
                        session_db: db.clone(),
                        request_id: "replacement".into(),
                        channel_id: TEST_CHANNEL,
                        seq: 1,
                    },
                );
                generation.shutdown(CleanupCause::Explicit).await.unwrap();

                let session = Session::try_new(ConversationId(db.root_id().to_string()), db)
                    .await
                    .unwrap();
                assert_eq!(existing_decision(session.entries(), "replacement"), None);
                assert_eq!(session.entries().len(), usize::from(reaction));
                let original = existing_decision(session.entries(), TEST_REQUEST);
                if reaction {
                    // The registered tasks can run in either order.
                    assert!(matches!(
                        original,
                        Some(ApprovalDecision::Approve | ApprovalDecision::Deny)
                    ));
                } else {
                    assert_eq!(original, None);
                }
                let slots = handler.pending.slots.lock().await;
                assert_eq!(slots.len(), 1);
                assert_eq!(slots[&replacement].request_id, "replacement");
            }
        })
        .await
        .expect("competing approval decisions must drain against their original target");
    }

    #[tokio::test]
    async fn fenced_approval_callbacks_leave_the_prompt_untouched() {
        timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let (mut generation, handler) = inbound_handler(dir.path(), None).await;
            let db = pending_prompt(&handler).await;
            let (_listener, http) = offline_discord_http().await;
            generation.shutdown(CleanupCause::Explicit).await.unwrap();

            for reaction in [false, true] {
                let err = approval_callback(&handler, &http, reaction)
                    .await
                    .unwrap_err();
                assert!(err.is::<DeliveryStopped>());
            }
            let slots = &handler.pending.slots;
            assert!(slots.lock().await.contains_key(&TEST_PROMPT));
            let session = Session::try_new(ConversationId(db.root_id().to_string()), db)
                .await
                .unwrap();
            assert!(session.entries().is_empty());
        })
        .await
        .expect("fenced approval callbacks must not wait for Discord");
    }

    #[tokio::test]
    async fn fencing_cancels_inflight_approval_replies() {
        use tokio::io::AsyncReadExt;

        timeout(Duration::from_secs(10), async {
            for (reaction, has_prompt) in [(false, false), (false, true), (true, true)] {
                let dir = tempfile::tempdir().unwrap();
                let (mut generation, handler) = inbound_handler(dir.path(), None).await;
                if has_prompt {
                    let db = pending_prompt(&handler).await;
                    if reaction {
                        // A reaction to an expired request has a reply to fence.
                        let sid = ConversationId(db.root_id().to_string());
                        let mut session = Session::try_new(sid, db).await.unwrap();
                        let decision = approval_decision_entry(
                            "daemon", TEST_REQUEST, ApprovalDecision::TimedOut,
                        );
                        session.add_entry(decision).await.unwrap();
                    }
                }
                let (listener, http) = offline_discord_http().await;
                let mut callback = Box::pin(approval_callback(&handler, &http, reaction));
                let request = async {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut method = [0; 5];
                    socket.read_exact(&mut method).await.unwrap();
                    assert_eq!(&method, b"POST ");
                    socket
                };
                // Keep the response withheld until the inner callback exits.
                let _socket = tokio::select! {
                    socket = request => socket,
                    result = &mut callback => panic!("approval callback exited before POST: {result:?}"),
                };
                generation.shutdown(CleanupCause::Explicit).await.unwrap();
                callback.await.unwrap();
            }
        })
        .await
        .expect("shutdown must cancel an in-flight approval reply");
    }

    #[tokio::test]
    async fn failed_approval_writes_do_not_acknowledge_or_consume_the_prompt() {
        timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let (mut generation, handler) = inbound_handler(dir.path(), None).await;
            let db = pending_prompt(&handler).await;
            let read_only = eidetica::Database::open(&generation.instance(), db.root_id())
                .await
                .unwrap();
            let slots = &handler.pending.slots;
            slots.lock().await.get_mut(&TEST_PROMPT).unwrap().session_db = read_only;

            for id in [None, Some(TEST_PROMPT)] {
                let notice = handler
                    .pending
                    .decide(
                        &handler.outbound,
                        TEST_CHANNEL,
                        id,
                        "9".into(),
                        ApprovalDecision::Approve,
                    )
                    .await
                    .unwrap();
                assert_eq!(notice, Some(APPROVAL_WRITE_FAILED));
                assert!(slots.lock().await.contains_key(&TEST_PROMPT));
            }
            let sid = ConversationId(db.root_id().to_string());
            let session = Session::try_new(sid.clone(), db.clone()).await.unwrap();
            assert!(session.entries().is_empty());

            slots.lock().await.get_mut(&TEST_PROMPT).unwrap().session_db = db.clone();
            let notice = handler
                .pending
                .decide(
                    &handler.outbound,
                    TEST_CHANNEL,
                    Some(TEST_PROMPT),
                    "9".into(),
                    ApprovalDecision::Deny,
                )
                .await
                .unwrap();
            assert_eq!(notice, None, "a successful reaction doesn't need a reply");
            generation.shutdown(CleanupCause::Explicit).await.unwrap();
            assert!(slots.lock().await.is_empty());
            let session = Session::try_new(sid, db).await.unwrap();
            assert_eq!(session.entries().len(), 1);
            assert_eq!(
                existing_decision(session.entries(), TEST_REQUEST),
                Some(ApprovalDecision::Deny)
            );
        })
        .await
        .expect("a failed approval write must leave the prompt available for retry");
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
