//! Single-shot CLI bridge. Sends one prompt and prints the agent's reply
//! on stdout.
//!
//! Session behavior:
//! - Default: each invocation creates a fresh ephemeral session. Suited to
//!   one-shot batch and schedule use where context accumulation would be
//!   harmful.
//! - `--session NAME`: find-or-create a named session and reuse it across
//!   invocations. Suited to scripted multi-turn workflows.
//!
//! No interactive approval — tools requiring approval are auto-denied
//! (see [`SecurityContext::request_approval`] when `approval_callback` is None).

use anyhow::Context;
use chaz_core::backends::BackendManager;
use chaz_core::bridge::Bridge;
use chaz_core::config::Config;
use chaz_core::security::SecretStore;
use chaz_core::server::Server;
use chaz_core::session::{EntryType, Session, SessionEntry, TurnResult};

use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::warn;

pub struct CliBridge {
    config: Config,
    secrets: SecretStore,
    prompt: String,
    /// Optional named session to reuse. When `None`, a fresh ephemeral
    /// session is created per invocation.
    session_name: Option<String>,
}

impl CliBridge {
    pub fn new(
        config: Config,
        secrets: SecretStore,
        prompt: String,
        session_name: Option<String>,
    ) -> Self {
        Self {
            config,
            secrets,
            prompt,
            session_name,
        }
    }
}

/// Resolve the session to run against:
/// - `Some(name)` → find-or-create a session with that name (reused across runs).
/// - `None`       → create a fresh ephemeral session (no name, no reuse).
pub(crate) async fn resolve_cli_session(
    server: &Server,
    session_name: Option<&str>,
) -> anyhow::Result<(chaz_core::types::ConversationId, eidetica::Database)> {
    if let Some(name) = session_name {
        if let Some(id) = server.registry().find_by_name(name).await? {
            match server.registry().open_session(&id).await {
                Ok(r) => return Ok(r),
                Err(e) => warn!(id, "Named CLI session '{name}' unreadable, recreating: {e}"),
            }
        }
        let (conv_id, db) = server.registry().create_session(Some(name)).await?;
        let session_db_id = db.root_id().to_string();
        if let Err(e) = server
            .registry()
            .set_session_name(&session_db_id, name.to_string())
            .await
        {
            warn!("Failed to name CLI session '{name}': {e}");
        }
        let _ = server.auto_attach_default_agent(&session_db_id).await;
        Ok((conv_id, db))
    } else {
        // Ephemeral: create a fresh session every invocation, leave it
        // unnamed. Tagged with source "cli" for debug visibility in session
        // listings.
        let (conv_id, db) = server.registry().create_session(Some("cli")).await?;
        let session_db_id = db.root_id().to_string();
        let _ = server.auto_attach_default_agent(&session_db_id).await;
        Ok((conv_id, db))
    }
}

impl Bridge for CliBridge {
    async fn run(self, server: Arc<Server>) -> anyhow::Result<()> {
        let (conv_id, session_db) =
            resolve_cli_session(&server, self.session_name.as_deref()).await?;
        server.load_session_entities(&session_db).await?;

        let backend = BackendManager::new(&self.config.backends, self.secrets.clone());

        if server.is_executor_authorized() {
            // Approval channel = None → auto-deny any tool needing approval.
            server
                .register_session(&session_db, backend, None, None)
                .await?;
        } else {
            server
                .watch_session(&session_db, backend, None, None)
                .await?;
        }

        // Watch for the agent's response via on_write. The server already
        // installed its own callback during register_session; this is an additional
        // listener for response detection.
        let (notify_tx, mut notify_rx) = mpsc::channel::<()>(8);
        session_db
            .on_write(move |_, _| {
                tracing::trace!("Session write; checking for a reply");
                let tx = notify_tx.clone();
                Box::pin(async move {
                    let _ = tx.send(()).await;
                    Ok(())
                })
            })
            .await?
            .detach();

        let agent_names: HashSet<String> = server
            .agents()
            .names()
            .into_iter()
            .map(|s| s.to_string())
            .collect();

        // Send the prompt as a user message.
        let mut session = Session::new(conv_id.clone(), session_db.clone()).await;
        let request_id = session
            .add_entry(SessionEntry {
                sender: "user".to_string(),
                content: self.prompt.clone(),
                timestamp: chrono::Utc::now(),
                entry_type: EntryType::Message,
                metadata: None,
                routing: None,
            })
            .await?;

        if self.session_name.is_some() {
            // Notifications are only wakeups. Reconcile once before waiting in
            // case the executor already settled this request during submission.
            loop {
                match session
                    .turn_result(&request_id, |sender| agent_names.contains(sender))
                    .await
                    .with_context(|| format!("Could not read result for request {request_id}"))?
                {
                    TurnResult::Reply(reply) => return print_reply(&reply),
                    TurnResult::Unattributable => {
                        anyhow::bail!(
                            "Request {request_id} completed without an attributable reply"
                        );
                    }
                    TurnResult::Pending => {}
                }
                if notify_rx.recv().await.is_none() {
                    anyhow::bail!(
                        "CLI session ended before agent responded to request {request_id}"
                    );
                }
            }
        }

        // A fresh, unnamed session still uses its original one-shot reply path.
        while notify_rx.recv().await.is_some() {
            let session = Session::new(conv_id.clone(), session_db.clone()).await;
            if let Some(latest) = session.latest_entry()
                && matches!(latest.entry_type, EntryType::Message | EntryType::Error)
                && agent_names.contains(&latest.sender)
            {
                return print_reply(latest);
            }
        }

        anyhow::bail!("CLI session ended before agent responded")
    }
}

fn print_reply(reply: &SessionEntry) -> anyhow::Result<()> {
    if reply.entry_type == EntryType::Error {
        anyhow::bail!("{}", reply.content);
    }
    println!("{}", reply.content);
    Ok(())
}
