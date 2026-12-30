//! Disposable cross-crate fixture. No caller-supplied database, installation,
//! signer or transport. Only the original live recorder can dispatch.

use super::*;
use crate::{
    agent_db::{AgentDbConfig, AgentMeta, create_agent_db},
    config::ModelApi,
    inference::{AgentInference, Submission},
    session::{
        PinnedClientSnapshot,
        executor_enrollment::custody::{Installation, fixture::enrolled_models, route::Api},
        turn_recorder::recording,
        usage::CallObservation,
    },
    types::ConversationId,
};
use eidetica::{Instance, NewAccount, auth::SigKey, backend::database::Sqlite, crdt::Doc};
use serde_json::Value;

pub struct InferenceFixture {
    instance: Instance,
    db: Database,
    agent: AgentDb,
    writer: Arc<Mutex<Session>>,
    installation: Installation,
    accepted: Option<(ID, FixtureRecorder)>,
    requests: Vec<Value>,
    disk: tempfile::TempDir,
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

impl InferenceFixture {
    pub const AGENT: &str = "inference-fixture";

    pub async fn fresh(profile: AgentInference, system_prompt: String) -> anyhow::Result<Self> {
        let disk = tempfile::tempdir()?;
        let url = format!("sqlite://{}/fenced.db?mode=rwc", disk.path().display());
        let (instance, mut account) = Instance::create_backend(
            Box::new(Sqlite::connect(&url).await?),
            NewAccount::with_password(Self::AGENT, "fixture-only"),
        )
        .await?;
        let key = account.get_default_key()?;
        let db = account.create_database(Doc::new(), &key).await?;
        let (backend, api, models): (_, _, &[&str]) = match profile
            .candidate("o")
            .context("missing fixture candidate")?
            .api
        {
            ModelApi::ChatCompletions => (
                "openai-chat-fixture",
                Api::Chat,
                &["synthetic-chat-o", "synthetic-chat-t"],
            ),
            ModelApi::Responses => (
                "openai-responses-fixture",
                Api::Responses,
                &["synthetic-responses-o"],
            ),
            ModelApi::AnthropicMessages => anyhow::bail!("unsupported fixture API"),
        };
        let config = AgentDbConfig {
            inference: Some(profile),
            system_prompt,
            ..Default::default()
        };
        let (agent, member) =
            create_agent_db(&mut account, Self::AGENT, &config, &AgentMeta::default()).await?;
        let mut session =
            Session::try_new(ConversationId(db.root_id().to_string()), db.clone()).await?;
        Box::pin(Session::initialize_fixture_pair(&db, &agent)).await?;
        Box::pin(recording::attach(&db, &agent.id(), &member, Self::AGENT)).await?;
        let installation = Box::pin(enrolled_models(
            &disk.path().join("x"),
            agent.database(),
            &db,
            backend,
            api,
            models,
        ))
        .await?;
        session.database = Box::pin(installation.fixture_writer(&db)).await?;
        Ok(Self {
            instance,
            db,
            agent,
            writer: Arc::new(Mutex::new(session)),
            installation,
            accepted: None,
            requests: Vec::new(),
            disk,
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

    pub async fn accept(&mut self, text: String, choice: Submission) -> anyhow::Result<ID> {
        let (input, _, recorder) = Box::pin(Session::submit_pinned_fixture(
            self.writer.clone(),
            self.agent.clone(),
            message("user", text),
            Self::AGENT.into(),
            TurnCancel::new(),
            choice,
        ))
        .await?;
        self.accepted = Some((input.clone(), recorder));
        Ok(input)
    }

    pub async fn dispatch(&mut self) -> anyhow::Result<recording::FixtureSelection> {
        let (input, recorder) = self.accepted.as_ref().context("no accepted input")?;
        let executor = Box::pin(recording::Executor::begin(
            &self.instance,
            &self.agent,
            &self.installation,
            input,
            recorder,
        ))
        .await?;
        let requests = &mut self.requests;
        let recorded = Box::pin(executor.execute(
            Default::default(),
            |_| Ok(()),
            #[cfg(test)]
            async || Ok(()),
            async |api, wire| {
                requests.push(wire);
                recording::reply(api, requests, None)
            },
        ))
        .await?
        .context("unexpected rejection")?;
        let answer = message(Self::AGENT, recorded.content.context("missing text reply")?);
        let mut writer = self.writer.lock().await;
        Box::pin(recorder.complete(&mut writer, Some(answer), None)).await?;
        Ok(recorded.selection)
    }

    /// Drop the writer and installation before opening a read-only projection.
    pub async fn reopen(self) -> anyhow::Result<(PinnedClientSnapshot, Vec<CallObservation>)> {
        Box::pin(self.reopen_with(async |_, snapshot, accounting| Ok((snapshot, accounting)))).await
    }

    /// Let the test attach its view to the reopened database while the
    /// disposable SQLite directory still exists.
    pub async fn reopen_with<T>(
        self,
        inspect: impl AsyncFnOnce(
            Database,
            PinnedClientSnapshot,
            Vec<CallObservation>,
        ) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let (input, recorder) = self.accepted.context("no accepted input")?;
        let call = recorder.call_id(0);
        let attempt = recorder.attempt.attempt_id.clone();
        let root = self.db.root_id().clone();
        let agent_id = self.agent.id();
        let signer = SigKey::from_pubkey(self.installation.executor());
        drop((
            recorder,
            self.writer,
            self.installation,
            self.db,
            self.agent,
            self.instance,
        ));
        let instance = Instance::connect(&format!(
            "sqlite://{}/fenced.db?mode=rw",
            self.disk.path().display()
        ))
        .await?;
        let account = instance.login_account(Self::AGENT, "fixture-only").await?;
        let db = account.open_database(&root).await?;
        let agent = AgentDb::from_database(account.open_database(&agent_id).await?);
        ensure!(
            db.get_entry(&input).await?.auth().key == signer,
            "wrong input signer"
        );
        let history = Box::pin(Session::history(&db)).await?;
        Box::pin(history.preflight_selection(&input, &agent, &call)).await?;
        let snapshot = Box::pin(history.pinned_client_snapshot(&agent))
            .await?
            .context("missing reopened projection")?;
        let read = Box::pin(history.fixture_read()).await?;
        let accounting = read.accounting()?;
        let txn = db.new_transaction_at(history.snapshot()).await?;
        let attempts = Session::read_turn_attempts_from(&txn).await?;
        let [(_, state)] = attempts.as_slice() else {
            anyhow::bail!("expected one accepted attempt")
        };
        ensure!(
            state.attempt_id == attempt && state.request_id.as_str() == call.request,
            "wrong accepted attempt"
        );
        let recorded = read.recorded_call(&call, &attempt)?;
        if let Some(sent) = &snapshot.published_send {
            ensure!(
                sent.call == call
                    && sent.attempt == attempt
                    && state.status == TurnAttemptStatus::Completed,
                "wrong published call"
            );
            let result = recorded.context("missing recorded input")?;
            let question = snapshot
                .rows
                .first()
                .and_then(|row| row.representation_id.clone())
                .context("missing user slot")?;
            ensure!(
                result.messages
                    == [
                        CallMessageBinding::PinnedInstructions,
                        CallMessageBinding::Representation(question)
                    ],
                "wrong recorded input slots"
            );
        } else {
            ensure!(
                state.status == TurnAttemptStatus::Started && recorded.is_none(),
                "unexpected result or settlement"
            );
        }
        for evidence in &accounting {
            ensure!(
                evidence.invocation == attempt
                    && evidence.branch.as_ref() == Some(&call.branch)
                    && evidence.call.model_sequence == call.model_sequence
                    && evidence.local_estimate,
                "wrong call accounting"
            );
        }
        drop((read, history));
        inspect(
            db,
            snapshot,
            accounting.into_iter().map(|e| e.call).collect(),
        )
        .await
    }
}
