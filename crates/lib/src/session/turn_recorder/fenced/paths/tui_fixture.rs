//! The TUI test may own a fresh in-memory writer and a loopback model, never
//! obtain a writer for an existing Session or a configured provider.
use super::*;
use crate::{
    backends::BackendManager,
    config::{Backend, BackendType, ContextConfig},
    context::ContextBuilder,
    runtime::{ModelCallScope, execute_cancellable_with_recorder},
    security::{LeakDetector, LeakPolicy, SecretStore, SecurityContext},
    tool::{ScopedTools, ToolAttemptIdentity, ToolContext, ToolPolicyRegistry, ToolRegistry},
    tool_host::NativeToolHost,
    types::ConversationId,
};
use eidetica::{Instance, NewAccount, backend::database::InMemory};
use std::net::SocketAddr;

const AGENT: &str = "branch-fixture";

pub struct PathFixture {
    _instance: Instance,
    db: Database,
    writer: PathWriter,
    backend: BackendManager,
}

impl PathFixture {
    pub async fn fresh(model: SocketAddr) -> anyhow::Result<Self> {
        ensure!(model.ip().is_loopback(), "fixture requires a loopback stub");
        let (instance, mut account) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("branch-fixture", "fixture-only"),
        )
        .await?;
        let key = account.get_default_key()?;
        let db = account
            .create_database(eidetica::crdt::Doc::new(), &key)
            .await?;
        let session =
            Session::try_new(ConversationId(db.root_id().to_string()), db.clone()).await?;
        let writer = PathWriter::fresh(session, AGENT.into(), None).await?;
        let mut config = Backend::new(BackendType::OpenAICompatible);
        config.api_base = Some(format!("http://{model}"));
        config.api_key = Some("fixture-only".into());
        config.max_retries = Some(0);
        let backend = BackendManager::new(&Some(vec![config]), SecretStore::new(db.clone()).await);
        Ok(Self {
            _instance: instance,
            db,
            writer,
            backend,
        })
    }

    pub fn database(&self) -> &Database {
        &self.db
    }

    pub async fn send(
        &self,
        displayed_at: Snapshot,
        point: Option<ConversationPoint>,
        text: String,
    ) -> anyhow::Result<ConversationPoint> {
        let path = point
            .as_ref()
            .map(|point| point.path.clone())
            .unwrap_or_else(|| ConversationPathId {
                database: self.db.root_id().clone(),
                store: paths::ROOT.into(),
            });
        let cancel = TurnCancel::new();
        let selection = PathSelection {
            path,
            point,
            displayed_at,
        };
        let recorder = match Box::pin(self.writer.submit(
            Uuid::new_v4(),
            &selection,
            message("user", text),
            cancel.clone(),
        ))
        .await?
        {
            PathSubmit::Started(recorder) => Arc::<FixtureRecorder>::from(recorder),
            PathSubmit::AlreadyAccepted(id) => {
                anyhow::bail!("fixture submission already accepted: {}", id.as_str())
            }
        };
        let id = &recorder
            .path
            .as_ref()
            .context("fixture turn not path-bound")?
            .id;
        let view = Box::pin(recorder.path_context()).await?;
        let config = ContextConfig::default();
        let context = ContextBuilder::from_history(&view, AGENT, "Answer fixture input", &config)
            .build()
            .await;
        let security = SecurityContext {
            leak_detector: LeakDetector::new(LeakPolicy::Redact),
            auto_approved_tools: Default::default(),
            approval_callback: None,
        };
        let session = self.writer.session();
        let tools = ToolContext {
            agent_name: AGENT.into(),
            agent_identity: None,
            turn_request_id: Some(recorder.attempt.request_id.clone()),
            turn_attempt: Some(ToolAttemptIdentity {
                attempt_id: recorder.attempt.attempt_id.clone(),
                execution_id: recorder.identity.execution_id.clone(),
            }),
            tool_call_key: None,
            tool_call_site: None,
            observation_yield: None,
            call_depth: 0,
            max_call_depth: 0,
            tools: ScopedTools::new(Arc::new(ToolRegistry::new()), None),
            profile: Default::default(),
            allow_no_reply: false,
            require_final_reply: false,
            session: session.clone(),
            active_extensions: Default::default(),
            grants: Default::default(),
            session_capabilities: Default::default(),
            agent_capabilities: Default::default(),
            agent_grants: Default::default(),
            host: Arc::new(NativeToolHost::new()),
            routine_engine: None,
            observation_deadline: None,
            call_deadline: None,
            call_timeout: None,
            call_cancel: None,
        };
        let outcome = Box::pin(execute_cancellable_with_recorder(
            Some(AGENT),
            context.messages,
            &self.backend,
            &security,
            &tools,
            &ToolPolicyRegistry::empty(),
            Some(recorder.clone()),
            None,
            Some(&cancel),
            None,
            ModelCallScope {
                sources: context.sources,
                request_budget_tokens: Some(context.request_budget_tokens),
                attempt_id: Some(recorder.attempt.attempt_id.clone()),
                ..Default::default()
            },
        ))
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        Box::pin(recorder.complete(
            &mut *session.lock().await,
            Some(message(AGENT, outcome.body)),
            None,
        ))
        .await?;
        let history = Session::history(&self.db).await?;
        history
            .conversation_path(id)
            .await?
            .settled_turns()
            .last()
            .cloned()
            .context("no settled fixture reply")
    }
}

fn message(sender: &str, content: String) -> SessionEntry {
    SessionEntry {
        sender: sender.into(),
        content,
        timestamp: Utc::now(),
        entry_type: EntryType::Message,
        metadata: None,
        routing: None,
    }
}
