//! Session, Matrix-channel, scheduler, and LLM-config handlers.
//!
//! These are the "operate on the current session" commands: list, create,
//! switch, info, name, share/sync, compact, print, channel listing,
//! scheduler pointers, and per-session LLM config (model/role/backend).

use crate::server::Server;
use crate::session::{EntryType, Session, SessionIndex, SessionRegistry};
use crate::types::ConversationId;
use futures::{StreamExt, TryStreamExt, stream};

use super::{CommandContext, CommandOutcome, SessionInfo, SessionSwitch};

// -----------------------------------------------------------------------------
// Session CRUD
// -----------------------------------------------------------------------------

pub(super) async fn list_sessions(ctx: &CommandContext<'_>) -> CommandOutcome {
    match collect_session_infos(ctx.server.registry()).await {
        Ok(sessions) => CommandOutcome::SessionsList(sessions),
        Err(e) => CommandOutcome::Error(format!("Failed to list sessions: {e}")),
    }
}

/// Build the complete session listing without requiring a current session.
/// One-shot `/sessions` uses this so a read-only catalog command does not
/// manufacture and attach a throwaway CLI session first.
pub async fn collect_session_infos(registry: &SessionRegistry) -> anyhow::Result<Vec<SessionInfo>> {
    let indices = registry.list_sessions().await?;
    let mut sessions: Vec<_> = stream::iter(indices)
        .map(|index| try_load_session_metadata(registry, index))
        .buffer_unordered(8)
        .try_collect()
        .await?;

    sort_session_infos(&mut sessions);

    Ok(sessions)
}

/// Load mutable metadata for one picker row without constructing a `Session`
/// or reading its transcript. A failed open leaves the catalog row usable.
pub async fn load_session_metadata(registry: &SessionRegistry, index: SessionIndex) -> SessionInfo {
    try_load_session_metadata(registry, index.clone())
        .await
        .unwrap_or_else(|_| SessionInfo::placeholder(&index))
}

/// Fallible picker row read: a failed read leaves the caller's cached row intact.
pub async fn try_load_session_metadata(
    registry: &SessionRegistry,
    index: SessionIndex,
) -> anyhow::Result<SessionInfo> {
    let (_conv_id, db) = if crate::session::workers::is_worker_source(index.source.as_deref()) {
        registry.open_worker_session(&index.session_db_id).await?
    } else {
        registry.open_session(&index.session_db_id).await?
    };
    let meta = crate::session::try_read_meta_from_db(&db).await?;
    Ok(SessionInfo {
        session_db_id: index.session_db_id,
        agent_name: meta.agent_name,
        name: meta.name.or(index.name),
        description: meta.description,
        bridge: index.bridge,
        created_at: index.created_at,
        status: index.status,
        loaded: true,
    })
}

/// Order sessions for display: most-recently created first, with legacy
/// (`created_at = None`) sessions sorted to the end so fresh sessions are
/// always near the top. Rows patch in place by id and never reorder as lazy
/// metadata arrives.
pub fn sort_session_infos(sessions: &mut [SessionInfo]) {
    sessions.sort_by(|a, b| match (a.created_at, b.created_at) {
        (Some(x), Some(y)) => y.cmp(&x),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.session_db_id.cmp(&b.session_db_id),
    });
}

pub(super) async fn new_session(group: Option<&str>, server: &Server) -> CommandOutcome {
    // Resolve the requested group before creating anything — a typo
    // should report the known groups, not strand an empty session.
    if let Some(name) = group
        && server.agent_group(name).is_none()
    {
        return CommandOutcome::Error(format!(
            "Unknown agent group '{name}'. {}",
            known_groups_hint(server)
        ));
    }
    let (conv_id, db) = match server.registry().create_session(Some("tui")).await {
        Ok(r) => r,
        Err(e) => return CommandOutcome::Error(format!("Failed to create session: {e}")),
    };
    let session_db_id = db.root_id().to_string();
    // Mirror routing reality in `meta.agents` so `/agents` and the
    // per-agent model picker reflect the agent that will actually answer.
    let _ = server.auto_attach_agents(&session_db_id, group).await;
    let agent = server
        .registry()
        .resolve_agent(&session_db_id, None, server.agent_index())
        .await;
    CommandOutcome::SessionSwitched(Box::new(SessionSwitch {
        session_db_id,
        conv_id,
        db,
        agent_name: agent.map(|agent| agent.name).unwrap_or_default(),
        session_name: None,
    }))
}

/// One-line tail for "unknown group" errors, naming what *is* configured.
fn known_groups_hint(server: &Server) -> String {
    let names = server.agent_group_names();
    if names.is_empty() {
        "No agent groups are configured (set `agent_groups:` in the config).".to_string()
    } else {
        format!("Known groups: {}", names.join(", "))
    }
}

pub(super) async fn list_agent_groups(ctx: &CommandContext<'_>) -> CommandOutcome {
    let names = ctx.server.agent_group_names();
    if names.is_empty() {
        return CommandOutcome::Text(
            "No agent groups configured. Add an `agent_groups:` block to the config to \
             start sessions with a named roster (`/new <group>`)."
                .to_string(),
        );
    }
    let mut out = String::from("Agent groups (start one with `/new <group>`):\n");
    for name in names {
        let members = ctx.server.agent_group(&name).unwrap_or_default();
        let members = if members.is_empty() {
            "(empty — attaches no agents)".to_string()
        } else {
            members.join(", ")
        };
        out.push_str(&format!("  {name}: {members}\n"));
    }
    let defaults = ctx.server.default_agents();
    if !defaults.is_empty() {
        out.push_str(&format!("  (default): {}\n", defaults.join(", ")));
    }
    CommandOutcome::Text(out)
}

pub(super) async fn switch_session(identifier: &str, server: &Server) -> CommandOutcome {
    let (conv_id, db) = match server.registry().resolve_session(identifier).await {
        Ok(r) => r,
        Err(e) => return CommandOutcome::Error(format!("Failed to switch session: {e}")),
    };

    let session_db_id = db.root_id().to_string();
    let meta = match crate::session::try_read_meta_from_db(&db).await {
        Ok(meta) => meta,
        Err(e) => return CommandOutcome::Error(format!("Failed to read session metadata: {e}")),
    };

    let agent = server
        .registry()
        .resolve_agent(&session_db_id, None, server.agent_index())
        .await;

    CommandOutcome::SessionSwitched(Box::new(SessionSwitch {
        session_db_id,
        conv_id,
        db,
        agent_name: agent.map(|agent| agent.name).unwrap_or_default(),
        session_name: meta.name,
    }))
}

pub(super) async fn info(ctx: &CommandContext<'_>) -> CommandOutcome {
    let session = match Session::try_new(
        ConversationId(ctx.session_db_id.to_string()),
        ctx.session_db.clone(),
    )
    .await
    {
        Ok(session) => session,
        Err(e) => return CommandOutcome::Error(format!("Failed to read session: {e}")),
    };
    let entries = session.entries();
    let msg_count = entries
        .iter()
        .filter(|e| e.entry_type == EntryType::Message)
        .count();
    let tool_count = entries
        .iter()
        .filter(|e| e.entry_type == EntryType::ToolCall)
        .count();
    let directive_count = entries
        .iter()
        .filter(|e| e.entry_type == EntryType::Directive)
        .count();
    let error_count = entries
        .iter()
        .filter(|e| e.entry_type == EntryType::Error)
        .count();
    let name_line = match ctx.session_name {
        Some(n) => format!("\nName: {n}"),
        None => String::new(),
    };
    // Lenient read: a browse-only line must not make `/info` itself fail
    // on a session whose other metadata fields are malformed.
    let description_line = crate::session::read_meta_from_db(ctx.session_db)
        .await
        .description
        .map(|d| format!("\nDescription: {d}"))
        .unwrap_or_default();
    let channels = match ctx
        .server
        .registry()
        .channels_for_session(ctx.session_db_id)
        .await
    {
        Ok(channels) => channels,
        Err(e) => return CommandOutcome::Error(format!("Failed to read channels: {e}")),
    };
    let channels_line = if channels.is_empty() {
        String::new()
    } else {
        let rooms: Vec<String> = channels.into_iter().map(|(_t, _l, c)| c).collect();
        format!("\nMatrix rooms: {}", rooms.join(", "))
    };
    let usage_line = format_usage_summary(entries);
    CommandOutcome::Text(format!(
        "Session: {}{name_line}{description_line}\nAgent: {}{channels_line}\nTotal entries: {}\nMessages: {msg_count} | Directives: {directive_count} | Tool calls: {tool_count} | Errors: {error_count}{usage_line}",
        ctx.session_db_id,
        ctx.current_agent,
        entries.len(),
    ))
}

/// Roll up `ResponseMetadata` across every entry in the session and render
/// it as one or two extra lines for `/info`. Returns the empty string when
/// no entries carry metadata (legacy sessions or sessions whose backend
/// didn't surface usage). One entry's metadata can summarize multiple model
/// requests, so neither count represents individual calls.
fn format_usage_summary(entries: &[crate::session::SessionEntry]) -> String {
    let mut summaries = 0u32;
    let mut prompt = 0u64;
    let mut completion = 0u64;
    let mut cached = 0u64;
    let mut cost: f64 = 0.0;
    let mut saw_cost = false;
    let mut models: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    for entry in entries {
        let Some(m) = &entry.metadata else { continue };
        summaries += 1;
        prompt += m.usage.prompt_tokens as u64;
        completion += m.usage.completion_tokens as u64;
        cached += m.usage.cached_tokens.unwrap_or(0) as u64;
        if let Some(c) = m.usage.cost_usd {
            cost += c;
            saw_cost = true;
        }
        if !m.model.is_empty() {
            *models.entry(m.model.clone()).or_insert(0) += 1;
        }
    }
    let summary_label = match summaries {
        0 => return String::new(),
        1 => "usage summary",
        _ => "usage summaries",
    };
    let cached_part = if cached > 0 {
        format!(" ({cached} cached)")
    } else {
        String::new()
    };
    let cost_part = if saw_cost {
        format!(" | ${cost:.4}")
    } else {
        String::new()
    };
    let mut out = format!(
        "\nLLM usage: {summaries} {summary_label} | {prompt} prompt + {completion} completion{cached_part}{cost_part}"
    );
    if !models.is_empty() {
        let mut pairs: Vec<(String, u32)> = models.into_iter().collect();
        pairs.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let rendered: Vec<String> = pairs
            .into_iter()
            .map(|(name, n)| format!("{name} ({n})"))
            .collect();
        out.push_str(&format!(
            "\nModels (usage summaries): {}",
            rendered.join(", ")
        ));
    }
    out
}

pub(super) async fn list_costs(ctx: &CommandContext<'_>) -> CommandOutcome {
    let registry = ctx.server.registry();
    match crate::session::usage::collect_usage(registry, &Default::default()).await {
        Ok(rollup) => CommandOutcome::Text(crate::session::usage::render_text(&rollup)),
        Err(e) => CommandOutcome::Error(format!("Failed to collect usage: {e}")),
    }
}

pub(super) async fn name_session(name: &str, ctx: &CommandContext<'_>) -> CommandOutcome {
    if name.is_empty() {
        return CommandOutcome::Error("Usage: name <alias>".to_string());
    }
    match ctx
        .server
        .registry()
        .set_session_name(ctx.session_db_id, name.to_string())
        .await
    {
        Ok(()) => CommandOutcome::Text(format!("Session named '{name}'. Use it with join {name}.")),
        Err(e) => CommandOutcome::Error(format!("Failed to name session: {e}")),
    }
}

pub(super) async fn clear_session_name(ctx: &CommandContext<'_>) -> CommandOutcome {
    match ctx
        .server
        .registry()
        .clear_session_name(ctx.session_db_id)
        .await
    {
        Ok(()) => CommandOutcome::Text("Session name cleared.".to_string()),
        Err(e) => CommandOutcome::Error(format!("Failed to clear name: {e}")),
    }
}

/// Set (`Some`) or clear (`None`) the browse-only description through the
/// shared validated path, using the caller's own session handle so the
/// session's write authorization applies.
pub(super) async fn set_description(
    description: Option<&str>,
    ctx: &CommandContext<'_>,
) -> CommandOutcome {
    match crate::session::set_session_description(ctx.session_db, description).await {
        Ok(Some(text)) => CommandOutcome::Text(format!("Session description set: {text}")),
        Ok(None) => CommandOutcome::Text("Session description cleared.".to_string()),
        Err(e) => CommandOutcome::Error(format!("Failed to update description: {e}")),
    }
}

pub(super) async fn share(ctx: &CommandContext<'_>) -> CommandOutcome {
    let instance = ctx.server.registry().instance();
    if instance.sync().is_none() {
        return CommandOutcome::Error("Sync not enabled".to_string());
    }
    let db_id = ctx.session_db.root_id().clone();
    let ticket = match ctx.server.registry().share_for(&db_id).await {
        Ok(t) => t,
        Err(e) => return CommandOutcome::Error(format!("Failed to share session: {e}")),
    };
    CommandOutcome::Text(format!(
        "Share this ticket to sync the current session:\n\n{ticket}"
    ))
}

pub(super) async fn interrupted(ctx: &CommandContext<'_>) -> CommandOutcome {
    match ctx.server.interrupted_turns(ctx.session_db_id).await {
        Ok(turns) if turns.is_empty() => CommandOutcome::Text("No interrupted turns.".into()),
        Ok(turns) => CommandOutcome::Text(
            turns
                .into_iter()
                .map(|turn| {
                    format!(
                        "{}\tattempt {}\tinterrupted; retry explicitly with `/retry {}`",
                        turn.request_id, turn.attempt_id, turn.request_id
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        Err(error) => {
            CommandOutcome::Error(format!("Failed to inspect interrupted turns: {error}"))
        }
    }
}

pub(super) async fn retry_interrupted(
    raw_request_id: &str,
    ctx: &CommandContext<'_>,
) -> CommandOutcome {
    let request_id = crate::session::TurnRequestId::parse(raw_request_id);
    let interrupted = match ctx.server.interrupted_turns(ctx.session_db_id).await {
        Ok(turns) => turns,
        Err(error) => return CommandOutcome::Error(format!("Retry refused: {error}")),
    };
    let Some(target) = interrupted
        .into_iter()
        .find(|turn| turn.request_id == request_id)
    else {
        return CommandOutcome::Error(format!(
            "Retry refused: turn request {request_id} is not interrupted"
        ));
    };
    submit_command(
        crate::session::SessionCommand::Retry {
            target_request_id: request_id,
            expected_interrupted_attempt_id: target.attempt_id,
        },
        ctx,
    )
    .await
}

/// Disable sync on the current session so this peer stops serving it.
pub(super) async fn unshare(ctx: &CommandContext<'_>) -> CommandOutcome {
    let db_id = ctx.session_db.root_id().clone();
    match ctx.server.registry().disable_sync_for(&db_id).await {
        Ok(()) => CommandOutcome::Text(
            "Sync disabled for this session — it is no longer shared.".to_string(),
        ),
        Err(e) => CommandOutcome::Error(format!("Failed to disable sync: {e}")),
    }
}

pub(super) async fn sync_ticket(ticket_str: &str, ctx: &CommandContext<'_>) -> CommandOutcome {
    let ticket: eidetica::sync::DatabaseTicket = match ticket_str.parse() {
        Ok(t) => t,
        Err(e) => return CommandOutcome::Error(format!("Invalid ticket: {e}")),
    };
    let db_id = ticket.database_id().clone();
    // Sessions don't have a Read mode today (no read-only spectator UX), so
    // /sync always requests Write. If the requester's pubkey is preseeded
    // the sync proceeds; otherwise eidetica queues a bootstrap request.
    match ctx
        .server
        .registry()
        .request_db_access(&ticket, eidetica::auth::types::Permission::Write(10))
        .await
    {
        Ok(crate::session::BootstrapOutcome::Approved) => {}
        Ok(crate::session::BootstrapOutcome::Pending {
            request_id,
            message: _,
        }) => {
            return CommandOutcome::Text(format!(
                "Bootstrap request {request_id} pending the owner's approval. \
                 Re-run `/sync <ticket>` after they run `/sharing approve {request_id}`."
            ));
        }
        Err(e) => return CommandOutcome::Error(format!("Bootstrap failed: {e}")),
    }
    if let Err(e) = ctx.server.registry().enable_sync_for(&db_id).await {
        return CommandOutcome::Error(format!(
            "Synced {db_id} but failed to enable ongoing sync: {e}"
        ));
    }
    CommandOutcome::Text(format!("Synced database {db_id}. Use sessions to find it."))
}

pub(super) async fn compact(ctx: &CommandContext<'_>) -> CommandOutcome {
    let source_snapshot = match ctx.session_db.snapshot().await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            return CommandOutcome::Error(format!("Failed to snapshot session: {error}"));
        }
    };
    submit_command(
        crate::session::SessionCommand::Compact { source_snapshot },
        ctx,
    )
    .await
}

/// Submit an on-demand name/description request to the session's executor.
pub(super) async fn generate_metadata(ctx: &CommandContext<'_>) -> CommandOutcome {
    let source_snapshot = match ctx.session_db.snapshot().await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            return CommandOutcome::Error(format!("Failed to snapshot session: {error}"));
        }
    };
    submit_command(
        crate::session::SessionCommand::GenerateMetadata { source_snapshot },
        ctx,
    )
    .await
}

async fn submit_command(
    command: crate::session::SessionCommand,
    ctx: &CommandContext<'_>,
) -> CommandOutcome {
    let command_id = crate::session::TurnRequestId::parse(uuid::Uuid::new_v4().to_string());
    let request = crate::session::SessionCommandRequest {
        command_id: command_id.clone(),
        sender: ctx.current_agent.to_string(),
        created_at: chrono::Utc::now(),
        command,
    };
    let observer = match ctx.server.observe_session_command(ctx.session_db_id).await {
        Ok(observer) => observer,
        Err(error) => {
            return CommandOutcome::Error(format!(
                "Command {command_id} was not submitted: {error}"
            ));
        }
    };
    let session = match Session::try_new(
        ConversationId(ctx.session_db_id.to_string()),
        ctx.session_db.clone(),
    )
    .await
    {
        Ok(session) => session,
        Err(e) => return CommandOutcome::Error(format!("Failed to read session: {e}")),
    };
    if let Err(error) = session.submit_command(request).await {
        return CommandOutcome::Error(format!("Command {command_id} was not submitted: {error}"));
    }
    let waited = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        observer.wait(&command_id),
    )
    .await;
    match waited {
        Ok(Ok(result)) => match result.outcome {
            crate::session::SessionCommandOutcome::Unknown { kind, .. } => CommandOutcome::Error(
                format!("Command {command_id} has unsupported outcome: {kind}"),
            ),
            crate::session::SessionCommandOutcome::Compact { summary } => {
                CommandOutcome::Text(format!(
                    "Session compacted by command {command_id}. Summary ({} chars) persisted.",
                    summary.len()
                ))
            }
            crate::session::SessionCommandOutcome::MetadataGenerated {
                name,
                description,
                notes,
            } => {
                let mut lines = Vec::new();
                if let Some(name) = name {
                    lines.push(format!("Session name set: {name}"));
                }
                if let Some(description) = description {
                    lines.push(format!("Session description set: {description}"));
                }
                lines.extend(notes.into_iter().map(|note| {
                    let mut note = note;
                    if let Some(first) = note.get(..1) {
                        note = first.to_uppercase() + &note[1..];
                    }
                    note
                }));
                CommandOutcome::Text(lines.join("\n"))
            }
            crate::session::SessionCommandOutcome::RetryAccepted { target_attempt_id } => {
                CommandOutcome::Text(format!(
                    "Retry command {command_id} accepted as attempt {target_attempt_id}."
                ))
            }
            crate::session::SessionCommandOutcome::Rejected { message }
            | crate::session::SessionCommandOutcome::Failed { message } => {
                CommandOutcome::Error(format!("Command {command_id} failed: {message}"))
            }
        },
        Ok(Err(error)) => CommandOutcome::Error(format!("Command {command_id}: {error}")),
        Err(_) => CommandOutcome::Error(format!(
            "Command {command_id} remains durable but did not finish within 30 seconds"
        )),
    }
}

/// Record a stop request in the session. The executor that owns the running
/// turn — this peer or another one — observes the entry and stops the turn;
/// the command itself touches no runtime state, so it works the same from a
/// bridge on a separate peer.
pub(super) async fn stop(ctx: &CommandContext<'_>) -> CommandOutcome {
    let mut session = Session::new(
        ConversationId(ctx.session_db_id.to_string()),
        ctx.session_db.clone(),
    )
    .await;
    match session.request_stop("user").await {
        Ok(true) => CommandOutcome::Text("Stop requested for the active turn.".to_string()),
        Ok(false) => CommandOutcome::Text("No running turn to stop.".to_string()),
        Err(e) => CommandOutcome::Error(format!("Failed to record stop request: {e}")),
    }
}

pub(super) async fn print_transcript(ctx: &CommandContext<'_>) -> CommandOutcome {
    let history = match Session::history(ctx.session_db).await {
        Ok(history) => history,
        Err(e) => return CommandOutcome::Error(format!("Failed to read session: {e}")),
    };
    match render_history(&history, ctx.current_agent).await {
        Ok(text) => CommandOutcome::Text(text),
        Err(e) => CommandOutcome::Error(format!("Failed to read session: {e}")),
    }
}

async fn render_history(
    history: &crate::session::HistoryRead<'_>,
    current_agent: &str,
) -> anyhow::Result<String> {
    let mut buf = String::new();
    for entry in history.display_rows().await? {
        let label: &str = if entry.sender == current_agent {
            "assistant"
        } else {
            entry.sender.as_str()
        };
        let type_label = match entry.kind {
            EntryType::Directive => " [directive]",
            EntryType::Summary => " [summary]",
            EntryType::Error => " [error]",
            _ => "",
        };
        if matches!(
            entry.kind,
            EntryType::Message | EntryType::Directive | EntryType::Summary | EntryType::Error
        ) {
            // Reply cues quote the user input a lineage-recorded assistant
            // reply actually answered, from signed scope rather than position.
            let cue = match &entry.reply_to {
                Some(preview) => format!(" (re: {preview})"),
                None => String::new(),
            };
            buf.push_str(&format!("{label}{type_label}{cue}: {}\n", entry.content));
        }
    }
    Ok(if buf.is_empty() {
        "(empty)".into()
    } else {
        buf
    })
}

// -----------------------------------------------------------------------------
// Matrix channels (listing is transport-neutral; attach/detach are per-bridge)
// -----------------------------------------------------------------------------

pub(super) async fn list_channels(ctx: &CommandContext<'_>) -> CommandOutcome {
    match ctx
        .server
        .registry()
        .channels_for_session(ctx.session_db_id)
        .await
    {
        Ok(channels) if channels.is_empty() => {
            CommandOutcome::Text("No Matrix rooms attached to this session.".to_string())
        }
        Ok(channels) => {
            let rooms: Vec<String> = channels.into_iter().map(|(_t, _l, c)| c).collect();
            CommandOutcome::Text(format!(
                "Matrix rooms attached to this session:\n  {}",
                rooms.join("\n  ")
            ))
        }
        Err(e) => CommandOutcome::Error(format!("Failed to list channels: {e}")),
    }
}

// -----------------------------------------------------------------------------
// LLM config (per-session)
// -----------------------------------------------------------------------------

pub(super) async fn model(arg: Option<String>, ctx: &CommandContext<'_>) -> CommandOutcome {
    let session = match Session::try_new(
        ConversationId(ctx.session_db_id.to_string()),
        ctx.session_db.clone(),
    )
    .await
    {
        Ok(session) => session,
        Err(e) => return CommandOutcome::Error(format!("Failed to read session: {e}")),
    };
    match arg {
        None => {
            // Mirror the runtime: per-agent override → per-session pin →
            // agent default → backend default. Matches what `runtime::execute`
            // routes to so the display agrees with reality.
            let meta = match session.try_read_meta().await {
                Ok(meta) => meta,
                Err(e) => {
                    return CommandOutcome::Error(format!("Failed to read session metadata: {e}"));
                }
            };
            let agent_default = ctx
                .server
                .agents()
                .get(ctx.current_agent)
                .and_then(|a| a.default_model.clone());
            let per_agent = meta.agent_models.get(ctx.current_agent).cloned();
            let effective = per_agent
                .clone()
                .or_else(|| meta.model.clone())
                .or(agent_default);
            let resolved = ctx.backend.resolve_model_name(effective.as_deref());
            let current = if resolved.is_empty() {
                "unknown".to_string()
            } else {
                resolved
            };
            let source = if per_agent.is_some() {
                format!(" (per-agent override on {})", ctx.current_agent)
            } else if meta.model.is_some() {
                " (session pin)".to_string()
            } else if effective.is_some() {
                " (agent default)".to_string()
            } else {
                " (backend default)".to_string()
            };
            let mut msg = format!("Current Model: {current}{source}");
            if let Some(pin) = &meta.model {
                msg.push_str(&format!("\nSession pin: {pin}"));
            }
            if !meta.agent_models.is_empty() {
                msg.push_str("\nPer-agent overrides:");
                let mut entries: Vec<(&String, &String)> = meta.agent_models.iter().collect();
                entries.sort_by(|a, b| a.0.cmp(b.0));
                for (agent, model_id) in entries {
                    msg.push_str(&format!("\n  {agent}: {model_id}"));
                }
            }
            msg.push_str(&format!(
                "\n\nKnown Backends:\n{}",
                ctx.backend.list_known_backends().join("\n")
            ));
            msg.push_str("\n\nKnown Models:\n");
            msg.push_str(&ctx.backend.list_known_models().join("\n"));
            CommandOutcome::Text(msg)
        }
        Some(m) => {
            let note = if ctx.backend.is_known_model(&m) {
                format!("Model set to \"{m}\"")
            } else {
                match ctx.backend.validate_model(&m) {
                    Ok(()) => format!(
                        "Model set to \"{m}\" (not in known list — verify your backend supports it)"
                    ),
                    Err(e) => return CommandOutcome::Error(e),
                }
            };
            let m_clone = m.clone();
            if let Err(e) = session.update_meta(|meta| meta.model = Some(m_clone)).await {
                return CommandOutcome::Error(format!("Failed to set model: {e}"));
            }
            CommandOutcome::Text(note)
        }
    }
}

/// Set or clear a per-agent model override for the current session.
/// `Some(id)` pins that agent to the given model; `None` clears the
/// override so the agent falls back to the session pin / its own default.
/// `agent` is matched case-sensitively against `AgentRef.display_name`
/// on the session meta; agents that aren't currently attached produce a
/// warning but the override is written anyway (so you can pre-pin before
/// attaching).
pub(super) async fn agent_model(
    agent: &str,
    model_arg: Option<String>,
    ctx: &CommandContext<'_>,
) -> CommandOutcome {
    if agent.is_empty() {
        return CommandOutcome::Error(
            "Agent name required. Usage: /model <agent> <model-id> | /model <agent> clear".into(),
        );
    }
    let session = match Session::try_new(
        ConversationId(ctx.session_db_id.to_string()),
        ctx.session_db.clone(),
    )
    .await
    {
        Ok(session) => session,
        Err(e) => return CommandOutcome::Error(format!("Failed to read session: {e}")),
    };
    let meta = match session.try_read_meta().await {
        Ok(meta) => meta,
        Err(e) => return CommandOutcome::Error(format!("Failed to read session metadata: {e}")),
    };
    let known_agent = meta.agents.iter().any(|a| a.display_name == agent);

    match model_arg {
        Some(m) => {
            // Validate the model before writing, same surface as `/model <id>`.
            let note = if ctx.backend.is_known_model(&m) {
                format!("Model for {agent} set to \"{m}\"")
            } else {
                match ctx.backend.validate_model(&m) {
                    Ok(()) => format!(
                        "Model for {agent} set to \"{m}\" (not in known list — verify your backend supports it)"
                    ),
                    Err(e) => return CommandOutcome::Error(e),
                }
            };
            let agent_owned = agent.to_string();
            let m_owned = m.clone();
            if let Err(e) = session
                .update_meta(|meta| {
                    meta.agent_models.insert(agent_owned, m_owned);
                })
                .await
            {
                return CommandOutcome::Error(format!("Failed to set per-agent model: {e}"));
            }
            let suffix = if known_agent {
                String::new()
            } else {
                format!(
                    " (note: {agent} is not currently attached to this session — override saved anyway)"
                )
            };
            CommandOutcome::Text(format!("{note}{suffix}"))
        }
        None => {
            let agent_owned = agent.to_string();
            let mut had_override = false;
            if let Err(e) = session
                .update_meta(|meta| {
                    had_override = meta.agent_models.remove(&agent_owned).is_some();
                })
                .await
            {
                return CommandOutcome::Error(format!("Failed to clear per-agent model: {e}"));
            }
            if had_override {
                CommandOutcome::Text(format!("Cleared per-agent model override for {agent}"))
            } else {
                CommandOutcome::Text(format!("No per-agent override was set for {agent}"))
            }
        }
    }
}

pub(super) async fn role(
    arg: Option<(String, Option<String>)>,
    ctx: &CommandContext<'_>,
) -> CommandOutcome {
    let session = match Session::try_new(
        ConversationId(ctx.session_db_id.to_string()),
        ctx.session_db.clone(),
    )
    .await
    {
        Ok(session) => session,
        Err(e) => return CommandOutcome::Error(format!("Failed to read session: {e}")),
    };
    match arg {
        None => {
            let meta = match session.try_read_meta().await {
                Ok(meta) => meta,
                Err(e) => {
                    return CommandOutcome::Error(format!("Failed to read session metadata: {e}"));
                }
            };
            let current_role = meta.role_name.unwrap_or_else(|| "none".to_string());
            let role_prompt = meta.role_prompt.as_deref().unwrap_or("(none)");
            let msg = format!(
                "Current Role: {current_role}\nPrompt: {role_prompt}\n\n\
                 Roles are deprecated. Use per-agent system_prompt: /agent set <name> system_prompt <text>"
            );
            CommandOutcome::Text(msg)
        }
        Some((name, prompt)) => {
            let name_clone = name.clone();
            let prompt_clone = prompt.clone();
            if let Err(e) = session
                .update_meta(|meta| {
                    meta.role_name = Some(name_clone);
                    if let Some(p) = prompt_clone {
                        meta.role_prompt = Some(p);
                    }
                })
                .await
            {
                return CommandOutcome::Error(format!("Failed to set role: {e}"));
            }
            CommandOutcome::Text(format!("Role set to \"{name}\""))
        }
    }
}

pub(super) async fn set_backend(
    name: &str,
    url: &str,
    api_key: &str,
    ctx: &CommandContext<'_>,
) -> CommandOutcome {
    let ref_id = format!("session:{}:{name}", ctx.session_db_id);
    ctx.secrets
        .insert(ref_id.clone(), api_key.to_string())
        .await;
    let session = match Session::try_new(
        ConversationId(ctx.session_db_id.to_string()),
        ctx.session_db.clone(),
    )
    .await
    {
        Ok(session) => session,
        Err(e) => return CommandOutcome::Error(format!("Failed to read session: {e}")),
    };
    let name_owned = name.to_string();
    let url_owned = url.to_string();
    let ref_id_clone = ref_id.clone();
    if let Err(e) = session
        .update_meta(|meta| {
            meta.backend_name = Some(name_owned);
            meta.backend_url = Some(url_owned);
            meta.backend_key_ref = Some(ref_id_clone);
        })
        .await
    {
        return CommandOutcome::Error(format!("Failed to set backend: {e}"));
    }
    CommandOutcome::Text(format!("Successfully added backend {name}"))
}

pub(super) async fn list_backends(ctx: &CommandContext<'_>) -> CommandOutcome {
    let msg = format!(
        "Known Backends:\n{}\n\nKnown Models:\n{}",
        ctx.backend.list_known_backends().join("\n"),
        ctx.backend.list_known_models().join("\n")
    );
    CommandOutcome::Text(msg)
}

#[cfg(test)]
#[path = "description_tests.rs"]
mod description_tests;

#[cfg(test)]
#[path = "info_usage_tests.rs"]
mod info_usage_tests;

#[cfg(test)]
mod listing_tests {
    use super::*;
    use crate::session::{EntryType, Session, SessionEntry};
    use crate::test_support::fresh_session_registry;

    #[tokio::test]
    async fn listing_is_metadata_only_regardless_of_transcript_size() {
        let (instance, registry) = fresh_session_registry().await;
        let (conv, db) = registry.create_session(Some("cli")).await.unwrap();
        let id = db.root_id().to_string();
        registry
            .set_session_name(&id, "large-session".into())
            .await
            .unwrap();

        let mut session = Session::new(conv, db).await;
        for n in 0..128 {
            session
                .add_entry(SessionEntry {
                    sender: "user".into(),
                    content: format!("transcript payload {n}"),
                    timestamp: chrono::Utc::now(),
                    entry_type: EntryType::Message,
                    metadata: None,
                    routing: None,
                })
                .await
                .unwrap();
        }

        let engine = instance.backend().local_engine().unwrap();
        let memory = engine
            .as_any()
            .downcast_ref::<eidetica::backend::database::InMemory>()
            .unwrap();
        let root = eidetica::entry::ID::parse(&id).unwrap();
        instance
            .backend()
            .clear_derived_store_state()
            .await
            .unwrap();
        assert_eq!(memory.store_state_record_count(&root, "entries"), 0);

        let mut stale_index = registry
            .list_sessions()
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.session_db_id == id)
            .unwrap();
        stale_index.name = Some("stale-alias".into());
        let canonical = load_session_metadata(&registry, stale_index).await;
        assert_eq!(canonical.name.as_deref(), Some("large-session"));
        assert_eq!(memory.store_state_record_count(&root, "entries"), 0);

        let rows = collect_session_infos(&registry).await.unwrap();

        let row = rows.iter().find(|row| row.session_db_id == id).unwrap();
        assert_eq!(row.name.as_deref(), Some("large-session"));
        assert_eq!(
            memory.store_state_record_count(&root, "entries"),
            0,
            "listing must not materialize transcript rows"
        );

        let (_conv, db) = registry.open_session(&id).await.unwrap();
        let loaded = Session::new(crate::types::ConversationId(id), db).await;
        assert_eq!(loaded.entries().len(), 128);
        assert_eq!(
            memory.store_state_record_count(loaded.database().root_id(), "entries"),
            128,
            "negative control: constructing Session materializes transcript rows"
        );
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;
    use crate::config::ContextConfig;
    use crate::context::ContextBuilder;
    use crate::extension::projection::ContextSource;
    use crate::runtime::RuntimeMessage;
    use crate::session::{SessionEntry, TurnRequestId};

    #[tokio::test]
    async fn pinned_legacy_history_preserves_print_and_context_after_reopen() {
        let (instance, _user, db) = crate::session::test_helpers::test_session_db().await;
        crate::session::compatibility_tests::install_writer_rows(&db).await;
        let conv = ConversationId(db.root_id().to_string());
        let mut session = Session::try_new(conv, db.clone()).await.unwrap();
        let insert = |entry_type, content: &str, day| SessionEntry {
            sender: "user".into(),
            content: content.into(),
            timestamp: format!("2023-11-{day:02}T12:00:00Z").parse().unwrap(),
            entry_type,
            routing: None,
            metadata: None,
        };
        let current = session
            .add_entry(insert(EntryType::Message, "current before summary", 12))
            .await
            .unwrap();
        session.start_turn_attempt(current.clone()).await.unwrap();
        // One completed attempt falls before the positional cutoff and another
        // after it, even though both transcript groups have the same dates.
        let txn = db.new_transaction().await.unwrap();
        let entries = txn
            .get_store::<eidetica::store::Table<SessionEntry>>("entries")
            .await
            .unwrap();
        let mut hidden = entries.get("request-cancelled").await.unwrap();
        hidden.timestamp = "2023-11-12T10:00:00Z".parse().unwrap();
        entries.set("request-cancelled", hidden).await.unwrap();
        txn.commit().await.unwrap();
        session
            .add_entry(insert(EntryType::Summary, "legacy summary", 13))
            .await
            .unwrap();
        session
            .add_entry(insert(EntryType::Message, "queued after tools", 15))
            .await
            .unwrap();
        let old = db.snapshot().await.unwrap();
        session
            .add_entry(insert(EntryType::Summary, "newer summary", 16))
            .await
            .unwrap();
        let root = db.root_id().clone();
        let engine = instance.backend().local_engine().unwrap();
        let live = engine.snapshot(&root).await.unwrap();
        drop(session);
        drop(db);

        let reopened = eidetica::Database::open(&instance, &root).await.unwrap();
        let history = Session::history_at(&reopened, &old).await.unwrap();
        assert_eq!(history.snapshot(), &old);
        assert_eq!(
            render_history(&history, "agent").await.unwrap(),
            "user: ordinary cancelled conversation\nuser: current before summary\nuser [summary]: legacy summary\nuser: ordinary supported conversation\nuser: queued after tools\n"
        );
        let view = history.turn_context(&current, |_| false).await.unwrap();
        let supported = TurnRequestId::parse("request-supported");
        let group = view
            .groups
            .iter()
            .find(|g| g.entry_id() == Some(&supported))
            .and_then(|g| g.entry_group())
            .unwrap();
        assert_eq!(
            group
                .transcript
                .iter()
                .map(|r| r.id.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["supported-0", "supported-1", "supported-2"]
        );
        assert!(matches!(
            group.transcript[1].record.message,
            crate::session::TurnTranscriptMessage::ToolResult {
                model_sequence: 0,
                call_index: 0,
                ..
            }
        ));

        let config = ContextConfig {
            max_context_tokens: 512,
            reserved_output_tokens: 0,
        };
        let built = ContextBuilder::from_history(&view, "agent", "instructions", &config)
            .build()
            .await;
        let mut layout = Vec::new();
        for message in &built.messages {
            layout.push(match message {
                RuntimeMessage::System(text) | RuntimeMessage::User(text) => text.as_str(),
                RuntimeMessage::AssistantToolCalls { tool_calls, .. } => {
                    assert_eq!(tool_calls.len(), 1);
                    assert_eq!(tool_calls[0].id, "call-supported");
                    "native call"
                }
                RuntimeMessage::ToolResult { call_id, .. } => {
                    assert_eq!(call_id, "call-supported");
                    "native result"
                }
                other => panic!("unexpected message: {other:?}"),
            });
        }
        assert_eq!(
            layout,
            [
                "instructions",
                "current_date: 2023-11-13\ntimezone: UTC",
                "legacy summary",
                "current_date: 2023-11-12\ntimezone: UTC",
                "current before summary",
                "current_date: 2023-11-14\ntimezone: UTC",
                "ordinary supported conversation",
                "native call",
                "native result",
                "current_date: 2023-11-15\ntimezone: UTC",
                "queued after tools"
            ]
        );
        assert!(built.sources.contains(&ContextSource::ProtectedInput {
            id: current.as_str().into()
        }));

        // Budget exactly enough for the dated rows: keep all history text, but
        // neither side of the eligible exchange can land alone.
        let without_exchange: Vec<_> = built
            .messages
            .iter()
            .filter(|m| {
                !matches!(
                    m,
                    RuntimeMessage::AssistantToolCalls { .. } | RuntimeMessage::ToolResult { .. }
                )
            })
            .cloned()
            .collect();
        let tight = ContextConfig {
            max_context_tokens: crate::context::estimate_request_tokens(&without_exchange, &[]),
            ..config
        };
        let built = ContextBuilder::from_history(&view, "agent", "instructions", &tight)
            .build()
            .await;
        assert_eq!(built.messages, without_exchange);
        assert_eq!(
            engine.snapshot(&root).await.unwrap(),
            live,
            "history reads cannot append any facts"
        );
    }
}
