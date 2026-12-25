//! Cross-crate acceptance test fixture. Always creates its own local databases;
//! the only send boundary records serialized requests in memory.

use super::*;
use crate::{
    agent_db::{AgentDbConfig, AgentMeta, create_agent_db},
    config::ModelApi,
    extension::projection::{self, ProjectedRequest},
    inference::{AgentInference, RouteLimits, Selection, Submission},
    runtime::RuntimeRecorder,
    security::SecretStore,
    session::{
        EntryType, PinnedClientSnapshot,
        conversation::{intent::Request, settings::Settings},
    },
    types::ConversationId,
};
use eidetica::{Instance, NewAccount, backend::database::InMemory, crdt::Doc};
use serde_json::Value;

pub struct InferenceFixture {
    _instance: Instance,
    db: Database,
    agent: AgentDb,
    writer: Arc<Mutex<Session>>,
    requests: Vec<Value>,
}

impl InferenceFixture {
    pub const AGENT: &str = "inference-fixture";

    pub async fn fresh(profile: AgentInference, system_prompt: String) -> anyhow::Result<Self> {
        let (instance, mut account) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password(Self::AGENT, "fixture-only"),
        )
        .await?;
        let key = account.get_default_key()?;
        let db = account.create_database(Doc::new(), &key).await?;
        let config = AgentDbConfig {
            inference: Some(profile),
            system_prompt,
            ..Default::default()
        };
        let (agent, _) =
            create_agent_db(&mut account, Self::AGENT, &config, &AgentMeta::default()).await?;
        let session =
            Session::try_new(ConversationId(db.root_id().to_string()), db.clone()).await?;
        Box::pin(Session::initialize_fixture_pair(&db, &agent)).await?;
        let writer = Arc::new(Mutex::new(session));
        Ok(Self {
            _instance: instance,
            db,
            agent,
            writer,
            requests: Vec::new(),
        })
    }

    pub fn database(&self) -> &Database {
        &self.db
    }

    pub async fn observe(&self) -> anyhow::Result<PinnedClientSnapshot> {
        let history = Box::pin(Session::history(&self.db)).await?;
        Box::pin(history.pinned_client_snapshot(&self.agent))
            .await?
            .context("missing pinned fixture observation")
    }

    pub fn requests(&self) -> &[Value] {
        &self.requests
    }

    /// Accept once and serialize from core's signed input readback. Leave the
    /// attempt Started: this fixture neither invents a reply nor resumes it.
    pub async fn submit(&mut self, text: String, choice: Submission) -> anyhow::Result<ID> {
        let entry = SessionEntry {
            sender: "user".into(),
            content: text,
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        };
        let (input, _, recorder) = Box::pin(Session::submit_pinned_fixture(
            self.writer.clone(),
            self.agent.clone(),
            entry,
            Self::AGENT.into(),
            TurnCancel::new(),
            choice,
        ))
        .await?;
        let fresh = recorder
            .fresh_call_context(&[], &[])
            .await
            .map_err(anyhow::Error::msg)?
            .context("no pinned execution")?;
        let history = Box::pin(Session::history(&self.db)).await?;
        let (config, defaults, request) =
            Box::pin(history.preflight_selection(&input, &self.agent, &recorder.call_id(0)))
                .await?;
        let selection = Selection {
            intent: &defaults.intent(),
            request: request.as_ref().map(Request::borrowed),
            worker_or_preset: None,
            needs_tools: false,
            modalities: &[],
            required_input: None,
            requested_output: 4000,
            fallback_context: 8192,
        };
        let resolved = config.resolve_inference(&selection, |_, _| {
            Some(RouteLimits {
                context: None,
                output: None,
            })
        })?;
        let pack = ProjectedRequest {
            messages: fresh.messages,
            tools: vec![],
            cache: Default::default(),
        };
        projection::check_budget(&pack, Some(resolved.input_budget()))?;
        let wire = match resolved.candidate.api {
            ModelApi::ChatCompletions => crate::openai::serialize_pinned_chat_fixture(
                &resolved,
                "http://unused.invalid",
                &pack.messages,
                &pack.cache,
                &pack.tools,
                &SecretStore::new(self.db.clone()).await,
            )?,
            ModelApi::Responses => {
                crate::responses::pinned_responses_fixture(&resolved, &pack.messages, &pack.cache)?
            }
            ModelApi::AnthropicMessages => anyhow::bail!("unsupported pinned fixture API"),
        };
        Settings::from_serialized(&resolved, &pack.cache, &wire)
            .context("serialized request controls")?;
        self.requests.push(wire);
        Ok(input)
    }
}
