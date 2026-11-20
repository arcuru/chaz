//! Read-only successful-turn observation and session-scoped host operations.
//! This is not a context transform: the main request and persisted transcript
//! are never changed. In-process extensions remain trusted native code.

use super::caps::CapFuture;
use crate::backends::BackendManager;
use crate::runtime::{LLMResponse, ResponseMetadata, RuntimeMessage};
use crate::security::SecurityContext;
use crate::session::{GeneratedField, SessionRegistry, read_session_name_from_db};
use crate::tool::ToolDefinition;
use eidetica::Database;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// An instance endpoint dispatched when a runtime turn succeeds. Work runs
/// outside reply completion, owned by the hub until completion or teardown.
/// Errors, panics and a 15-second deadline are fail-open.
pub trait TurnComplete: Send + Sync {
    fn on_turn_complete<'a>(&'a self, ctx: &'a TurnCompleteContext<'_>) -> CapFuture<'a, ()>;
}

/// Hub-owned auxiliary work. JoinSet aborts on drop; tasks never retain the hub.
/// A session's serial lock preserves the persisted naming attempt across turns.
#[derive(Default)]
pub(crate) struct TurnCompleteTasks {
    stopped: bool,
    sessions: std::collections::HashMap<String, SessionTasks>,
}

#[derive(Default)]
struct SessionTasks {
    closed: bool,
    serial: std::sync::Arc<tokio::sync::Mutex<()>>,
    tasks: tokio::task::JoinSet<()>,
}

impl TurnCompleteTasks {
    pub fn spawn(
        &mut self,
        id: String,
        cancel: Option<crate::runtime::TurnCancel>,
        work: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        if self.stopped {
            return;
        }
        let session = self.sessions.entry(id).or_default();
        if session.closed {
            return;
        }
        while session.tasks.try_join_next().is_some() {}
        let serial = session.serial.clone();
        session.tasks.spawn(async move {
            use futures::FutureExt;
            let work = async move {
                let _guard = serial.lock().await;
                work.await;
            };
            let work = std::panic::AssertUnwindSafe(work).catch_unwind();
            let result = match cancel {
                Some(cancel) => tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return,
                    result = work => result,
                },
                None => work.await,
            };
            if result.is_err() {
                tracing::warn!("Turn-complete dispatch panicked; preserving user turn");
            }
        });
    }

    /// The lock ordering this session's observations, so an on-demand
    /// generation never overlaps an automatic attempt.
    pub fn serial(&mut self, id: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        self.sessions
            .entry(id.to_owned())
            .or_default()
            .serial
            .clone()
    }

    pub fn start_session(&mut self, id: &str) {
        if let Some(session) = self.sessions.get_mut(id) {
            session.closed = false;
        }
    }

    pub async fn stop_session(&mut self, id: &str) {
        let session = self.sessions.entry(id.to_owned()).or_default();
        session.closed = true;
        session.tasks.shutdown().await;
    }

    pub async fn shutdown(&mut self) {
        self.stopped = true;
        for session in self.sessions.values_mut() {
            session.tasks.abort_all();
        }
        for session in self.sessions.values_mut() {
            session.tasks.shutdown().await;
        }
    }

    #[cfg(test)]
    pub async fn drain(&mut self) {
        for session in self.sessions.values_mut() {
            while session.tasks.join_next().await.is_some() {}
        }
    }
}

pub struct Completion {
    pub text: String,
    pub metadata: Option<ResponseMetadata>,
}

/// Only the calling turn's context and operations. No registry, backend,
/// session DB handle, other-session identifier or provider reasoning escapes
/// through this API. Host construction and fields carrying authority are private.
pub struct TurnCompleteContext<'a> {
    pub agent_name: &'a str,
    pub model: Option<&'a str>,
    pub call_depth: usize,
    /// Final accepted request messages plus the public reply. Opaque provider
    /// extras are stripped; projection, summaries and tool-result wrappers
    /// match what the main model saw, including this turn's tool exchanges.
    pub messages: &'a [RuntimeMessage],
    /// Definitions available to the main model, not executable by this endpoint.
    pub tools: &'a [ToolDefinition],
    pub(crate) extension: &'a str,
    /// Declared public fields and the turn owner's explicit preferences,
    /// read for this invocation. `settings()` overlays them in memory.
    pub(crate) declaration: Option<&'a super::RegisteredSettingFields>,
    pub(crate) agent_settings: Value,
    pub(crate) db: &'a Database,
    pub(crate) registry: &'a SessionRegistry,
    pub(crate) backend: &'a BackendManager,
    pub(crate) security: &'a SecurityContext,
    pub(crate) completion_used: AtomicBool,
}

impl TurnCompleteContext<'_> {
    pub async fn name(&self) -> anyhow::Result<Option<String>> {
        read_session_name_from_db(self.db).await
    }

    /// Never replaces a name, even if the user renamed during inference.
    /// Names are single-line, nonempty, at most 80 characters, and leak-scanned.
    pub async fn set_name_if_unnamed(&self, name: &str) -> anyhow::Result<bool> {
        let name = self.checked_name(name)?;
        self.registry
            .set_session_name_if_unnamed(&self.db.root_id().to_string(), name)
            .await
    }

    /// The browse-only description, or `None` when unset. A failed read is an error.
    pub async fn description(&self) -> anyhow::Result<Option<String>> {
        Ok(crate::session::try_read_meta_from_db(self.db)
            .await?
            .description)
    }

    /// Store generated metadata where each field still equals its expected
    /// value (`None` = absent), so an explicit edit during inference wins.
    /// Both texts are validated and leak-scanned like explicit edits; an
    /// invalid suggestion fails before either field is written.
    pub async fn apply_generated(
        &self,
        name: Option<(Option<&str>, &str)>,
        description: Option<(Option<&str>, &str)>,
    ) -> anyhow::Result<(Option<GeneratedField>, Option<GeneratedField>)> {
        let name = name
            .map(|(expected, text)| Ok::<_, anyhow::Error>((expected, self.checked_name(text)?)))
            .transpose()?;
        let description = description
            .map(|(expected, text)| {
                let text = crate::session::validate_session_description(text)
                    .map_err(anyhow::Error::msg)?;
                Ok::<_, anyhow::Error>((expected, self.scanned(text, "description")?))
            })
            .transpose()?;
        self.registry
            .apply_generated_metadata(
                &self.db.root_id().to_string(),
                name.as_ref().map(|(e, t)| (*e, t.as_str())),
                description.as_ref().map(|(e, t)| (*e, t.as_str())),
            )
            .await
    }

    /// Check a suggested name (`is_name`) or description without storing it.
    pub(crate) fn checked_suggestion(&self, text: &str, is_name: bool) -> anyhow::Result<()> {
        if is_name {
            self.checked_name(text)?;
        } else {
            let text =
                crate::session::validate_session_description(text).map_err(anyhow::Error::msg)?;
            self.scanned(text, "description")?;
        }
        Ok(())
    }

    fn checked_name(&self, name: &str) -> anyhow::Result<String> {
        let name = name.trim();
        anyhow::ensure!(
            !name.is_empty()
                && name.chars().count() <= 80
                && !name
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')),
            "session name must be 1–80 characters on one line"
        );
        self.scanned(name.to_owned(), "name")
    }

    fn scanned(&self, text: String, field: &str) -> anyhow::Result<String> {
        let scanned = self
            .security
            .leak_detector
            .scan(&text)
            .map_err(anyhow::Error::msg)?;
        anyhow::ensure!(scanned == text, "session {field} contained a secret");
        Ok(text)
    }

    /// Current session fields, including private state, with absent declared
    /// fields resolved from the turn owner's preferences or the defaults.
    pub async fn settings(&self) -> anyhow::Result<Value> {
        let raw = super::read_settings_checked(self.db, self.extension).await?;
        match self.declaration {
            Some(declaration) => super::overlay(declaration, raw, &self.agent_settings),
            None => Ok(raw),
        }
    }

    /// Assign top-level fields in this extension's settings. Nested objects and
    /// arrays in the patch replace the whole field rather than recursively merge.
    pub async fn update_settings(&self, patch: Value) -> anyhow::Result<()> {
        let patch = patch
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("settings patch must be an object"))?;
        super::patch_settings(self.db, self.extension, true, patch.clone()).await
    }

    /// One tool-free model call per endpoint invocation, limited to 10 seconds
    /// and 1–512 output tokens (including reasoning on OpenAI). Uses normal
    /// backend routing and model reasoning configuration, never the ReAct loop.
    /// The whole context is sent, or the call is refused if it won't fit a
    /// known model window; no last-message excerpt or silent truncation.
    pub async fn complete(
        &self,
        instruction: &str,
        model: Option<&str>,
        max_output_tokens: u32,
    ) -> anyhow::Result<Completion> {
        anyhow::ensure!(
            (1..=512).contains(&max_output_tokens),
            "auxiliary output budget must be 1–512 tokens"
        );
        anyhow::ensure!(
            !self.completion_used.swap(true, Ordering::AcqRel),
            "only one auxiliary completion is allowed per endpoint invocation"
        );
        let default_model = self.backend.default_model();
        let model = model.or(self.model).or(default_model.as_deref());
        let mut messages = self.messages.to_vec();
        // Definitions are contextual data, not an executable tools parameter.
        messages.push(RuntimeMessage::User(if self.tools.is_empty() {
            instruction.to_owned()
        } else {
            let tools = serde_json::to_string(self.tools)?;
            format!("{instruction}\n\nTools available in the preceding conversation (reference only):\n{tools}")
        }));
        if let Some(window) = model.and_then(|m| self.backend.context_window(m)) {
            let cost = crate::context::estimate_request_tokens(&messages, &[]);
            anyhow::ensure!(
                cost + max_output_tokens as usize <= window,
                "full turn context exceeds auxiliary model window"
            );
        }
        let response = tokio::time::timeout(
            Duration::from_secs(10),
            self.backend
                .complete_bounded(model, &messages, max_output_tokens),
        )
        .await??;
        match response {
            LLMResponse::Text {
                content,
                mut metadata,
                ..
            } => {
                if let Some(meta) = &mut metadata {
                    meta.extra.clear();
                }
                Ok(Completion {
                    text: content,
                    metadata,
                })
            }
            LLMResponse::ToolCalls { .. } => {
                anyhow::bail!("auxiliary model requested tools; none were executed")
            }
        }
    }
}

/// Copy the model-facing projection without exposing hidden provider fields.
pub(crate) fn public_messages(messages: &[RuntimeMessage], reply: &str) -> Vec<RuntimeMessage> {
    let mut out = messages.to_vec();
    for message in &mut out {
        match message {
            RuntimeMessage::AssistantToolCalls {
                provider_extra,
                exchange_id,
                ..
            } => {
                provider_extra.clear();
                *exchange_id = None;
            }
            RuntimeMessage::AssistantWithExtra { content, .. } => {
                *message = RuntimeMessage::Assistant(content.take().unwrap_or_default());
            }
            _ => {}
        }
    }
    out.push(RuntimeMessage::Assistant(reply.to_owned()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn queued_cancellation_preserves_serialization_and_other_sessions() {
        let mut owner = TurnCompleteTasks::default();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = tokio::sync::oneshot::channel();
        owner.spawn("session".into(), None, async move {
            started.send(()).unwrap();
            let _ = wait.await;
        });
        ready.await.unwrap();
        let cancel = crate::runtime::TurnCancel::new();
        let cancelled_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = cancelled_calls.clone();
        owner.spawn("session".into(), Some(cancel.clone()), async move {
            calls.fetch_add(1, Ordering::SeqCst);
        });
        cancel.cancel();
        let (next, mut next_ready) = tokio::sync::oneshot::channel();
        owner.spawn("session".into(), None, async move {
            next.send(()).unwrap();
        });
        let (other, other_ready) = tokio::sync::oneshot::channel();
        owner.spawn("other".into(), None, async move {
            other.send(()).unwrap();
        });
        tokio::time::timeout(Duration::from_secs(2), other_ready)
            .await
            .unwrap()
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut next_ready)
                .await
                .is_err(),
            "overlapping observations must wait before reading or writing their attempt state"
        );
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), next_ready)
            .await
            .unwrap()
            .unwrap();
        owner.drain().await;
        assert_eq!(cancelled_calls.load(Ordering::SeqCst), 0);
    }
}
