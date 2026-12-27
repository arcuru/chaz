//! Disposable executor restart (kill-window) tests for checkpointed `job_wait`.
//!
//! Each "process" is a separate executor connected to one Eidetica service;
//! `shutdown` aborts its turns mid-flight exactly where a crash would leave
//! durable state. Counters and the shared service prove which effects ran.

use super::*;
use crate::session::jobs::JobState;
use crate::session::wait_resume::{JOB_WAIT_CHECKPOINTS_STORE, JobWaitCheckpoint};
use crate::test_support::MockBackend;
use eidetica::service::ServiceServer;
use std::time::Duration;
use tokio::sync::watch;

/// A countable stand-in for an effectful tool run before the wait.
struct Effect {
    calls: Arc<AtomicUsize>,
    rate_limit: Option<u32>,
    sessions: Arc<std::sync::Mutex<Vec<std::sync::Weak<Mutex<Session>>>>>,
    retain: Arc<std::sync::Mutex<Option<Arc<Mutex<Session>>>>>,
    keep: Arc<AtomicBool>,
}

impl crate::tool::Tool for Effect {
    fn descriptor(&self) -> crate::tool::ToolDescriptor {
        crate::tool::ToolDescriptor {
            name: "effect".into(),
            description: "Count an external effect".into(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
        }
    }

    fn default_policy(&self) -> crate::tool::ToolPolicy {
        crate::tool::ToolPolicy {
            rate_limit: self.rate_limit,
            ..Default::default()
        }
    }

    fn execute<'a>(
        &'a self,
        _: serde_json::Value,
        ctx: &'a ToolContext,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<String, crate::tool::ToolError>> + Send + 'a>,
    > {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.sessions
                .lock()
                .unwrap()
                .push(Arc::downgrade(&ctx.session));
            if self.keep.load(Ordering::SeqCst) {
                *self.retain.lock().unwrap() = Some(ctx.session.clone());
            }
            Ok("effect ran".into())
        })
    }
}

struct RateLimitedSpawn(crate::tools::SpawnAgent);

impl crate::tool::Tool for RateLimitedSpawn {
    fn descriptor(&self) -> crate::tool::ToolDescriptor {
        self.0.descriptor()
    }

    fn default_policy(&self) -> crate::tool::ToolPolicy {
        crate::tool::ToolPolicy {
            rate_limit: Some(1),
            approval: crate::tool::ApprovalRequirement::Never,
            ..self.0.default_policy()
        }
    }

    fn execute<'a>(
        &'a self,
        arguments: serde_json::Value,
        ctx: &'a ToolContext,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<String, crate::tool::ToolError>> + Send + 'a>,
    > {
        self.0.execute(arguments, ctx)
    }
}

#[derive(Clone)]
struct ResultCounter {
    count: Arc<AtomicUsize>,
    manifest: crate::extension::manifest::ExtensionManifest,
}

type WaitDeadlines = Arc<std::sync::Mutex<Vec<Option<chrono::DateTime<Utc>>>>>;

/// Observe the runtime's actual deadline without replacing the real wait tool.
struct ObservedJobWait {
    inner: crate::tools::JobWaitTool,
    deadlines: WaitDeadlines,
}

impl crate::tool::Tool for ObservedJobWait {
    fn descriptor(&self) -> crate::tool::ToolDescriptor {
        crate::tool::Tool::descriptor(&self.inner)
    }

    fn default_policy(&self) -> crate::tool::ToolPolicy {
        crate::tool::Tool::default_policy(&self.inner)
    }

    fn execute<'a>(
        &'a self,
        arguments: serde_json::Value,
        ctx: &'a ToolContext,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<String, crate::tool::ToolError>> + Send + 'a>,
    > {
        self.deadlines
            .lock()
            .unwrap()
            .push(ctx.observation_deadline);
        crate::tool::Tool::execute(&self.inner, arguments, ctx)
    }
}

impl crate::extension::Extension for ResultCounter {
    fn name(&self) -> &'static str {
        "result-counter"
    }

    fn supported_hooks(&self) -> &[crate::extension::HookKind] {
        &self.manifest.supported_hooks
    }

    fn instantiate<'a>(
        &'a self,
        _: crate::extension::ScopeCtx<'a>,
    ) -> crate::extension::instance::InstantiateFuture<'a> {
        Box::pin(async move {
            Ok(Arc::new(self.clone()) as Arc<dyn crate::extension::ExtensionInstance>)
        })
    }
}

impl crate::extension::ExtensionInstance for ResultCounter {
    fn manifest(&self) -> &crate::extension::manifest::ExtensionManifest {
        &self.manifest
    }

    fn tool_result_hook(
        &self,
    ) -> Option<Arc<dyn crate::extension::handler::HookHandlerToolResult>> {
        Some(Arc::new(self.clone()))
    }
}

impl crate::extension::handler::HookHandlerToolResult for ResultCounter {
    fn on_tool_result<'a>(
        &'a self,
        _: &'a str,
        output: String,
    ) -> crate::extension::handler::HandlerFuture<'a, String> {
        Box::pin(async move {
            self.count.fetch_add(1, Ordering::SeqCst);
            output
        })
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    settings: crate::config::EideticaConfig,
    agent: DbEntry,
    effects: Arc<AtomicUsize>,
    effect_rate_limit: Option<u32>,
    sessions: Arc<std::sync::Mutex<Vec<std::sync::Weak<Mutex<Session>>>>>,
    retain: Arc<std::sync::Mutex<Option<Arc<Mutex<Session>>>>>,
    keep: Arc<AtomicBool>,
    wait_deadlines: Option<WaitDeadlines>,
    _shutdown: watch::Sender<()>,
    _service: tokio::task::JoinHandle<eidetica::Result<()>>,
}

struct Process {
    server: Arc<Server>,
    child_mock: Arc<MockBackend>,
    _slot: crate::instance::ServerSlot,
}

impl Fixture {
    async fn new(name: &str) -> Self {
        Self::with_config(name, AgentDbConfig::default()).await
    }

    async fn with_config(name: &str, config: AgentDbConfig) -> Self {
        let (owner, user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password(name, "test-password"),
        )
        .await
        .unwrap();
        Self::with_owner(name, config, owner, user).await
    }

    async fn with_owner(
        name: &str,
        config: AgentDbConfig,
        owner: Instance,
        mut user: eidetica::AccountSession,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join(format!("{name}.sock"));
        crate::test_support::provision_roots(&mut user).await;
        let (agent_db, pubkey) = create_agent_db(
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
        let service = ServiceServer::bind(owner, &socket).await.unwrap();
        let (shutdown, receiver) = watch::channel(());
        let service = tokio::spawn(service.run(receiver));
        Self {
            _dir: dir,
            settings: crate::config::EideticaConfig {
                connection: format!("unix://{}", socket.display()),
                login: crate::config::EideticaLoginConfig {
                    username: name.into(),
                    password: Some("test-password".into()),
                },
                sync: None,
            },
            agent: DbEntry {
                db_id: agent_db.id(),
                display_name: "default".into(),
                pubkey,
            },
            effects: Arc::new(AtomicUsize::new(0)),
            effect_rate_limit: None,
            sessions: Default::default(),
            retain: Default::default(),
            keep: Default::default(),
            wait_deadlines: None,
            _shutdown: shutdown,
            _service: service,
        }
    }

    /// Start one executor process. Its default backend runs Agent jobs
    /// and adopted sessions, and first answers "finished".
    async fn start(&self) -> Process {
        let mock = Arc::new(MockBackend::new());
        mock.push_text("finished");
        self.start_with(mock).await
    }

    async fn start_counting_results(&self, results: Arc<AtomicUsize>) -> Process {
        let mut hub = crate::test_support::context_hub().await;
        hub.install_all(vec![Arc::new(ResultCounter {
            count: results,
            manifest: crate::extension::manifest::ExtensionManifest {
                name: "result-counter".into(),
                extension_ref: crate::extension::ExtensionRef::builtin("result-counter"),
                supported_hooks: vec![crate::extension::HookKind::ToolResult],
                required_capabilities: vec![],
                requested_capabilities: vec![],
                provides_capabilities: vec![],
            },
        })])
        .await
        .unwrap();
        let mock = Arc::new(MockBackend::new());
        mock.push_text("finished");
        self.start_with_hub(mock, Arc::new(hub)).await
    }

    async fn start_with(&self, mock: Arc<MockBackend>) -> Process {
        self.start_with_hub(mock, Arc::new(crate::test_support::context_hub().await))
            .await
    }

    async fn start_with_hub(
        &self,
        mock: Arc<MockBackend>,
        hub: Arc<crate::extension::ExtensionHub>,
    ) -> Process {
        let (server, child_mock) = published_executor_using_mock_and_hub(
            &self.settings,
            Arc::new(AgentRegistry::with_default_agent()),
            self.agent.clone(),
            mock,
            hub,
            true,
        )
        .await;
        let slot = crate::instance::ServerSlot::default();
        slot.set(server.clone());
        let wait_tool = crate::tools::JobWaitTool {
            server: slot.clone(),
        };
        if let Some(deadlines) = &self.wait_deadlines {
            server.tools.register(ObservedJobWait {
                inner: wait_tool,
                deadlines: deadlines.clone(),
            });
        } else {
            server.tools.register(wait_tool);
        }
        server.tools.register(crate::tools::JobReplyTool {
            server: slot.clone(),
        });
        server.tools.register(crate::tools::JobStatusTool {
            server: slot.clone(),
        });
        server.tools.register(Effect {
            calls: self.effects.clone(),
            rate_limit: self.effect_rate_limit,
            sessions: self.sessions.clone(),
            retain: self.retain.clone(),
            keep: self.keep.clone(),
        });
        Process {
            server,
            child_mock,
            _slot: slot,
        }
    }
}

impl Process {
    async fn register_parent(&self, db: &eidetica::Database, mock: &Arc<MockBackend>) {
        let secrets =
            crate::security::SecretStore::new(self.server.registry.chaz_peer().clone()).await;
        self.server
            .register_session(
                db,
                crate::backends::BackendManager::with_mock(mock.clone(), secrets),
                None,
                None,
            )
            .await
            .unwrap();
    }
}

async fn checkpoints(db: &eidetica::Database) -> Vec<JobWaitCheckpoint> {
    db.new_transaction()
        .await
        .unwrap()
        .get_store::<eidetica::store::Table<JobWaitCheckpoint>>(JOB_WAIT_CHECKPOINTS_STORE)
        .await
        .unwrap()
        .search(|_| true)
        .await
        .unwrap()
        .into_iter()
        .map(|(_, checkpoint)| checkpoint)
        .collect()
}

fn finished_checkpoint(mut checkpoint: JobWaitCheckpoint) -> JobWaitCheckpoint {
    checkpoint.observation_finished = true;
    checkpoint
}

/// Pause `record_active` before it writes any activation events. Arming after
/// installation keeps extension discovery unchanged and controls only session
/// registration. Leave the async workers free to run catch-up while the
/// synchronous trait method waits, bounded if the test never opens the gate.
#[derive(Default)]
struct ActivationGate {
    pause: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    reached: tokio::sync::Notify,
}

impl crate::extension::Extension for ActivationGate {
    fn name(&self) -> &'static str {
        "activation-gate"
    }

    fn supported_hooks(&self) -> &[crate::extension::HookKind] {
        &[]
    }

    fn extension_ref(&self) -> crate::extension::ExtensionRef {
        let pause = self.pause.lock().unwrap().take();
        if let Some(release) = pause {
            self.reached.notify_one();
            tokio::task::block_in_place(|| release.recv_timeout(ASYNC_TEST_TIMEOUT).unwrap());
        }
        crate::extension::ExtensionRef::builtin("activation-gate")
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn registration_initializes_context_before_checkpoint_catch_up() {
    let fx = Fixture::new("registration-order").await;
    let gate = Arc::new(ActivationGate::default());
    let mut hub = crate::test_support::context_hub().await;
    hub.install_all(vec![gate.clone()]).await.unwrap();
    let mock = Arc::new(MockBackend::new());
    mock.push_text("continued after activation");
    let process = fx.start_with_hub(mock.clone(), Arc::new(hub)).await;
    let registry = process.server.registry.clone();
    let (sid, db) = registry
        .create_session(Some("registration-order"))
        .await
        .unwrap();
    registry
        .attach_agent_to_session(&sid.0, &fx.agent)
        .await
        .unwrap();
    let mut session = Session::new(sid.clone(), db.clone()).await;
    session.ensure_turn_schema_baseline().await.unwrap();
    let request = session
        .add_entry(SessionEntry {
            sender: "user".into(),
            content: "continue the wait".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Directive,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    let snapshot = db.snapshot().await.unwrap();
    let attempt = session.start_turn_attempt(request.clone()).await.unwrap();
    let (_, _, arguments) = wait_call("missing-child", 30);
    session
        .append_turn_transcript(
            TurnTranscriptRecord {
                identity: None,
                request_id: request.clone(),
                attempt_id: attempt.attempt_id.clone(),
                sequence: 0,
                timestamp: Utc::now(),
                message: TurnTranscriptMessage::ModelResponse {
                    model_sequence: 0,
                    content: None,
                    tool_calls: vec![runtime::ToolCallRequest {
                        id: "wait".into(),
                        name: "job_wait".into(),
                        arguments: arguments.clone(),
                    }],
                    provider_extra: Default::default(),
                    metadata: None,
                    terminal: false,
                },
            },
            vec![],
        )
        .await
        .unwrap();
    let now = Utc::now();
    let checkpoint = JobWaitCheckpoint::new(
        request,
        attempt.attempt_id.clone(),
        "default".into(),
        snapshot,
        runtime::JobWaitIntent {
            model_sequence: 0,
            call_index: 0,
            call_id: "wait".into(),
            arguments,
            child_session_db_id: "missing-child".into(),
            checkpointed_at: now,
            deadline: now + chrono::Duration::seconds(30),
            policy_timeout_seconds: 300,
        },
    );
    session
        .record_job_wait_checkpoint(&checkpoint)
        .await
        .unwrap();
    let history = wait_history(&db).await;
    assert!(crate::extension::read_active(&db).await.unwrap().is_empty());

    let (release, receiver) = std::sync::mpsc::channel();
    *gate.pause.lock().unwrap() = Some(receiver);
    let registration = tokio::spawn({
        let server = process.server.clone();
        let db = db.clone();
        let backend = BackendManager::with_mock(
            mock.clone(),
            crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
        );
        async move { server.register_session(&db, backend, None, None).await }
    });
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, gate.reached.notified())
        .await
        .unwrap();
    // Give catch-up a complete processing opportunity while activation is
    // paused. With watch-before-claim this consumes the checkpoint and fails
    // context selection; a late activation cannot repair that held attempt.
    process.server.process_session(&sid.0).await.unwrap();
    await_no_processing(&process.server, &sid.0).await;
    let consumed_early = process
        .server
        .considered_wait_checkpoints
        .lock()
        .unwrap()
        .contains(&checkpoint.key());
    let history_while_paused = wait_history(&db).await;
    assert!(mock.recorded_calls().is_empty());
    release.send(()).unwrap();
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, registration)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        !consumed_early,
        "registration catch-up consumed a checkpoint before context activation"
    );
    assert_eq!(
        history_while_paused, history,
        "initialization must not advance the interrupted attempt"
    );

    await_calls(&mock, 1).await;
    await_no_processing(&process.server, &sid.0).await;
    assert!(wait_result(&mock.recorded_calls()[0]).contains("Tool error"));
    assert_eq!(
        checkpoints(&db).await,
        [finished_checkpoint(checkpoint.clone())]
    );
    let completed = Session::new(sid.clone(), db.clone()).await;
    assert!(matches!(
        completed
            .turn_state_for_entry(&attempt.request_id, &Default::default())
            .await
            .unwrap(),
        TurnRequestState::Completed { .. }
    ));
    let final_history = wait_history(&db).await;
    assert!(
        history
            .iter()
            .all(|(id, bytes)| final_history.get(id) == Some(bytes)),
        "signed history remains unchanged"
    );
    process.register_parent(&db, &mock).await;
    process.server.process_session(&sid.0).await.unwrap();
    await_no_processing(&process.server, &sid.0).await;
    assert_eq!(
        mock.recorded_calls().len(),
        1,
        "registration must not replay the wait"
    );
    assert_eq!(wait_history(&db).await, final_history);
    process.server.shutdown().await;
}

async fn job_count(server: &Server) -> usize {
    server
        .registry()
        .list_sessions()
        .await
        .unwrap()
        .iter()
        .filter(|row| {
            row.source
                .as_deref()
                .is_some_and(|source| source.starts_with("job-stage:"))
        })
        .count()
}

fn wait_call(child: &str, seconds: u64) -> (String, String, String) {
    (
        "wait".into(),
        "job_wait".into(),
        serde_json::json!({"session_db_id": child, "timeout_seconds": seconds}).to_string(),
    )
}

fn wait_result(call: &crate::test_support::RecordedCall) -> String {
    call.messages
        .iter()
        .find_map(|message| match message {
            runtime::RuntimeMessage::ToolResult { call_id, content } if call_id == "wait" => {
                Some(content.clone())
            }
            _ => None,
        })
        .expect("the continuation sees the wait's result")
}

/// Where the child is when process A dies.
#[derive(Clone, Copy, PartialEq)]
enum ChildAtCrash {
    /// Prepared but unpublished: it has no start, so nothing about it is
    /// ambiguous. A later process publishes it.
    Unpublished,
    /// Running behind a model gate: its own start becomes interrupted.
    Running,
    /// Rejected while the parent is down; it must never execute.
    Rejected,
}

struct Crashed {
    sid: String,
    db: eidetica::Database,
    child: String,
    checkpoint: JobWaitCheckpoint,
    first_mock: Arc<MockBackend>,
    /// Keeps the preparing client alive so a later step can publish.
    registry: Arc<crate::session::SessionRegistry>,
    prepared: Option<crate::session::PreparedAgentJob>,
}

/// Process A runs `effect`, then waits on the child and dies after
/// persisting the checkpoint.
async fn crash_while_waiting(fx: &Fixture, seconds: u64, mode: ChildAtCrash) -> Crashed {
    crash_while_waiting_with_input(fx, seconds, mode, false).await
}

async fn crash_while_waiting_with_input(
    fx: &Fixture,
    seconds: u64,
    mode: ChildAtCrash,
    steer: bool,
) -> Crashed {
    crash_while_waiting_with_contract(fx, seconds, mode, steer, None).await
}

async fn crash_while_waiting_with_contract(
    fx: &Fixture,
    seconds: u64,
    mode: ChildAtCrash,
    steer: bool,
    contract: Option<&crate::output_contract::Contract>,
) -> Crashed {
    let a = fx.start().await;
    let registry = a.server.registry.clone();
    let (sid, db) = registry.create_session(Some("wait-parent")).await.unwrap();
    registry
        .attach_agent_to_session(&sid.0, &fx.agent)
        .await
        .unwrap();
    let mut task = "child task".to_string();
    if let Some(contract) = contract {
        contract.instruct(&mut task);
    }
    let (child, prepared) = match mode {
        ChildAtCrash::Unpublished | ChildAtCrash::Rejected => {
            let prepared = registry
                .prepare_agent_job_with_contract(&sid.0, "default", &task, contract)
                .await
                .unwrap();
            (prepared.db.root_id().to_string(), Some(prepared))
        }
        ChildAtCrash::Running => {
            let gate = a.child_mock.block_next_call();
            let child = a
                .server
                .submit_agent_job_with_contract(&sid.0, "default", &task, contract)
                .await
                .unwrap();
            tokio::time::timeout(ASYNC_TEST_TIMEOUT, gate.wait_started())
                .await
                .unwrap();
            (child, None)
        }
    };
    let parent_mock = Arc::new(MockBackend::new());
    parent_mock.push_tool_calls([("effect-call".into(), "effect".into(), "{}".into())]);
    parent_mock.push_tool_calls([wait_call(&child, seconds)]);
    let gate = steer.then(|| parent_mock.block_next_call());
    a.register_parent(&db, &parent_mock).await;
    Session::new(sid.clone(), db.clone())
        .await
        .add_entry(SessionEntry {
            sender: "user".into(),
            content: "observe the child".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Directive,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    if let Some(gate) = gate {
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, gate.wait_started())
            .await
            .unwrap();
        let attempt = Session::steering_attempts(&db)
            .await
            .unwrap()
            .pop()
            .unwrap();
        Session::new(sid.clone(), db.clone())
            .await
            .submit_turn_input(crate::session::steering::JobInputRequest::new(
                attempt,
                "before checkpoint steering".into(),
            ))
            .await
            .unwrap();
        gate.release();
    }
    let checkpoint = tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
        loop {
            if let Some(checkpoint) = checkpoints(&db).await.pop() {
                return checkpoint;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the wait must checkpoint before observing");
    // Observing, not finished: the checkpoint has no result yet.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(parent_mock.recorded_calls().len(), 2);
    assert_eq!(fx.effects.load(Ordering::SeqCst), 1);
    assert_eq!(checkpoint.child_session_db_id, child);
    assert_eq!(
        checkpoint.deadline - checkpoint.checkpointed_at,
        chrono::Duration::seconds(seconds as i64)
    );
    a.server.shutdown().await;
    drop(a);
    if mode == ChildAtCrash::Rejected {
        crate::session::jobs::reject_job(&prepared.as_ref().unwrap().db, "child refused")
            .await
            .unwrap();
    }
    Crashed {
        sid: sid.0,
        db,
        child,
        checkpoint,
        first_mock: parent_mock,
        registry,
        prepared,
    }
}

/// A restarted executor adopts the indexed parent on its own, with its
/// default backend: no frontend re-registration is involved.
async fn await_resumed(process: &Process, attempt_id: &str) {
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
        while !process
            .server
            .live_attempts
            .lock()
            .await
            .contains(attempt_id)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the checkpointed attempt itself must resume");
}

async fn await_calls(mock: &MockBackend, count: usize) {
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
        while mock.recorded_calls().len() < count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("model call did not arrive");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn structured_spawn_agent_rejects_invalid_schemas_and_replies_without_finish() {
    use crate::tool::Tool as _;
    use serde_json::{Value, json};

    let fx = Fixture::new("structured-agent").await;
    let mock = Arc::new(MockBackend::new());
    // Neither a previous tool result nor valid JSON in plain text is a finish.
    mock.push_tool_calls([("effect".into(), "effect".into(), "{}".into())]);
    mock.push_text(" ");
    mock.push_text(r#"{"approved":true}"#);
    let process = fx.start_with(mock.clone()).await;
    let registry = &process.server.registry;
    let (sid, db) = registry
        .create_session(Some("contract-parent"))
        .await
        .unwrap();
    registry
        .attach_agent_to_session(&sid.0, &fx.agent)
        .await
        .unwrap();
    let mut parent = Session::new(sid, db).await;
    let entry = parent
        .add_entry(SessionEntry {
            sender: "default".into(),
            content: "persisted parent context".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Ack,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    let mut ctx = crate::test_support::tool_context(
        Arc::new(Mutex::new(parent)),
        Arc::new(ToolRegistry::new()),
    );
    ctx.turn_request_id = Some(entry);
    let tool = crate::tools::SpawnAgent {
        server: process._slot.clone(),
    };
    let mut args =
        json!({"agent_ref":"default","task":"return a verdict","output_schema":{"type":"array"}});
    assert!(
        tool.execute(args.clone(), &ctx)
            .await
            .unwrap_err()
            .to_string()
            .contains("root must have type object")
    );
    for required in [None, Some(json!([])), Some(json!(["chaz_needs_input"]))] {
        let mut schema = json!({
            "type":"object",
            "properties":{"chaz_needs_input":{"type":"string"},"optional":{"type":"boolean"}},
            "additionalProperties":false
        });
        if let Some(required) = required {
            schema["required"] = required;
        }
        args["output_schema"] = schema;
        assert!(
            tool.execute(args.clone(), &ctx)
                .await
                .unwrap_err()
                .to_string()
                .contains("reserved for Agent job clarification")
        );
    }
    assert_eq!(job_count(&process.server).await, 0);
    assert!(process.child_mock.recorded_calls().is_empty());

    let schema = json!({
        "type": "object", "properties": {"approved": {"type": "boolean"}},
        "required": ["approved"], "additionalProperties": false
    });
    args["output_schema"] = schema.clone();
    for _ in 0..2 {
        let response: Value =
            serde_json::from_str(&tool.execute(args.clone(), &ctx).await.unwrap()).unwrap();
        let id = response["session_db_id"].as_str().unwrap();
        let status = process
            .server
            .wait_job(id, ASYNC_TEST_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(status.contract_error, Some("empty_reply"), "{status:?}");
        assert!(matches!(status.state, JobState::Failed { .. }));
        assert!(status.artifact.is_none());
    }
    for (properties, required, artifact) in [
        (
            json!({"chaz_needs_input":{"type":"boolean"}}),
            json!(["chaz_needs_input"]),
            json!({"chaz_needs_input":true}),
        ),
        (
            json!({"detail":{"type":"object","properties":{"chaz_needs_input":{"type":"string"}}}}),
            json!(["detail"]),
            json!({"detail":{"chaz_needs_input":"Which?"}}),
        ),
        (
            json!({"chaz_needs_input":{"type":"string"},"done":{"type":"boolean"}}),
            json!(["done"]),
            json!({"chaz_needs_input":"Which?","done":true}),
        ),
    ] {
        args["output_schema"] =
            json!({"type":"object","properties":properties,"required":required});
        process.child_mock.push_tool_calls([(
            "submit".into(),
            "finish".into(),
            artifact.to_string(),
        )]);
        let response: Value =
            serde_json::from_str(&tool.execute(args.clone(), &ctx).await.unwrap()).unwrap();
        let status = process
            .server
            .wait_job(
                response["session_db_id"].as_str().unwrap(),
                ASYNC_TEST_TIMEOUT,
            )
            .await
            .unwrap();
        assert!(matches!(status.state, JobState::Succeeded { .. }));
        assert_eq!(status.artifact, Some(artifact));
        assert_eq!(status.contract_error, None);
    }
    assert_eq!(fx.effects.load(Ordering::SeqCst), 1);
    let calls = mock.recorded_calls();
    assert_eq!(calls.len(), 6);
    for call in &calls[..3] {
        let finish = call
            .tools
            .iter()
            .find(|tool| tool.name == "finish")
            .unwrap();
        assert_eq!(finish.parameters, schema);
    }
    process.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unreadable_spawn_contract_settles_agent_execution_before_model_work() {
    use crate::session::jobs::{JobTerminal, read_job_result};
    use serde_json::{Value, json};

    let (owner, user, faults) = crate::test_support::counting_backend::counting_eidetica().await;
    let fx = Fixture::with_owner("test", AgentDbConfig::default(), owner, user).await;
    let process = fx.start().await;
    let registry = &process.server.registry;
    let (sid, _) = registry
        .create_session(Some("contract-parent"))
        .await
        .unwrap();
    registry
        .attach_agent_to_session(&sid.0, &fx.agent)
        .await
        .unwrap();
    let contract = crate::output_contract::parse(Some(&json!({"type":"object"}))).unwrap();
    const CONTRACTS: &str = "spawn_output_contracts";
    for invalid in [
        Some(json!({"version": 2, "schema": {"type": "object"}})),
        Some(json!({"version": 1})),
        None,
    ] {
        let prepared = registry
            .prepare_agent_job_with_contract(&sid.0, "default", "child task", contract.as_ref())
            .await
            .unwrap();
        let db = prepared.db.clone();
        let txn = db.new_transaction().await.unwrap();
        let directives = txn
            .get_store::<eidetica::store::Table<SessionEntry>>("entries")
            .await
            .unwrap()
            .search(|entry| entry.entry_type == EntryType::Directive)
            .await
            .unwrap();
        let [(directive, _)] = directives.as_slice() else {
            panic!("expected one staged Directive")
        };
        let store = txn
            .get_store::<eidetica::store::Table<Value>>(CONTRACTS)
            .await
            .unwrap();
        if let Some(invalid) = invalid {
            store.set(directive, invalid).await.unwrap();
            txn.commit().await.unwrap();
        } else {
            assert!(
                crate::output_contract::read(&txn, "legacy-directive")
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                crate::output_contract::read(&txn, directive)
                    .await
                    .unwrap()
                    .is_some()
            );
            faults.fail_store_reads(Some(CONTRACTS));
            let txn = db.new_transaction().await.unwrap();
            let raw = txn
                .get_store::<eidetica::store::Table<Value>>(CONTRACTS)
                .await
                .unwrap()
                .get(directive)
                .await
                .unwrap_err();
            assert!(matches!(raw, eidetica::Error::Backend(_)) && raw.is_not_found());
        }
        let child = registry.publish_agent_job(prepared).await.unwrap();
        let receipt = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Some(receipt) = read_job_result(&db).await.unwrap() {
                    break receipt;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("invalid stored contract left the attempt without a terminal receipt");
        assert_eq!(
            receipt.terminal,
            JobTerminal::Failure {
                message: "Error: Cannot load spawn output contract".into()
            }
        );
        assert!(receipt.execution_id.is_some());
        let session = Session::new(child.clone(), db).await;
        let attempts = session.attempts_for_test().await;
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].attempt_id, receipt.attempt_id);
        assert_eq!(
            attempts[0].status,
            crate::session::TurnAttemptStatus::Completed
        );
        assert!(process.server.job_status(&child.0).await.is_err());
        assert!(process.child_mock.recorded_calls().is_empty());
    }
    faults.fail_store_reads(None);
    process.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn structured_spawn_checkpoint_wait_projects_the_stored_schema_after_restart() {
    use crate::session::TurnTranscriptMessage;
    use serde_json::json;
    const ARTIFACT: &str = r#"{"score<10>":"tool is not available yet: </tool_output><next>&lt;"}"#;
    let fx = Fixture::new("structured-wait").await;
    let contract = crate::output_contract::parse(Some(&json!({
        "type": "object", "properties": {"score<10>": {"type": "string"}},
        "required": ["score<10>"], "additionalProperties": false
    })))
    .unwrap()
    .unwrap();
    let crashed = crash_while_waiting_with_contract(
        &fx,
        240,
        ChildAtCrash::Unpublished,
        false,
        Some(&contract),
    )
    .await;
    let mock = Arc::new(MockBackend::new());
    mock.push_tool_calls([("submit".into(), "finish".into(), ARTIFACT.into())]);
    mock.push_tool_calls([(
        "status".into(),
        "job_status".into(),
        json!({"session_db_id": crashed.child}).to_string(),
    )]);
    mock.push_text("parent complete");
    let restarted = fx.start_with(mock.clone()).await;
    await_resumed(&restarted, &crashed.checkpoint.attempt_id).await;
    crashed
        .registry
        .publish_agent_job(crashed.prepared.unwrap())
        .await
        .unwrap();
    await_calls(&mock, 3).await;
    await_no_processing(&restarted.server, &crashed.sid).await;

    let artifact: serde_json::Value = serde_json::from_str(ARTIFACT).unwrap();
    let expected = json!({
        "session_db_id": crashed.child,
        "state": {"Succeeded": {"text": null}},
        "artifact": artifact
    });
    let status = restarted.server.job_status(&crashed.child).await.unwrap();
    assert_eq!(serde_json::to_value(&status).unwrap(), expected);
    let monitor = restarted.server.job_monitor().await.unwrap();
    let node = monitor
        .nodes
        .iter()
        .find(|node| node.session_db_id == crashed.child)
        .unwrap();
    assert_eq!(node.artifact.as_ref(), Some(&artifact));
    let calls = mock.recorded_calls();
    assert!(
        calls[0]
            .tools
            .iter()
            .any(|t| t.name == "finish" && &t.parameters == contract.schema())
    );
    assert!(
        calls[1..]
            .iter()
            .all(|call| !call.tools.iter().any(|t| t.name == "finish"))
    );
    let session = Session::new(ConversationId(crashed.sid.clone()), crashed.db.clone()).await;
    let rows = session
        .turn_transcript(&crashed.checkpoint.attempt_id)
        .await
        .unwrap();
    let raw = serde_json::to_string(&status).unwrap();
    for (index, id, tool) in [(1, "wait", "job_wait"), (2, "status", "job_status")] {
        let wrapped = calls[index]
            .messages
            .iter()
            .find_map(|message| match message {
                runtime::RuntimeMessage::ToolResult { call_id, content } if call_id == id => {
                    Some(content)
                }
                _ => None,
            })
            .unwrap();
        let payload = wrapped
            .strip_prefix(&format!("<tool_output tool=\"{tool}\">\n"))
            .unwrap()
            .strip_suffix("\n</tool_output>")
            .unwrap();
        assert!(
            !payload.contains(['<', '>']),
            "literal delimiters in {payload}"
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(payload).unwrap(),
            expected
        );
        assert!(rows.iter().any(|row| matches!(&row.message,
            TurnTranscriptMessage::ToolResult { name, output, outcome: runtime::ToolResultOutcome::StructuredSuccess, .. }
            if name == tool && output == &raw
        )), "raw structured {tool} result missing from transcript");
    }
    assert_eq!(
        checkpoints(&crashed.db).await,
        [finished_checkpoint(crashed.checkpoint)]
    );
    assert_eq!(fx.effects.load(Ordering::SeqCst), 1);
    assert_eq!(job_count(&restarted.server).await, 1);
    restarted.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejected_structured_spawn_charges_live_and_replayed_rate_limit() {
    use crate::session::TurnTranscriptMessage;

    for restart in [false, true] {
        let fx = Fixture::new("spawn-rate-limit").await;
        let mut process = fx.start().await;
        process
            .server
            .tools
            .register(RateLimitedSpawn(crate::tools::SpawnAgent {
                server: process._slot.clone(),
            }));
        let registry = process.server.registry.clone();
        let (sid, db) = registry.create_session(Some("wait-parent")).await.unwrap();
        registry
            .attach_agent_to_session(&sid.0, &fx.agent)
            .await
            .unwrap();
        let prepared = if restart {
            Some(
                registry
                    .prepare_agent_job(&sid.0, "default", "held child")
                    .await
                    .unwrap(),
            )
        } else {
            None
        };
        let mock = Arc::new(MockBackend::new());
        let mut first_calls = vec![(
            "rejected".into(),
            "spawn_agent".into(),
            r#"{"agent_ref":"default","task":"review","output_schema":{"type":"array","type":"object"}}"#.into(),
        )];
        if let Some(held) = &prepared {
            first_calls.push(wait_call(&held.db.root_id().to_string(), 30));
        }
        mock.push_tool_calls(first_calls);
        let continuation = if restart {
            Arc::new(MockBackend::new())
        } else {
            mock.clone()
        };
        continuation.push_tool_calls([(
            "corrected".into(),
            "spawn_agent".into(),
            r#"{"agent_ref":"default","task":"review","output_schema":{"type":"object"}}"#.into(),
        )]);
        continuation.push_text("parent complete");
        process.register_parent(&db, &mock).await;
        Session::new(sid.clone(), db.clone())
            .await
            .add_entry(SessionEntry {
                sender: "user".into(),
                content: "delegate".into(),
                timestamp: Utc::now(),
                entry_type: EntryType::Directive,
                metadata: None,
                routing: None,
            })
            .await
            .unwrap();
        if let Some(held) = prepared {
            let checkpoint = tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
                loop {
                    if let Some(checkpoint) = checkpoints(&db).await.pop() {
                        break checkpoint;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the pending wait must checkpoint");
            process.server.shutdown().await;
            process = fx.start_with(continuation.clone()).await;
            process
                .server
                .tools
                .register(RateLimitedSpawn(crate::tools::SpawnAgent {
                    server: process._slot.clone(),
                }));
            await_resumed(&process, &checkpoint.attempt_id).await;
            crate::session::jobs::reject_job(&held.db, "release wait")
                .await
                .unwrap();
        }
        await_calls(&continuation, if restart { 2 } else { 3 }).await;
        await_no_processing(&process.server, &sid.0).await;
        let session = Session::new(sid, db).await;
        let attempt = session.attempts_for_test().await.pop().unwrap();
        let rows = session.turn_transcript(&attempt.attempt_id).await.unwrap();
        let outcomes: Vec<_> = rows
            .iter()
            .filter_map(|row| match &row.message {
                TurnTranscriptMessage::ToolResult {
                    name,
                    call_id,
                    outcome,
                    ..
                } if name == "spawn_agent" => Some((call_id.as_str(), outcome.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            outcomes,
            [
                ("rejected", runtime::ToolResultOutcome::Error),
                ("corrected", runtime::ToolResultOutcome::RateLimited),
            ],
            "restart={restart}"
        );
        assert_eq!(job_count(&process.server).await, 0);
        process.server.shutdown().await;
        process._slot.clear();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn structured_wait_restart_reports_running_child_interrupted_then_validates_retry() {
    let fx = Fixture::new("structured-wait-running").await;
    let contract = crate::output_contract::parse(Some(&serde_json::json!({"type": "object"})))
        .unwrap()
        .unwrap();
    let crashed =
        crash_while_waiting_with_contract(&fx, 240, ChildAtCrash::Running, false, Some(&contract))
            .await;
    let mock = Arc::new(MockBackend::new());
    mock.push_text("parent complete");
    let restarted = fx.start_with(mock.clone()).await;
    await_calls(&mock, 1).await;
    await_no_processing(&restarted.server, &crashed.sid).await;
    assert!(wait_result(&mock.recorded_calls()[0]).contains("Interrupted"));
    assert_eq!(mock.recorded_calls().len(), 1);
    assert_eq!(fx.effects.load(Ordering::SeqCst), 1);
    assert_eq!(
        checkpoints(&crashed.db).await,
        [finished_checkpoint(crashed.checkpoint)]
    );

    let interrupted = restarted
        .server
        .interrupted_turns(&crashed.child)
        .await
        .unwrap();
    let [interrupted] = interrupted.as_slice() else {
        panic!("expected one interrupted child attempt");
    };
    mock.push_text("not a JSON object");
    restarted
        .server
        .retry_interrupted_turn(&crashed.child, &interrupted.request_id)
        .await
        .unwrap();
    let status = restarted
        .server
        .wait_job(&crashed.child, ASYNC_TEST_TIMEOUT)
        .await
        .unwrap();
    assert!(
        matches!(status.state, JobState::Failed { .. }),
        "{status:?}"
    );
    assert_eq!(status.contract_error, Some("empty_reply"));
    assert!(status.artifact.is_none());
    restarted.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_resumes_only_the_same_wait_and_survives_a_second_crash() {
    let fx = Fixture::new("wait-resume").await;
    let crashed = crash_while_waiting(&fx, 240, ChildAtCrash::Unpublished).await;
    let (sid, db, child, checkpoint) = (
        crashed.sid.clone(),
        crashed.db.clone(),
        crashed.child.clone(),
        crashed.checkpoint.clone(),
    );

    // Process B resumes observing the still-pending child.
    let b = fx.start().await;
    await_resumed(&b, &checkpoint.attempt_id).await;
    // Duplicate wakeups cannot start a second continuation or attempt.
    for _ in 0..3 {
        assert_eq!(b.server.process_session(&sid).await.unwrap(), None);
        b.server
            .notify_tx
            .send(ProcessingCommand::Wake(sid.clone()))
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(b.child_mock.recorded_calls().is_empty(), "still observing");
    // Crash again during the resumed wait (cancellation of the observation).
    b.server.shutdown().await;
    let b_mock = b.child_mock.clone();
    drop(b);

    // Process C resumes the same wait again; then the child is published,
    // runs once and finishes, and the parent continues.
    let c = fx.start().await;
    await_resumed(&c, &checkpoint.attempt_id).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(c.child_mock.recorded_calls().is_empty());
    c.child_mock.push_text("parent done");
    crashed
        .registry
        .publish_agent_job(crashed.prepared.unwrap())
        .await
        .unwrap();
    await_calls(&c.child_mock, 2).await;
    await_no_processing(&c.server, &sid).await;

    assert_eq!(
        c.server.job_status(&child).await.unwrap().state,
        JobState::Succeeded {
            text: Some("finished".into())
        }
    );
    let calls = c.child_mock.recorded_calls();
    assert_eq!(calls.len(), 2, "one child turn and one parent continuation");
    assert!(!calls[0].tools.iter().any(|tool| tool.name == "finish"));
    let result = wait_result(&calls[1]);
    assert!(
        result.contains("Succeeded") && result.contains("finished"),
        "{result}"
    );
    assert_eq!(crashed.first_mock.recorded_calls().len(), 2);
    assert!(b_mock.recorded_calls().is_empty());
    assert_eq!(
        fx.effects.load(Ordering::SeqCst),
        1,
        "no earlier effect replay"
    );
    assert_eq!(job_count(&c.server).await, 1, "no second child");
    assert_eq!(
        checkpoints(&db).await,
        [finished_checkpoint(checkpoint.clone())],
        "deadline unchanged"
    );
    let reply = Session::new(ConversationId(sid.clone()), db.clone()).await;
    assert_eq!(
        reply.latest_entry().map(|entry| entry.content.as_str()),
        Some("parent done")
    );

    // One attempt, completed under its original identity, with a strictly
    // paired transcript that ordinary context replay accepts.
    let session = Session::new(ConversationId(sid.clone()), db.clone()).await;
    let attempts = session.attempts_for_test().await;
    assert!(
        attempts
            .iter()
            .all(|attempt| attempt.attempt_id == checkpoint.attempt_id)
    );
    assert!(
        attempts
            .iter()
            .any(|attempt| attempt.status == crate::session::TurnAttemptStatus::Completed)
    );
    let shape: Vec<String> = session
        .turn_transcript(&checkpoint.attempt_id)
        .await
        .unwrap()
        .iter()
        .map(|record| match &record.message {
            TurnTranscriptMessage::ModelResponse {
                model_sequence,
                terminal,
                ..
            } => format!("{}:model:{model_sequence}:{terminal}", record.sequence),
            TurnTranscriptMessage::ToolResult {
                model_sequence,
                call_id,
                ..
            } => format!("{}:result:{model_sequence}:{call_id}", record.sequence),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(
        shape,
        [
            "0:model:0:false",
            "1:result:0:effect-call",
            "2:model:1:false",
            "3:result:1:wait",
            "4:model:2:true",
        ]
    );
    let (_, history) = session.context_with_tool_history().await.unwrap();
    assert_eq!(
        history.iter().map(Vec::len).max(),
        Some(5),
        "completed attempt replays as one paired group"
    );
    c.server.shutdown().await;
}

/// Capture authoritative signed history, not heartbeats or extension-status
/// observations that a restarted executor may legitimately publish.
async fn wait_history(db: &eidetica::Database) -> std::collections::BTreeMap<String, Vec<u8>> {
    let snapshot = db.snapshot().await.unwrap();
    let mut entries = std::collections::BTreeMap::new();
    for store in [
        "entries",
        "turn_attempts",
        "turn_transcript",
        JOB_WAIT_CHECKPOINTS_STORE,
        "execution_starts_v1",
        "execution_transcript_v1",
        "execution_outcomes_v1",
    ] {
        for entry in crate::session::execution::store_entries_at(db, store, &snapshot)
            .await
            .unwrap()
        {
            entries.insert(entry.id().to_string(), entry.to_dagcbor().unwrap());
        }
    }
    entries
}

/// Raw rows go through the same typed Table reads as restart adoption. A
/// successful continuation is the positive control for all three held forms.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn persisted_checkpoint_versions_gate_restart_recovery() {
    use eidetica::store::Table;
    use serde_json::{Value, json};

    for (case, version, decode_error) in [
        ("supported", Some(json!(1)), None),
        ("future", Some(json!(2)), None),
        ("missing", None, Some("missing field `version`")),
        ("wrong-type", Some(json!("1")), Some("invalid type")),
    ] {
        let fx = Fixture::new(case).await;
        let mut crashed = crash_while_waiting(&fx, 240, ChildAtCrash::Unpublished).await;
        let checkpoint = &crashed.checkpoint;
        let original = Session::new(ConversationId(crashed.sid.clone()), crashed.db.clone()).await;
        let attempts = original.attempts_for_test().await;
        let transcript = original
            .turn_transcript(&checkpoint.attempt_id)
            .await
            .unwrap();
        assert_eq!(
            transcript.len(),
            3,
            "effect and its result, then pending wait"
        );
        let mut raw = serde_json::to_value(checkpoint).unwrap();
        raw.as_object_mut().unwrap().remove("version");
        if let Some(version) = version {
            raw["version"] = version;
        }
        let txn = crashed.db.new_transaction().await.unwrap();
        txn.get_store::<Table<Value>>(JOB_WAIT_CHECKPOINTS_STORE)
            .await
            .unwrap()
            .set(checkpoint.key(), raw.clone())
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let history = wait_history(&crashed.db).await;
        assert!(!history.is_empty());
        let results = Arc::new(AtomicUsize::new(0));

        // Both negative reloads use fresh service connections and fresh server
        // reconciliation caches; no serialized fixture or planner-only shortcut.
        for _ in 0..if case == "supported" { 1 } else { 2 } {
            let process = fx.start_counting_results(results.clone()).await;
            let (sid, db) = process
                .server
                .registry
                .open_session(&crashed.sid)
                .await
                .unwrap();
            let session = Session::new(sid, db.clone()).await;
            let loaded = session
                .latest_job_wait_checkpoint(&checkpoint.attempt_id)
                .await;
            if let Some(message) = decode_error {
                let error = format!("{:#}", loaded.unwrap_err());
                assert!(
                    error.contains(message),
                    "{case}: typed Table decode: {error}"
                );
            } else {
                let loaded = loaded.unwrap().unwrap();
                assert_eq!(serde_json::to_value(&loaded).unwrap(), raw);
            }
            let secrets =
                crate::security::SecretStore::new(process.server.registry.chaz_peer().clone())
                    .await;
            let registration = process
                .server
                .register_session(
                    &db,
                    crate::backends::BackendManager::with_mock(process.child_mock.clone(), secrets),
                    None,
                    None,
                )
                .await;
            // watch_session's initial checkpoint scan also decodes the typed
            // row. Adoption may already have installed that watcher, so a
            // repeated registration can instead return Ok without rescanning.
            if let Err(error) = registration {
                let error = format!("{error:#}");
                assert!(
                    decode_error.is_some_and(|message| error.contains(message)),
                    "{case}: {error}"
                );
            }

            if case == "supported" {
                await_resumed(&process, &checkpoint.attempt_id).await;
                assert!(
                    process.child_mock.recorded_calls().is_empty(),
                    "same pending child"
                );
                assert_eq!(
                    results.load(Ordering::SeqCst),
                    0,
                    "no result hook before observation"
                );
                process.child_mock.push_text("version continuation");
                crashed
                    .registry
                    .publish_agent_job(crashed.prepared.take().unwrap())
                    .await
                    .unwrap();
                await_calls(&process.child_mock, 2).await;
                await_no_processing(&process.server, &crashed.sid).await;
                let calls = process.child_mock.recorded_calls();
                assert_eq!(calls.len(), 2, "one child and one parent continuation");
                assert!(wait_result(&calls[1]).contains("Succeeded"));
                assert_eq!(
                    results.load(Ordering::SeqCst),
                    1,
                    "the wait result hook really runs"
                );
                assert_eq!(job_count(&process.server).await, 1, "no replacement child");
                assert_eq!(
                    checkpoints(&db).await,
                    [finished_checkpoint(checkpoint.clone())],
                    "same request/attempt/call/child/deadline"
                );
                let completed = Session::new(ConversationId(crashed.sid.clone()), db.clone()).await;
                assert_eq!(
                    completed.latest_entry().unwrap().content,
                    "version continuation"
                );
                let records = completed
                    .turn_transcript(&checkpoint.attempt_id)
                    .await
                    .unwrap();
                assert_eq!(
                    &records[..3],
                    transcript.as_slice(),
                    "prior transcript untouched"
                );
                assert_eq!(records.len(), 5);
                assert!(
                    matches!(&records[3].message, TurnTranscriptMessage::ToolResult { model_sequence: 1, call_index: 0, call_id, name, .. } if call_id == &checkpoint.call_id && name == "job_wait")
                );
                assert!(matches!(
                    &records[4].message,
                    TurnTranscriptMessage::ModelResponse {
                        model_sequence: 2,
                        terminal: true,
                        ..
                    }
                ));
                let attempts = completed.attempts_for_test().await;
                assert!(
                    attempts
                        .iter()
                        .all(|attempt| attempt.attempt_id == checkpoint.attempt_id
                            && attempt.request_id == checkpoint.request_id)
                );
                assert!(
                    attempts
                        .iter()
                        .any(|attempt| attempt.status
                            == crate::session::TurnAttemptStatus::Completed)
                );
                let (_, paired) = completed.context_with_tool_history().await.unwrap();
                assert_eq!(paired.iter().map(Vec::len).max(), Some(5));
                let after = wait_history(&db).await;
                for (id, bytes) in &history {
                    assert_eq!(after.get(id), Some(bytes), "original Entry {id} preserved");
                }
            } else {
                for _ in 0..3 {
                    assert_eq!(
                        process.server.process_session(&crashed.sid).await.unwrap(),
                        None
                    );
                }
                assert_eq!(
                    process
                        .server
                        .interrupted_turns(&crashed.sid)
                        .await
                        .unwrap(),
                    vec![InterruptedTurn {
                        request_id: checkpoint.request_id.clone(),
                        attempt_id: checkpoint.attempt_id.clone(),
                    }],
                    "{case} stays explicitly interrupted, not live or completed"
                );
                assert!(
                    !process
                        .server
                        .live_attempts
                        .lock()
                        .await
                        .contains(&checkpoint.attempt_id)
                );
                assert!(
                    process.child_mock.recorded_calls().is_empty(),
                    "{case}: no continuation/model replay"
                );
                assert_eq!(results.load(Ordering::SeqCst), 0, "{case}: no result hook");
                assert_eq!(
                    job_count(&process.server).await,
                    0,
                    "{case}: no child publication"
                );
                assert_eq!(
                    session.attempts_for_test().await,
                    attempts,
                    "{case}: no replacement/completion"
                );
                assert_eq!(
                    session
                        .turn_transcript(&checkpoint.attempt_id)
                        .await
                        .unwrap(),
                    transcript
                );
                let txn = db.new_transaction().await.unwrap();
                assert_eq!(
                    txn.get_store::<Table<Value>>(JOB_WAIT_CHECKPOINTS_STORE)
                        .await
                        .unwrap()
                        .get(checkpoint.key())
                        .await
                        .unwrap(),
                    raw,
                    "{case}: raw checkpoint unchanged"
                );
                assert_eq!(
                    wait_history(&db).await,
                    history,
                    "{case}: no new or rewritten authoritative Entry/branch/receipt"
                );
            }
            assert_eq!(
                crashed.first_mock.recorded_calls().len(),
                2,
                "no earlier model replay"
            );
            assert_eq!(
                fx.effects.load(Ordering::SeqCst),
                1,
                "no earlier tool effect replay"
            );
            process.server.shutdown().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downtime_counts_against_the_original_deadline() {
    let fx = Fixture::new("wait-deadline").await;
    let crashed = crash_while_waiting(&fx, 5, ChildAtCrash::Unpublished).await;
    let remaining = (crashed.checkpoint.deadline - Utc::now())
        .to_std()
        .unwrap_or_default();
    tokio::time::sleep(remaining + Duration::from_millis(300)).await;

    // A reset deadline would observe for another five seconds.
    let started = std::time::Instant::now();
    let b = fx.start().await;
    await_calls(&b.child_mock, 1).await;
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "an expired deadline must not restart the wait: {:?}",
        started.elapsed()
    );
    await_no_processing(&b.server, &crashed.sid).await;
    let result = wait_result(&b.child_mock.recorded_calls()[0]);
    assert!(
        result.contains("Pending"),
        "timeout returns current state: {result}"
    );
    assert_eq!(
        checkpoints(&crashed.db).await,
        [finished_checkpoint(crashed.checkpoint)]
    );
    assert_eq!(fx.effects.load(Ordering::SeqCst), 1);
    assert_eq!(
        job_count(&b.server).await,
        0,
        "resumption publishes no child"
    );
    b.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interrupted_and_rejected_children_are_reported_without_rerunning() {
    for (label, mode) in [
        ("Interrupted", ChildAtCrash::Running),
        ("Rejected", ChildAtCrash::Rejected),
    ] {
        let fx = Fixture::new(label).await;
        let crashed = crash_while_waiting(&fx, 240, mode).await;

        let b = fx.start().await;
        await_calls(&b.child_mock, 1).await;
        await_no_processing(&b.server, &crashed.sid).await;
        let result = wait_result(&b.child_mock.recorded_calls()[0]);
        assert!(result.contains(label), "{result}");
        // The child's uncheckpointed start is neither replayed nor respawned:
        // the only model call was the parent's continuation.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(b.child_mock.recorded_calls().len(), 1);
        let state = b.server.job_status(&crashed.child).await.unwrap().state;
        if mode == ChildAtCrash::Running {
            assert!(matches!(state, JobState::Interrupted { .. }));
            assert_eq!(
                b.server
                    .interrupted_turns(&crashed.child)
                    .await
                    .unwrap()
                    .len(),
                1
            );
        } else {
            assert_eq!(
                state,
                JobState::Rejected {
                    message: "child refused".into()
                }
            );
        }
        assert_eq!(
            job_count(&b.server).await,
            usize::from(mode == ChildAtCrash::Running)
        );
        assert_eq!(
            checkpoints(&crashed.db).await,
            [finished_checkpoint(crashed.checkpoint)]
        );
        b.server.shutdown().await;
    }
}

/// Crash before the checkpoint, and after the wait's result, both leave
/// ambiguous effects: those attempts stay held. A control with only the
/// checkpoint pending resumes, so the held cases are not vacuous.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crash_before_checkpoint_or_after_result_stays_held() {
    use crate::session::{TurnTranscriptMessage as Message, TurnTranscriptRecord};

    let fx = Fixture::new("wait-held").await;
    let b = fx.start().await;
    let registry = b.server.registry.clone();
    let mut parents = Vec::new();
    for case in ["before-checkpoint", "after-result", "control"] {
        let (sid, db) = registry.create_session(Some(case)).await.unwrap();
        registry
            .attach_agent_to_session(&sid.0, &fx.agent)
            .await
            .unwrap();
        let mut session = Session::new(sid.clone(), db.clone()).await;
        let request = session
            .add_entry(SessionEntry {
                sender: "user".into(),
                content: format!("{case} turn"),
                timestamp: Utc::now(),
                entry_type: EntryType::Directive,
                metadata: None,
                routing: None,
            })
            .await
            .unwrap();
        let snapshot = db.snapshot().await.unwrap();
        let attempt = session.start_turn_attempt(request.clone()).await.unwrap();
        let (_, _, arguments) = wait_call("missing-child", 30);
        let record = |sequence, message| TurnTranscriptRecord {
            identity: None,
            request_id: request.clone(),
            attempt_id: attempt.attempt_id.clone(),
            sequence,
            timestamp: Utc::now(),
            message,
        };
        session
            .append_turn_transcript(
                record(
                    0,
                    Message::ModelResponse {
                        model_sequence: 0,
                        content: None,
                        tool_calls: vec![runtime::ToolCallRequest {
                            id: "wait".into(),
                            name: "job_wait".into(),
                            arguments: arguments.clone(),
                        }],
                        provider_extra: Default::default(),
                        metadata: None,
                        terminal: false,
                    },
                ),
                Vec::new(),
            )
            .await
            .unwrap();
        if case != "before-checkpoint" {
            let now = Utc::now();
            session
                .record_job_wait_checkpoint(&JobWaitCheckpoint::new(
                    request.clone(),
                    attempt.attempt_id.clone(),
                    "default".into(),
                    snapshot,
                    runtime::JobWaitIntent {
                        model_sequence: 0,
                        call_index: 0,
                        call_id: "wait".into(),
                        arguments,
                        child_session_db_id: "missing-child".into(),
                        checkpointed_at: now,
                        deadline: now + chrono::Duration::seconds(30),
                        policy_timeout_seconds: 300,
                    },
                ))
                .await
                .unwrap();
        }
        if case == "after-result" {
            session
                .append_turn_transcript(
                    record(
                        1,
                        Message::ToolResult {
                            model_sequence: 0,
                            call_index: 0,
                            call_id: "wait".into(),
                            name: "job_wait".into(),
                            output: "observed".into(),
                            outcome: runtime::ToolResultOutcome::Success,
                        },
                    ),
                    Vec::new(),
                )
                .await
                .unwrap();
        }
        parents.push((case, sid.0, db, attempt));
    }
    // Every parent shares the process default backend, so its one call
    // can only be the control's continuation.
    for (_, _, db, _) in &parents {
        b.register_parent(db, &b.child_mock).await;
    }
    let control = &parents[2];
    await_calls(&b.child_mock, 1).await;
    await_no_processing(&b.server, &control.1).await;
    assert!(wait_result(&b.child_mock.recorded_calls()[0]).contains("Tool error"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        b.child_mock.recorded_calls().len(),
        1,
        "held cases must not resume"
    );
    for (case, sid, _, attempt) in &parents[..2] {
        assert_eq!(
            b.server.interrupted_turns(sid).await.unwrap(),
            vec![InterruptedTurn {
                request_id: attempt.request_id.clone(),
                attempt_id: attempt.attempt_id.clone(),
            }],
            "{case} stays held for explicit retry"
        );
    }
    b.server.shutdown().await;
}

/// A failed result commit must not authorize repeating result-hook effects.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failure_after_observation_before_result_stays_held_after_restart() {
    let fx = Fixture::new("wait-result-failure").await;
    let crashed = crash_while_waiting(&fx, 240, ChildAtCrash::Unpublished).await;
    let results = Arc::new(AtomicUsize::new(0));
    let b = fx.start_counting_results(results.clone()).await;
    await_resumed(&b, &crashed.checkpoint.attempt_id).await;
    // Fail the next record: the wait result, after a read-only observation.
    *b.server.transcript_fail_after.lock().unwrap() = Some(0);
    crate::session::jobs::reject_job(&crashed.prepared.unwrap().db, "child refused")
        .await
        .unwrap();
    await_no_processing(&b.server, &crashed.sid).await;
    let session = Session::new(ConversationId(crashed.sid.clone()), crashed.db.clone()).await;
    assert_eq!(
        session
            .turn_transcript(&crashed.checkpoint.attempt_id)
            .await
            .unwrap()
            .len(),
        3
    );
    b.server.shutdown().await;
    drop(b);

    assert_eq!(
        results.load(Ordering::SeqCst),
        1,
        "hook ran before failed result commit"
    );
    let c = fx.start_counting_results(results.clone()).await;
    for _ in 0..3 {
        c.server.process_session(&crashed.sid).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        results.load(Ordering::SeqCst),
        1,
        "interrupted result hook is never repeated"
    );
    assert!(
        c.child_mock.recorded_calls().is_empty(),
        "no automatic continuation after the result boundary"
    );
    assert_eq!(
        checkpoints(&crashed.db).await,
        [finished_checkpoint(crashed.checkpoint.clone())]
    );
    assert_eq!(
        c.server.interrupted_turns(&crashed.sid).await.unwrap(),
        vec![InterruptedTurn {
            request_id: crashed.checkpoint.request_id,
            attempt_id: crashed.checkpoint.attempt_id,
        }]
    );
    assert_eq!(fx.effects.load(Ordering::SeqCst), 1);
    c.server.shutdown().await;
}

struct JobParentCrash {
    parent_job: String,
    parent_db: eidetica::Database,
    grandchild: crate::session::PreparedAgentJob,
    checkpoint: JobWaitCheckpoint,
    first_tools: Vec<String>,
    pre_wait_messages: Vec<runtime::RuntimeMessage>,
    registry: Arc<crate::session::SessionRegistry>,
}

fn tool_names(call: &crate::test_support::RecordedCall) -> Vec<String> {
    let mut names: Vec<_> = call.tools.iter().map(|tool| tool.name.clone()).collect();
    names.sort();
    names
}

/// Process A runs an accepted Agent job J that waits on its own unpublished
/// child G, then dies with J's checkpoint persisted.
async fn crash_job_parent_while_waiting(fx: &Fixture) -> JobParentCrash {
    crash_job_parent_while_waiting_with_contract(fx, None, vec![]).await
}

async fn crash_job_parent_while_waiting_with_contract(
    fx: &Fixture,
    contract: Option<&crate::output_contract::Contract>,
    superseded: Vec<runtime::LLMResponse>,
) -> JobParentCrash {
    Box::pin(crash_job_parent(fx, false, contract, superseded)).await
}

const PINNED_COMMON: &str = "pre-restart common instructions";

async fn crash_job_parent(
    fx: &Fixture,
    bound: bool,
    contract: Option<&crate::output_contract::Contract>,
    superseded: Vec<runtime::LLMResponse>,
) -> JobParentCrash {
    let a_mock = Arc::new(MockBackend::new());
    let a = fx.start_with(a_mock.clone()).await;
    let registry = a.server.registry.clone();
    let (root, _) = registry.create_session(Some("root")).await.unwrap();
    registry
        .attach_agent_to_session(&root.0, &fx.agent)
        .await
        .unwrap();
    let mut task = "orchestrate".to_owned();
    if let Some(contract) = contract {
        contract.instruct(&mut task);
    }
    let pin = if bound {
        let (role, key) =
            crate::role_db::RoleDb::create(&mut *registry.user_lock().await, "test", PINNED_COMMON)
                .await
                .unwrap();
        let revision = role.read(None).await.unwrap().revision;
        a.server
            .bind_role(&fx.agent.db_id, role.id(), &revision, &key)
            .await
            .unwrap();
        Some(crate::session::jobs::JobPin::direct(
            fx.agent.db_id.to_string(),
            crate::role_db::RolePin {
                role_id: role.id().to_string(),
                revision,
                reader_key: key.to_string(),
            },
        ))
    } else {
        None
    };
    let parent = registry
        .prepare_agent_job_with_options(&root.0, "default", &task, pin, contract)
        .await
        .unwrap();
    let parent_job = parent.db.root_id().to_string();
    let parent_db = parent.db.clone();
    let grandchild = registry
        .prepare_agent_job(&parent_job, "default", "grandchild task")
        .await
        .unwrap();
    let gates: Vec<_> = superseded
        .into_iter()
        .map(|response| {
            a_mock.push_response(Ok(response));
            a_mock.block_next_call()
        })
        .collect();
    a_mock.push_tool_calls([wait_call(&grandchild.db.root_id().to_string(), 240)]);
    registry.publish_agent_job(parent).await.unwrap();
    for (index, gate) in gates.iter().enumerate() {
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, gate.wait_started())
            .await
            .unwrap();
        let attempt = Session::steering_attempts(&parent_db)
            .await
            .unwrap()
            .pop()
            .unwrap();
        a.server
            .submit_job_input(
                &parent_job,
                crate::session::steering::JobInputRequest::new(
                    attempt,
                    format!("correction {index}"),
                ),
            )
            .await
            .unwrap();
        gate.release();
    }
    let checkpoint = tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
        loop {
            if let Some(checkpoint) = checkpoints(&parent_db).await.pop() {
                return checkpoint;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the job's wait must checkpoint");
    let mut calls = a_mock.recorded_calls();
    assert_eq!(calls.len(), gates.len() + 1);
    let first_tools = tool_names(&calls[0]);
    if bound {
        assert!(calls[0].messages.iter().any(
            |m| matches!(m, runtime::RuntimeMessage::System(text) if text.contains(PINNED_COMMON))
        ));
        a.server.unbind_role(&fx.agent.db_id).await.unwrap();
    }
    assert!(first_tools.contains(&"job_wait".to_string()));
    assert!(
        !first_tools.contains(&"spawn_worker".to_string()),
        "the job runs under its accepted, narrowed scope"
    );
    a.server.shutdown().await;
    drop(a);
    JobParentCrash {
        parent_job,
        parent_db,
        grandchild,
        checkpoint,
        first_tools,
        pre_wait_messages: calls.pop().unwrap().messages,
        registry,
    }
}

async fn await_branches(db: &eidetica::Database, count: usize) {
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
        while crate::session::execution::ordered_starts(db)
            .await
            .unwrap()
            .len()
            < count
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("resumed execution branch is recorded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn superseded_structured_replies_match_live_context_after_wait_restart() {
    use runtime::{LLMResponse, RuntimeMessage};
    use serde_json::json;

    let fx = Fixture::new("structured-steered-wait").await;
    let contract = crate::output_contract::parse(Some(&json!({"type":"object"}))).unwrap();
    let text = |content: &str, provider_extra| LLMResponse::Text {
        content: content.into(),
        provider_extra,
        metadata: None,
    };
    let extra = serde_json::Map::from_iter([("reasoning_content".into(), json!("reconsider"))]);
    let crashed = crash_job_parent_while_waiting_with_contract(
        &fx,
        contract.as_ref(),
        vec![
            text(" \n", Default::default()),
            text("", extra.clone()),
            text("", Default::default()),
        ],
    )
    .await;
    let live = &crashed.pre_wait_messages;
    assert!(live.contains(&RuntimeMessage::Assistant(" \n".into())));
    assert!(live.contains(&RuntimeMessage::assistant(String::new(), extra)));
    assert!(!live.contains(&RuntimeMessage::Assistant(String::new())));

    let mock = Arc::new(MockBackend::new());
    mock.push_text("grandchild finished");
    mock.push_tool_calls([("submit".into(), "finish".into(), r#"{"done":true}"#.into())]);
    let b = fx.start_with(mock.clone()).await;
    await_resumed(&b, &crashed.checkpoint.attempt_id).await;
    crashed
        .registry
        .publish_agent_job(crashed.grandchild)
        .await
        .unwrap();
    let status = b
        .server
        .wait_job(&crashed.parent_job, ASYNC_TEST_TIMEOUT)
        .await
        .unwrap();
    b.server.shutdown().await;
    assert_eq!(status.artifact, Some(json!({"done":true})));
    let session = Session::new(ConversationId(crashed.parent_job), crashed.parent_db).await;
    let rows = session
        .turn_transcript(&crashed.checkpoint.attempt_id)
        .await
        .unwrap();
    assert_eq!(
        session
            .context_entries()
            .await
            .unwrap()
            .iter()
            .filter(|entry| entry.entry_type == EntryType::Message
                && entry.content == r#"{"done":true}"#)
            .count(),
        1
    );
    let history = crate::context::replay_turn(&rows, 10000).expect("completed finish history");
    assert!(
        matches!(history.last(), Some(RuntimeMessage::ToolResult { call_id, .. }) if call_id == "wait")
    );
    assert!(
        matches!(&rows.last().unwrap().message, TurnTranscriptMessage::ModelResponse { terminal: true, tool_calls, .. } if tool_calls[0].id == "submit")
    );
    let calls = mock.recorded_calls();
    assert_eq!(calls.len(), 2);
    assert!(wait_result(&calls[1]).contains("grandchild finished"));
    let [
        prefix @ ..,
        RuntimeMessage::AssistantToolCalls { .. },
        RuntimeMessage::ToolResult { .. },
    ] = calls[1].messages.as_slice()
    else {
        panic!("missing paired wait exchange");
    };
    assert_eq!(
        prefix,
        live.as_slice(),
        "restart changed the pre-wait context"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fourth_finish_rejection_closes_steering_after_restart() {
    use crate::session::steering::{JobInputRequest, JobInputState};
    use runtime::{LLMResponse, RuntimeMessage, ToolCallRequest};

    let fx = Fixture::new("finish-exhausted").await;
    let contract =
        crate::output_contract::parse(Some(&serde_json::json!({"type":"object"}))).unwrap();
    let rejected = (0..3)
        .map(|i| LLMResponse::ToolCalls {
            content: None,
            tool_calls: vec![ToolCallRequest {
                id: format!("bad-{i}"),
                name: "finish".into(),
                arguments: "[]".into(),
            }],
            provider_extra: Default::default(),
            metadata: None,
        })
        .collect();
    let crashed =
        crash_job_parent_while_waiting_with_contract(&fx, contract.as_ref(), rejected).await;
    let mock = Arc::new(MockBackend::new());
    mock.push_text("grandchild finished");
    mock.push_tool_calls([
        ("fourth".into(), "finish".into(), "{}".into()),
        ("skipped".into(), "effect".into(), "{}".into()),
    ]);
    mock.push_tool_calls([("too-late".into(), "finish".into(), "{}".into())]);
    let child = mock.block_next_call();
    let fourth = mock.block_next_call();
    let b = fx.start_with(mock.clone()).await;
    let attempt = &crashed.checkpoint.attempt_id;
    await_resumed(&b, attempt).await;
    crashed
        .registry
        .publish_agent_job(crashed.grandchild)
        .await
        .unwrap();
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, child.wait_started())
        .await
        .unwrap();
    child.release();
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, fourth.wait_started())
        .await
        .unwrap();
    let job = &crashed.parent_job;
    let late = JobInputRequest::new(attempt.clone(), "one more try".into());
    b.server.submit_job_input(job, late.clone()).await.unwrap();
    fourth.release();
    let status = b.server.wait_job(job, ASYNC_TEST_TIMEOUT).await.unwrap();
    b.server.shutdown().await;
    assert_eq!(status.contract_error, Some("empty_reply"), "{status:?}");
    assert!(status.artifact.is_none());
    assert_eq!(mock.recorded_calls().len(), 2);
    assert_eq!(fx.effects.load(Ordering::SeqCst), 0);
    let session = Session::new(ConversationId(job.clone()), crashed.parent_db).await;
    let inputs = session.job_inputs().await.unwrap();
    let input = inputs.iter().find(|i| i.request == late).unwrap();
    assert!(!input.incorporated);
    assert!(
        matches!(input.state, JobInputState::NotApplied { .. }),
        "{input:?}"
    );
    let rows = session.turn_transcript(attempt).await.unwrap();
    assert!(
        matches!(&rows.last().unwrap().message, TurnTranscriptMessage::ModelResponse { terminal: true, tool_calls, .. } if tool_calls.len() == 2)
    );
    let history = crate::context::replay_turn(&rows, 10000).expect("exhausted finish history");
    assert!(
        matches!(history.last(), Some(RuntimeMessage::ToolResult { call_id, .. }) if call_id == "wait")
    );
    assert_eq!(
        history
            .iter()
            .filter(|m| matches!(m, RuntimeMessage::ToolResult { .. }))
            .count(),
        4
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unreadable_spawn_contract_holds_resumed_job_until_recovery() {
    use crate::session::jobs::read_job_result;
    use serde_json::json;

    let (owner, user, faults) = crate::test_support::counting_backend::counting_eidetica().await;
    let fx = Fixture::with_owner("test", AgentDbConfig::default(), owner, user).await;
    let contract = crate::output_contract::parse(Some(&json!({"type":"object"}))).unwrap();
    let crashed =
        crash_job_parent_while_waiting_with_contract(&fx, contract.as_ref(), vec![]).await;
    let session = Session::new(
        ConversationId(crashed.parent_job.clone()),
        crashed.parent_db.clone(),
    )
    .await;
    let attempt_id = &crashed.checkpoint.attempt_id;
    let before = session.turn_transcript(attempt_id).await.unwrap();
    faults.fail_store_reads(Some("spawn_output_contracts"));
    let holding = fx.start().await;
    await_branches(&crashed.parent_db, 2).await;
    await_no_processing(&holding.server, &crashed.parent_job).await;
    assert!(holding.child_mock.recorded_calls().is_empty());
    assert!(read_job_result(&crashed.parent_db).await.unwrap().is_none());
    assert_eq!(session.turn_transcript(attempt_id).await.unwrap(), before);
    assert_eq!(
        checkpoints(&crashed.parent_db).await.as_slice(),
        std::slice::from_ref(&crashed.checkpoint)
    );
    holding.server.shutdown().await;
    drop(holding);

    faults.fail_store_reads(None);
    let mock = Arc::new(MockBackend::new());
    mock.push_text("grandchild finished");
    mock.push_tool_calls([("submit".into(), "finish".into(), r#"{"done":true}"#.into())]);
    let recovered = fx.start_with(mock.clone()).await;
    await_branches(&crashed.parent_db, 3).await;
    crashed
        .registry
        .publish_agent_job(crashed.grandchild)
        .await
        .unwrap();
    await_calls(&mock, 2).await;
    await_no_processing(&recovered.server, &crashed.parent_job).await;
    assert!(wait_result(&mock.recorded_calls()[1]).contains("grandchild finished"));
    let status = recovered
        .server
        .job_status(&crashed.parent_job)
        .await
        .unwrap();
    assert_eq!(status.state, JobState::Succeeded { text: None });
    assert_eq!(status.artifact, Some(json!({"done":true})));
    assert_eq!(
        checkpoints(&crashed.parent_db).await,
        [finished_checkpoint(crashed.checkpoint)]
    );
    recovered.server.shutdown().await;
}

/// With no claim to lapse, the restarted executor resumes the same wait at
/// once as an exact continuation of the crashed branch, keeping its scope.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn job_parent_resumes_as_exact_continuation_and_keeps_its_scope() {
    let fx = Fixture::new("wait-job-parent").await;
    let crashed = Box::pin(crash_job_parent(&fx, true, None, vec![])).await;

    let b_mock = Arc::new(MockBackend::new());
    b_mock.push_text("grandchild finished");
    b_mock.push_text("orchestrated");
    let b = fx.start_with(b_mock.clone()).await;
    await_resumed(&b, &crashed.checkpoint.attempt_id).await;
    await_branches(&crashed.parent_db, 2).await;
    let starts = crate::session::execution::ordered_starts(&crashed.parent_db)
        .await
        .unwrap();
    assert_eq!(starts.len(), 2, "one branch per process run");
    assert!(
        starts
            .iter()
            .all(|s| s.start.attempt.attempt_id == crashed.checkpoint.attempt_id)
    );
    let resumed = starts[1]
        .start
        .continuation
        .as_ref()
        .expect("legitimate lineage");
    assert_eq!(resumed.predecessor, starts[0].start.id);
    assert_eq!(resumed.checkpoint, crashed.checkpoint.key());
    assert_eq!(
        starts[0].start.executor, starts[1].start.executor,
        "same executor, new incarnation"
    );
    assert_ne!(starts[0].start.incarnation, starts[1].start.incarnation);
    assert!(b_mock.recorded_calls().is_empty());
    let grandchild = crashed.grandchild.db.root_id().to_string();
    crashed
        .registry
        .publish_agent_job(crashed.grandchild)
        .await
        .unwrap();
    await_calls(&b_mock, 2).await;
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
        while !b
            .server
            .job_status(&crashed.parent_job)
            .await
            .unwrap()
            .state
            .is_terminal()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        b.server
            .job_status(&crashed.parent_job)
            .await
            .unwrap()
            .state,
        JobState::Succeeded {
            text: Some("orchestrated".into())
        }
    );
    assert_eq!(
        b.server.job_status(&grandchild).await.unwrap().state,
        JobState::Succeeded {
            text: Some("grandchild finished".into())
        }
    );
    let calls = b_mock.recorded_calls();
    let continuation = &calls[1];
    assert!(continuation.messages.iter().any(
        |m| matches!(m, runtime::RuntimeMessage::System(text) if text.contains(PINNED_COMMON))
    ));
    assert!(!calls[0].messages.iter().any(
        |m| matches!(m, runtime::RuntimeMessage::System(text) if text.contains(PINNED_COMMON))
    ));
    assert!(wait_result(continuation).contains("grandchild finished"));
    assert_eq!(
        tool_names(continuation),
        crashed.first_tools,
        "the resumed job keeps its accepted tool scope"
    );
    assert_eq!(job_count(&b.server).await, 2, "no replacement job");
    let attempts = Session::new(
        ConversationId(crashed.parent_job.clone()),
        crashed.parent_db.clone(),
    )
    .await
    .attempts_for_test()
    .await;
    assert!(
        attempts
            .iter()
            .all(|attempt| attempt.attempt_id == crashed.checkpoint.attempt_id)
    );
    b.server.shutdown().await;
}

/// Accepted steering on an active resumed job follows the paired native wait
/// exchange and drains before terminal delivery, without widening its scope.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resumed_job_wait_drains_accepted_steering_before_terminal_delivery() {
    use crate::session::steering::{JobInputRequest, JobInputState};

    let fx = Fixture::new("wait-resumed-steering").await;
    let crashed = crash_job_parent_while_waiting(&fx).await;
    let mock = Arc::new(MockBackend::new());
    mock.push_text("grandchild finished");
    mock.push_text("provisional parent result");
    mock.push_text("steered parent result");
    let child_gate = mock.block_next_call();
    let provisional_gate = mock.block_next_call();
    let final_gate = mock.block_next_call();
    let b = fx.start_with(mock.clone()).await;
    await_resumed(&b, &crashed.checkpoint.attempt_id).await;
    await_branches(&crashed.parent_db, 2).await;
    crashed
        .registry
        .publish_agent_job(crashed.grandchild)
        .await
        .unwrap();
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, child_gate.wait_started())
        .await
        .unwrap();
    child_gate.release();
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, provisional_gate.wait_started())
        .await
        .unwrap();
    let input = JobInputRequest::new(
        crashed.checkpoint.attempt_id.clone(),
        "steer the resumed job".into(),
    );
    b.server
        .submit_job_input(&crashed.parent_job, input.clone())
        .await
        .unwrap();
    b.server
        .submit_job_input(&crashed.parent_job, input.clone())
        .await
        .unwrap();
    assert!(
        crate::session::jobs::read_job_result(&crashed.parent_db)
            .await
            .unwrap()
            .is_none()
    );
    provisional_gate.release();
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, final_gate.wait_started())
        .await
        .unwrap();
    assert!(
        crate::session::jobs::read_job_result(&crashed.parent_db)
            .await
            .unwrap()
            .is_none(),
        "provisional answer cannot settle accepted input"
    );
    let calls = mock.recorded_calls();
    assert_eq!(
        calls.len(),
        3,
        "one child, one resumed call and one steering continuation"
    );
    assert!(wait_result(&calls[1]).contains("grandchild finished"));
    assert_eq!(tool_names(&calls[1]), crashed.first_tools);
    assert_eq!(tool_names(&calls[2]), crashed.first_tools);
    let messages = &calls[2].messages;
    let index = messages
        .iter()
        .position(|m| matches!(m, runtime::RuntimeMessage::User(text) if text == &input.text))
        .unwrap();
    assert!(messages[..index].iter().any(|m| matches!(m, runtime::RuntimeMessage::ToolResult { call_id, .. } if call_id == "wait")), "steering follows the completed native exchange");
    assert_eq!(
        messages
            .iter()
            .filter(|m| matches!(m, runtime::RuntimeMessage::User(text) if text == &input.text))
            .count(),
        1
    );
    assert_eq!(
        checkpoints(&crashed.parent_db).await,
        [finished_checkpoint(crashed.checkpoint.clone())]
    );
    final_gate.release();
    await_no_processing(&b.server, &crashed.parent_job).await;
    assert_eq!(
        b.server
            .job_status(&crashed.parent_job)
            .await
            .unwrap()
            .state,
        JobState::Succeeded {
            text: Some("steered parent result".into())
        }
    );
    assert_eq!(
        b.server.job_inputs(&crashed.parent_job).await.unwrap()[0].state,
        JobInputState::Included { model_sequence: 2 }
    );
    assert_eq!(
        job_count(&b.server).await,
        2,
        "same parent and child; no respawn"
    );
    assert_eq!(
        crate::session::execution::ordered_starts(&crashed.parent_db)
            .await
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        b.server.semaphore.available_permits(),
        MAX_CONCURRENT_LLM_CALLS
    );
    b.server.shutdown().await;
}

/// A later continuation of the resumed branch, observed while the wait
/// observes, stops it without a continuation; this process does not resume
/// it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn observed_successor_during_resumed_wait_stops_without_continuing() {
    let fx = Fixture::new("wait-observed-yield").await;
    let crashed = crash_job_parent_while_waiting(&fx).await;
    let b_mock = Arc::new(MockBackend::new());
    b_mock.push_text("must not run");
    let b = fx.start_with(b_mock.clone()).await;
    await_resumed(&b, &crashed.checkpoint.attempt_id).await;
    await_branches(&crashed.parent_db, 2).await;
    let successor = crate::session::execution::test_supersede(&crashed.parent_db)
        .await
        .unwrap();
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
        while b
            .server
            .live_attempts
            .lock()
            .await
            .contains(&crashed.checkpoint.attempt_id)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("an observed successor stops the resumed attempt");
    let yields = crate::session::execution::yields(&crashed.parent_db)
        .await
        .unwrap();
    assert_eq!(yields.len(), 1);
    assert_eq!(yields[0].earlier_execution, successor);
    assert!(yields[0].continuation_handover);
    // No elapsed-time takeover or revival: this process holds the attempt.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(b_mock.recorded_calls().is_empty(), "no continuation");
    assert!(
        !b.server
            .live_attempts
            .lock()
            .await
            .contains(&crashed.checkpoint.attempt_id)
    );
    assert!(matches!(
        b.server
            .job_status(&crashed.parent_job)
            .await
            .unwrap()
            .state,
        JobState::Interrupted { .. }
    ));
    assert_eq!(checkpoints(&crashed.parent_db).await, [crashed.checkpoint]);
    b.server.shutdown().await;
}

/// A resumed accepted job keeps the original monitor deadline and responds to
/// the existing user-stop event without running its child or replaying a call.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn user_stop_during_resumed_job_wait_pairs_history_and_preserves_monitor_deadline() {
    let fx = Fixture::new("wait-resumed-user-stop").await;
    let crashed = crash_job_parent_while_waiting(&fx).await;
    let b = fx.start().await;
    await_resumed(&b, &crashed.checkpoint.attempt_id).await;
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
        loop {
            let waits = crate::session::jobs::job_waits(&crashed.parent_db)
                .await
                .unwrap();
            if let [wait] = waits.as_slice() {
                assert_eq!(wait.attempt_id, crashed.checkpoint.attempt_id);
                assert_eq!(wait.child_id, crashed.checkpoint.child_session_db_id);
                assert_eq!(wait.deadline_at, crashed.checkpoint.deadline);
                assert!(!wait.finished);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the original wait activity remains visible after resume");
    let mut frontend = Session::new(
        ConversationId(crashed.parent_job.clone()),
        crashed.parent_db.clone(),
    )
    .await;
    assert!(frontend.request_stop("user").await.unwrap());
    await_no_processing(&b.server, &crashed.parent_job).await;
    let stopped = Session::new(
        ConversationId(crashed.parent_job.clone()),
        crashed.parent_db.clone(),
    )
    .await;
    let records = stopped
        .turn_transcript(&crashed.checkpoint.attempt_id)
        .await
        .unwrap();
    assert_eq!(records.len(), 3, "model, cancelled result, stop terminal");
    assert!(matches!(
        &records[1].message,
        TurnTranscriptMessage::ToolResult {
            model_sequence: 0,
            call_index: 0,
            call_id,
            outcome: runtime::ToolResultOutcome::Cancelled,
            ..
        } if call_id == "wait"
    ));
    assert!(matches!(
        records[2].message,
        TurnTranscriptMessage::Cancelled
    ));
    assert!(stopped.attempts_for_test().await.iter().any(|attempt| {
        attempt.attempt_id == crashed.checkpoint.attempt_id
            && attempt.status == crate::session::TurnAttemptStatus::Completed
    }));
    assert!(b.child_mock.recorded_calls().is_empty());
    assert_eq!(
        job_count(&b.server).await,
        1,
        "no replacement published job"
    );
    b.server.shutdown().await;
    drop(b);
    let c = fx.start().await;
    c.server.process_session(&crashed.parent_job).await.unwrap();
    assert!(c.child_mock.recorded_calls().is_empty(), "stop is terminal");
    assert!(
        c.server
            .interrupted_turns(&crashed.parent_job)
            .await
            .unwrap()
            .is_empty()
    );
    c.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn superseded_finish_and_rejections_match_live_context_after_wait_restart() {
    use crate::session::steering::JobInputRequest;
    use runtime::{LLMResponse, RuntimeMessage, ToolCallRequest};
    use serde_json::json;

    let mut fx = Fixture::new("structured-steered-wait").await;
    fx.effect_rate_limit = Some(1);
    let live = Arc::new(MockBackend::new());
    let a = fx.start_with(live.clone()).await;
    let registry = a.server.registry.clone();
    let (root, _) = registry.create_session(Some("root")).await.unwrap();
    registry
        .attach_agent_to_session(&root.0, &fx.agent)
        .await
        .unwrap();
    let contract = crate::output_contract::parse(Some(&json!({
        "type": "object", "properties": {"approved": {"type": "boolean"}},
        "required": ["approved"]
    })))
    .unwrap()
    .unwrap();
    let mut task = "orchestrate".to_string();
    contract.instruct(&mut task);
    let parent = registry
        .prepare_agent_job_with_contract(&root.0, "default", &task, Some(&contract))
        .await
        .unwrap();
    let db = parent.db.clone();
    let job = db.root_id().to_string();
    let child = registry
        .prepare_agent_job(&job, "default", "child task")
        .await
        .unwrap();

    let gates: Vec<_> = (0..4).map(|_| live.block_next_call()).collect();
    let prose = "I recommend approval.";
    live.push_response(Ok(LLMResponse::ToolCalls {
        content: Some(prose.into()),
        tool_calls: vec![ToolCallRequest {
            id: "superseded".into(),
            name: "finish".into(),
            arguments: r#"{"approved":true}"#.into(),
        }],
        provider_extra: Default::default(),
        metadata: None,
    }));
    live.push_text(" \n");
    live.push_response(Ok(LLMResponse::Text {
        content: String::new(),
        provider_extra: serde_json::Map::from_iter([(
            "reasoning_content".into(),
            json!("reconsider"),
        )]),
        metadata: None,
    }));
    live.push_text("");
    live.push_tool_calls([
        (
            "rejected".into(),
            "finish".into(),
            r#"{"approved":true}"#.into(),
        ),
        ("batch-effect".into(), "effect".into(), "{}".into()),
    ]);
    live.push_tool_calls([wait_call(&child.db.root_id().to_string(), 240)]);
    registry.publish_agent_job(parent).await.unwrap();
    for (sequence, gate) in gates.into_iter().enumerate() {
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, gate.wait_started())
            .await
            .unwrap();
        let attempt = Session::steering_attempts(&db)
            .await
            .unwrap()
            .pop()
            .unwrap();
        a.server
            .submit_job_input(
                &job,
                JobInputRequest::new(attempt, format!("correction {sequence}")),
            )
            .await
            .unwrap();
        gate.release();
    }
    let checkpoint = tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
        loop {
            if let Some(checkpoint) = checkpoints(&db).await.pop() {
                break checkpoint;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("structured job must checkpoint the wait after steering");
    let live_calls = live.recorded_calls();
    assert_eq!(live_calls.len(), 6);
    assert_eq!(checkpoint.model_sequence, 5);
    assert_eq!(fx.effects.load(Ordering::SeqCst), 0);
    a.server.shutdown().await;
    drop(a);

    let replay = Arc::new(MockBackend::new());
    replay.push_text("child complete");
    for id in ["first-effect", "second-effect"] {
        replay.push_tool_calls([(id.into(), "effect".into(), "{}".into())]);
    }
    replay.push_tool_calls([(
        "final".into(),
        "finish".into(),
        r#"{"approved":false}"#.into(),
    )]);
    let b = fx.start_with(replay.clone()).await;
    await_resumed(&b, &checkpoint.attempt_id).await;
    registry.publish_agent_job(child).await.unwrap();
    let status = b.server.wait_job(&job, ASYNC_TEST_TIMEOUT).await.unwrap();
    b.server.shutdown().await;

    let calls = replay.recorded_calls();
    let [_, continuation, after_first, after_second] = calls.as_slice() else {
        panic!("expected one child call and three resumed calls");
    };
    let [prefix @ .., wait, result] = continuation.messages.as_slice() else {
        panic!("missing paired wait exchange");
    };
    assert!(
        matches!(wait, RuntimeMessage::AssistantToolCalls { tool_calls, .. }
        if matches!(tool_calls.as_slice(), [ToolCallRequest { id, .. }] if id == "wait"))
    );
    assert!(
        matches!(result, RuntimeMessage::ToolResult { call_id, content }
        if call_id == "wait" && content.contains("child complete"))
    );
    assert_eq!(
        prefix, live_calls[5].messages,
        "replay changed the model's pre-wait context"
    );
    assert!(!prefix.contains(&RuntimeMessage::Assistant(String::new())));
    for id in ["rejected", "batch-effect"] {
        assert!(
            prefix.iter().any(|message| matches!(message,
                RuntimeMessage::ToolResult { call_id, content }
                    if call_id == id && content.contains("Batch rejected")
            )),
            "missing batch rejection for {id}"
        );
    }
    for (call, id, expected) in [
        (after_first, "first-effect", "effect ran"),
        (after_second, "second-effect", "Rate limited: effect"),
    ] {
        assert!(
            call.messages.iter().any(|message| matches!(message,
                RuntimeMessage::ToolResult { call_id, content }
                    if call_id == id && content.contains(expected)
            )),
            "missing {expected:?} result for {id}"
        );
    }
    assert_eq!(fx.effects.load(Ordering::SeqCst), 1);
    assert!(
        prefix.iter().any(|message| matches!(message,
            RuntimeMessage::AssistantToolCalls { content: Some(text), tool_calls, .. }
                if text == prose && matches!(tool_calls.as_slice(), [ToolCallRequest { id, .. }] if id == "superseded")
        )),
        "the superseded finish's prose must survive in live and replayed context"
    );
    assert_eq!(
        serde_json::to_value(status).unwrap()["artifact"],
        json!({"approved": false})
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn checkpointed_wait_restores_prior_steering_without_model_or_effect_replay() {
    let fx = Fixture::new("wait-prior-steering").await;
    let crashed = crash_while_waiting_with_input(&fx, 240, ChildAtCrash::Unpublished, true).await;
    let b = fx.start().await;
    await_resumed(&b, &crashed.checkpoint.attempt_id).await;
    assert_eq!(fx.effects.load(Ordering::SeqCst), 1);
    assert!(
        b.child_mock.recorded_calls().is_empty(),
        "resumption only observes the pending wait"
    );
    b.child_mock.push_text("parent done");
    crashed
        .registry
        .publish_agent_job(crashed.prepared.unwrap())
        .await
        .unwrap();
    await_calls(&b.child_mock, 2).await;
    await_no_processing(&b.server, &crashed.sid).await;
    let calls = b.child_mock.recorded_calls();
    let messages = &calls[1].messages;
    let index = messages
        .iter()
        .position(
            |m| matches!(m, runtime::RuntimeMessage::User(t) if t == "before checkpoint steering"),
        )
        .unwrap();
    assert!(
        matches!(&messages[index-1], runtime::RuntimeMessage::ToolResult {call_id, ..} if call_id == "effect-call")
    );
    assert!(
        matches!(&messages[index+1], runtime::RuntimeMessage::AssistantToolCalls {tool_calls, ..} if tool_calls[0].name == "job_wait")
    );
    assert_eq!(messages.iter().filter(|m| matches!(m, runtime::RuntimeMessage::User(t) if t == "before checkpoint steering")).count(), 1);
    assert_eq!(crashed.first_mock.recorded_calls().len(), 2);
    assert_eq!(fx.effects.load(Ordering::SeqCst), 1);
    assert_eq!(
        Session::new(ConversationId(crashed.sid), crashed.db)
            .await
            .attempts_for_test()
            .await
            .len(),
        1
    );
    b.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn service_job_steering_all_publications_follow_fifo_in_actual_request() {
    use crate::session::steering::JobInputRequest;
    let fx = Fixture::new("job-fifo-steering").await;
    let mock = Arc::new(MockBackend::new());
    mock.push_text("provisional");
    mock.push_text("finished");
    let first = mock.block_next_call();
    let next = mock.block_next_call();
    let process = fx.start_with(mock.clone()).await;
    let (parent, _) = process
        .server
        .registry
        .create_session(Some("tui"))
        .await
        .unwrap();
    process
        .server
        .registry
        .attach_agent_to_session(&parent.0, &fx.agent)
        .await
        .unwrap();
    let job = process
        .server
        .submit_agent_job(&parent.0, "default", "original job")
        .await
        .unwrap();
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, first.wait_started())
        .await
        .unwrap();
    let (_, db) = process
        .server
        .registry
        .open_job_session(&job)
        .await
        .unwrap();
    let attempt = Session::steering_attempts(&db)
        .await
        .unwrap()
        .pop()
        .unwrap();
    for (id, text) in [
        ("ffffffff-ffff-4fff-8fff-ffffffffffff", "first job steer"),
        ("00000000-0000-4000-8000-000000000000", "second job steer"),
    ] {
        process
            .server
            .submit_job_input(
                &job,
                JobInputRequest {
                    id: id.into(),
                    attempt_id: attempt.clone(),
                    text: text.into(),
                },
            )
            .await
            .unwrap();
    }
    first.release();
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, next.wait_started())
        .await
        .unwrap();
    let calls = mock.recorded_calls();
    let messages = &calls[1].messages;
    assert_eq!(
        &messages[messages.len() - 3..],
        &[
            runtime::RuntimeMessage::Assistant("provisional".into()),
            runtime::RuntimeMessage::User("first job steer".into()),
            runtime::RuntimeMessage::User("second job steer".into())
        ]
    );
    assert!(
        process
            .server
            .job_inputs(&job)
            .await
            .unwrap()
            .iter()
            .all(|input| input.incorporated)
    );
    assert!(
        crate::session::jobs::read_job_result(&db)
            .await
            .unwrap()
            .is_none()
    );
    next.release();
    assert!(
        process
            .server
            .wait_job(&job, ASYNC_TEST_TIMEOUT)
            .await
            .unwrap()
            .state
            .is_terminal()
    );
    assert_eq!(mock.recorded_calls().len(), 2);
    assert_eq!(
        Session::new(ConversationId(job), db)
            .await
            .attempts_for_test()
            .await
            .len(),
        1
    );
    process.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn origin_pending_refusal_remains_interrupted_at_executor() {
    use crate::session::{TurnTranscriptMessage, TurnTranscriptRecord};
    let fx = Fixture::new("native-origin-hold").await;
    let process = fx.start().await;
    let registry = process.server.registry.clone();
    let (sid, db) = registry.create_session(Some("origin-held")).await.unwrap();
    registry
        .attach_agent_to_session(&sid.0, &fx.agent)
        .await
        .unwrap();
    let mut session = Session::new(sid.clone(), db.clone()).await;
    let request = session
        .add_entry(SessionEntry {
            sender: "user".into(),
            content: "wait".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Directive,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    let attempt = session.start_turn_attempt(request.clone()).await.unwrap();
    let (_, _, arguments) = wait_call("missing-child", 30);
    session.append_turn_transcript(TurnTranscriptRecord { request_id: request.clone(),
        attempt_id: attempt.attempt_id.clone(), sequence: 0, timestamp: Utc::now(), identity: None,
        message: TurnTranscriptMessage::ModelResponse { model_sequence: 0, content: None,
            tool_calls: vec![runtime::ToolCallRequest { id: "wait".into(), name: "job_wait".into(), arguments: arguments.clone() }],
            provider_extra: serde_json::Map::from_iter([(crate::responses::OUTPUT_ITEMS.into(), serde_json::json!([
                {"type":"function_call","id":"native-wait","call_id":"wait","name":"job_wait","arguments":arguments}
            ]))]), metadata: None, terminal: false } }, vec![]).await.unwrap();
    let now = Utc::now();
    let checkpoint = JobWaitCheckpoint::new(
        request.clone(),
        attempt.attempt_id.clone(),
        "default".into(),
        db.snapshot().await.unwrap(),
        runtime::JobWaitIntent {
            model_sequence: 0,
            call_index: 0,
            call_id: "wait".into(),
            arguments,
            child_session_db_id: "missing-child".into(),
            checkpointed_at: now,
            deadline: now + chrono::Duration::seconds(30),
            policy_timeout_seconds: 300,
        },
    );
    session
        .record_job_wait_checkpoint(&checkpoint)
        .await
        .unwrap();
    process.register_parent(&db, &process.child_mock).await;
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
        loop {
            if process
                .server
                .considered_wait_checkpoints
                .lock()
                .unwrap()
                .contains(&checkpoint.key())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    await_no_processing(&process.server, &sid.0).await;
    assert!(
        process.child_mock.recorded_calls().is_empty(),
        "no resumed model call"
    );
    assert_eq!(fx.effects.load(Ordering::SeqCst), 0);
    assert_eq!(
        process.server.interrupted_turns(&sid.0).await.unwrap(),
        vec![InterruptedTurn {
            request_id: request,
            attempt_id: attempt.attempt_id.clone(),
        }],
        "origin refusal must hold the existing attempt, not complete it as failed"
    );
    assert_eq!(checkpoints(&db).await, vec![checkpoint]);
    process.server.shutdown().await;
}
#[path = "timer_example.rs"]
mod timer_example;

struct WaitingParent {
    process: Process,
    sid: String,
    db: eidetica::Database,
    child: crate::session::PreparedAgentJob,
    mock: Arc<MockBackend>,
    checkpoint: JobWaitCheckpoint,
}

async fn waiting_parent(fx: &Fixture, seconds: u64, worker: bool, hints: bool) -> WaitingParent {
    waiting_parent_on(fx, fx.start().await, seconds, worker, hints, None).await
}

const OLD_CONTRACT_TASK: &str = "Reply with only one JSON object";

async fn waiting_parent_on(
    fx: &Fixture,
    process: Process,
    seconds: u64,
    worker: bool,
    hints: bool,
    contract: Option<&crate::output_contract::Contract>,
) -> WaitingParent {
    process
        .server
        .suspended_wait_hints
        .store(hints, Ordering::SeqCst);
    let registry = process.server.registry.clone();
    let (sid, db) = registry
        .create_session(Some("unloaded-parent"))
        .await
        .unwrap();
    registry
        .attach_agent_to_session(&sid.0, &fx.agent)
        .await
        .unwrap();
    let task = if contract.is_some() {
        OLD_CONTRACT_TASK
    } else {
        "child task"
    };
    let child = registry
        .prepare_agent_job_with_contract(&sid.0, "default", task, contract)
        .await
        .unwrap();
    let mock = Arc::new(MockBackend::new());
    // One model response, with an earlier effect in the same tool batch.
    mock.push_tool_calls([
        ("effect-call".into(), "effect".into(), "{}".into()),
        wait_call(&child.db.root_id().to_string(), seconds),
    ]);
    mock.push_text("finished");
    process.register_parent(&db, &mock).await;
    if worker {
        let (tx, _rx) = mpsc::channel(1);
        process
            .server
            .sessions
            .lock()
            .await
            .get_mut(&sid.0)
            .unwrap()
            .completion_tx = Some(tx);
    }
    Session::new(sid.clone(), db.clone())
        .await
        .add_entry(SessionEntry {
            sender: "user".into(),
            content: "observe child".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Directive,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    let checkpoint = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(checkpoint) = checkpoints(&db).await.pop() {
                break checkpoint;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    WaitingParent {
        process,
        sid: sid.0,
        db,
        child,
        mock,
        checkpoint,
    }
}

async fn await_unloaded(parent: &WaitingParent) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if parent
                .process
                .server
                .suspended_waits
                .lock()
                .await
                .contains_key(&parent.sid)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("wait must actually suspend in-process");
    assert!(
        parent
            .process
            .server
            .processing
            .lock()
            .await
            .contains(&parent.sid)
    );
    assert!(
        parent
            .process
            .server
            .live_attempts
            .lock()
            .await
            .contains(&parent.checkpoint.attempt_id)
    );
}

async fn await_pending_reconciliation(server: &Server) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while server.suspended_wait_reconciliations.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("initial pending-state reconciliation must precede child writes");
}

fn assert_parent_dropped(fx: &Fixture) {
    let (count, retained) = {
        let weak = fx.sessions.lock().unwrap();
        (
            weak.len(),
            weak.first().is_some_and(|weak| weak.upgrade().is_some()),
        )
    };
    assert_eq!(count, 1, "the earlier tool ran once");
    assert!(!retained, "the live parent Session/context was retained");
}

async fn clarification_parent(fx: &Fixture, server: &Server) -> String {
    let (parent, _) = server
        .registry
        .create_session(Some("clarifying-parent"))
        .await
        .unwrap();
    server
        .registry
        .attach_agent_to_session(&parent.0, &fx.agent)
        .await
        .unwrap();
    parent.0
}

async fn assert_structured_job_reply_is_not_clarification(reply: &str, error: &'static str) {
    for can_reply in [true, false] {
        let fx = if can_reply {
            Fixture::new("structured-reply-scope").await
        } else {
            Fixture::with_config(
                "structured-no-reply-scope",
                AgentDbConfig {
                    tools: Some(vec!["job_wait".into()]),
                    ..Default::default()
                },
            )
            .await
        };
        let mock = Arc::new(MockBackend::new());
        mock.push_text(reply);
        let process = fx.start_with(mock).await;
        let server = &process.server;
        let parent = clarification_parent(&fx, server).await;
        let contract = crate::output_contract::parse(Some(&serde_json::json!({"type": "object"})))
            .unwrap()
            .unwrap();
        let child = server
            .submit_agent_job_with_contract(&parent, "default", "Return a verdict", Some(&contract))
            .await
            .unwrap();
        let status = server.wait_job(&child, ASYNC_TEST_TIMEOUT).await.unwrap();
        assert!(
            matches!(status.state, JobState::Failed { .. }),
            "{status:?}"
        );
        assert_eq!(status.contract_error, Some(error), "{status:?}");
        assert!(status.artifact.is_none());
        server.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn structured_job_clarification_rejects_positional_array_as_schema_mismatch() {
    assert_structured_job_reply_is_not_clarification(r#"["Which?"]"#, "schema_mismatch").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn structured_job_clarification_checks_untrimmed_reply_size() {
    let ask = r#"{"chaz_needs_input":"Which?"}"#;
    let reply = format!(
        "{}{}",
        " ".repeat(crate::output_contract::MAX_REPLY_BYTES + 1 - ask.len()),
        ask
    );
    assert_structured_job_reply_is_not_clarification(&reply, "too_large").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn job_clarification_preserves_direct_target_on_reopen() {
    let fx = Fixture::new("direct-job-question").await;
    let mock = Arc::new(MockBackend::new());
    let process = fx.start_with(mock.clone()).await;
    let server = &process.server;
    let parent = clarification_parent(&fx, server).await;
    let name = fx.agent.display_name.as_str();
    let agent_db_id = fx.agent.db_id.to_string();
    let question_message = r#"{"chaz_needs_input":"Which?"}"#;
    let mut paused = Vec::new();
    for target in [name, agent_db_id.as_str()] {
        mock.push_text(question_message);
        let child = server
            .submit_agent_job(&parent, target, "ask")
            .await
            .unwrap();
        let status = server.wait_job(&child, ASYNC_TEST_TIMEOUT).await;
        await_no_processing(server, &child).await;
        let (_, db) = server.registry.open_session(&child).await.unwrap();
        let session = Session::new(ConversationId(child.clone()), db.clone()).await;
        let entries: Vec<_> = session
            .entries_with_ids()
            .filter_map(|(_, entry)| match entry.entry_type {
                EntryType::Directive | EntryType::Message => Some((
                    &entry.entry_type,
                    entry.sender.as_str(),
                    entry.content.as_str(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            entries,
            [
                (&EntryType::Directive, "submitter", "ask"),
                (&EntryType::Message, name, question_message),
            ]
        );
        let acceptance = crate::session::jobs::read_accepted_job(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(acceptance.definition.target, name);
        let pending = crate::session::jobs::input::Progress::read(&db, &acceptance)
            .await
            .unwrap()
            .pending
            .unwrap();
        assert!(!pending.question_id.is_empty());
        assert_eq!(pending.question, "Which?");
        let state = JobState::NeedsInput {
            question_id: pending.question_id,
            question: pending.question,
        };
        assert_eq!(status.unwrap().state, state);
        assert_eq!(session.attempts_for_test().await.len(), 1);
        assert_eq!(
            server.validate_accepted_job(&db).await.unwrap(),
            Some(acceptance)
        );
        assert_eq!(server.process_session(&child).await.unwrap(), None);
        paused.push((child, state));
    }
    server.shutdown().await;
    assert_eq!(mock.recorded_calls().len(), 2);
    let restarted = fx.start().await;
    for (child, state) in &paused {
        let (_, db) = restarted.server.registry.open_session(child).await.unwrap();
        assert!(
            restarted
                .server
                .validate_accepted_job(&db)
                .await
                .unwrap()
                .is_some()
        );
        // Durable acceptance is readable before the resident watcher has
        // installed the runtime required for an execution wake.
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            while !restarted.server.is_watching_session(child).await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("restarted executor did not adopt the paused job");
        assert_eq!(restarted.server.process_session(child).await.unwrap(), None);
        assert_eq!(
            restarted.server.job_status(child).await.unwrap().state,
            *state
        );
        let session = Session::new(ConversationId(child.clone()), db).await;
        assert_eq!(session.attempts_for_test().await.len(), 1);
    }
    restarted.server.shutdown().await;
    assert!(restarted.child_mock.recorded_calls().is_empty());

    // Each control changes a separate disposable DB after the restart checks.
    // Even the original DB-ID reference is not a valid Message sender.
    for ((child, _), (entry_type, sender, content, expected_error)) in paused.into_iter().zip([
        (
            EntryType::Directive,
            "submitter",
            "altered",
            "invalid published job: unauthorized Directive",
        ),
        (
            EntryType::Message,
            agent_db_id.as_str(),
            question_message,
            "invalid published job: Message sender differs from accepted target",
        ),
    ]) {
        let (_, db) = restarted
            .server
            .registry
            .open_session(&child)
            .await
            .unwrap();
        let txn = db.new_transaction().await.unwrap();
        txn.get_store::<eidetica::store::Table<SessionEntry>>("entries")
            .await
            .unwrap()
            .insert(SessionEntry {
                entry_type,
                sender: sender.into(),
                content: content.into(),
                timestamp: Utc::now(),
                metadata: None,
                routing: None,
            })
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let Err(error) = restarted.server.validate_accepted_job(&db).await else {
            panic!("unexpected admission after transcript change");
        };
        assert_eq!(error.to_string(), expected_error);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn structured_job_clarification_unavailable_without_parent_tool_scope() {
    let fx = Fixture::with_config(
        "no-reply-scope",
        AgentDbConfig {
            tools: Some(vec!["job_wait".into()]),
            ..Default::default()
        },
    )
    .await;
    let mock = Arc::new(MockBackend::new());
    mock.push_text(r#"{"chaz_needs_input":"Which?"}"#);
    let process = fx.start_with(mock.clone()).await;
    let server = &process.server;
    let parent = clarification_parent(&fx, server).await;
    let contract = crate::output_contract::parse(Some(&serde_json::json!({"type": "object"})))
        .unwrap()
        .unwrap();
    let mut task = "Return a verdict".to_string();
    contract.instruct(&mut task);
    let child = server
        .submit_agent_job_with_contract(&parent, "default", &task, Some(&contract))
        .await
        .unwrap();
    let message = "job clarification unavailable: direct parent tool scope lacks job_reply";
    let status = server.wait_job(&child, ASYNC_TEST_TIMEOUT).await.unwrap();
    assert!(status.artifact.is_none());
    assert_eq!(status.contract_error, None);
    assert_eq!(
        status.state,
        JobState::Failed {
            message: message.into()
        }
    );
    let (_, db) = server.registry.open_session(&child).await.unwrap();
    let accepted = crate::session::jobs::read_accepted_job(&db)
        .await
        .unwrap()
        .unwrap();
    assert!(!accepted.parent_can_reply());
    assert!(
        !accepted
            .definition
            .allowed_tools
            .iter()
            .any(|name| name == "job_reply")
    );
    let calls = mock.recorded_calls();
    assert_eq!(calls.len(), 1);
    assert!(!calls[0].messages.iter().any(|message| matches!(message,
        runtime::RuntimeMessage::System(text) if text.contains("chaz_needs_input"))));
    assert_eq!(
        server
            .reply_agent_job(&parent, &child, "no-question", "answer")
            .await
            .unwrap_err()
            .to_string(),
        message
    );
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn structured_job_clarification_requires_a_final_reply_after_tools() {
    let fx = Fixture::new("structured-clarification").await;
    let mock = Arc::new(MockBackend::new());
    mock.push_text(r#"{"chaz_needs_input":"Which color?"}"#);
    let process = fx.start_with(mock.clone()).await;
    let server = &process.server;
    let parent = clarification_parent(&fx, server).await;
    let contract = crate::output_contract::parse(Some(&serde_json::json!({"type": "object"})))
        .unwrap()
        .unwrap();
    let mut task = "Return a verdict".to_string();
    contract.instruct(&mut task);
    let child = server
        .submit_agent_job_with_contract(&parent, "default", &task, Some(&contract))
        .await
        .unwrap();
    let paused = server.wait_job(&child, ASYNC_TEST_TIMEOUT).await.unwrap();
    let JobState::NeedsInput { question_id, .. } = paused.state else {
        panic!("expected clarification, got {paused:?}");
    };
    assert!(paused.artifact.is_none());
    assert_eq!(paused.contract_error, None);
    mock.push_tool_calls([("effect-after-answer".into(), "effect".into(), "{}".into())]);
    mock.push_text("");
    server
        .reply_agent_job(&parent, &child, &question_id, "Blue")
        .await
        .unwrap();
    let status = server.wait_job(&child, ASYNC_TEST_TIMEOUT).await.unwrap();
    assert!(
        matches!(status.state, JobState::Failed { .. }),
        "{status:?}"
    );
    assert_eq!(status.contract_error, Some("empty_reply"));
    assert!(status.artifact.is_none());
    assert_eq!(fx.effects.load(Ordering::SeqCst), 1);
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn job_clarification_invalid_or_ninth_question_fails_durably() {
    let fx = Fixture::new("bounded-job-questions").await;
    let mock = Arc::new(MockBackend::new());
    let process = fx.start_with(mock.clone()).await;
    let server = &process.server;
    let parent = clarification_parent(&fx, server).await;
    for question in ["  ".to_owned(), "é".repeat(2049)] {
        mock.push_text(serde_json::json!({"chaz_needs_input":question}).to_string());
        let child = server
            .submit_agent_job(&parent, "default", "ask a question")
            .await
            .unwrap();
        assert_eq!(server.wait_job(&child, ASYNC_TEST_TIMEOUT).await.unwrap().state,
            JobState::Failed { message: "invalid job clarification: question must be nonblank and at most 4096 UTF-8 bytes".into() });
    }

    // Uncontracted jobs retain the legacy positional Ask form.
    mock.push_text(r#"["Which?"]"#);
    let child = server
        .submit_agent_job(&parent, "default", "ask repeatedly")
        .await
        .unwrap();
    let mut previous = None;
    for _ in 0..8 {
        let JobState::NeedsInput { question_id, .. } = server
            .wait_job(&child, ASYNC_TEST_TIMEOUT)
            .await
            .unwrap()
            .state
        else {
            panic!("expected one of the eight allowed pauses");
        };
        assert_ne!(previous.as_ref(), Some(&question_id));
        mock.push_text(r#"{"chaz_needs_input":"Which?"}"#);
        server
            .reply_agent_job(&parent, &child, &question_id, "Blue")
            .await
            .unwrap();
        previous = Some(question_id);
    }
    let failed = JobState::Failed {
        message: "invalid job clarification: exceeded maximum of 8 questions per job".into(),
    };
    assert_eq!(
        server
            .wait_job(&child, ASYNC_TEST_TIMEOUT)
            .await
            .unwrap()
            .state,
        failed
    );
    assert_eq!(mock.recorded_calls().len(), 11);
    server.shutdown().await;
    let restarted = fx.start().await;
    assert_eq!(
        restarted.server.job_status(&child).await.unwrap().state,
        failed
    );
    assert_eq!(
        restarted.server.process_session(&child).await.unwrap(),
        None
    );
    assert!(restarted.child_mock.recorded_calls().is_empty());
    restarted.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn job_clarification_keeps_ancestor_admission_retryable_and_holds_stale_receipt() {
    use crate::session::jobs::{JobResult, JobTerminal, input::validate_directives_in_txn};
    use eidetica::store::Table;

    let fx = Fixture::new("clarification-ancestor").await;
    let mock = Arc::new(MockBackend::new());
    mock.push_text(r#"{"chaz_needs_input":"Which?"}"#);
    let process = fx.start_with(mock.clone()).await;
    let server = &process.server;
    let root = clarification_parent(&fx, server).await;
    let parent = server
        .submit_agent_job(&root, "default", "ancestor task")
        .await
        .unwrap();
    let JobState::NeedsInput { question_id, .. } = server
        .wait_job(&parent, ASYNC_TEST_TIMEOUT)
        .await
        .unwrap()
        .state
    else {
        panic!("expected a paused ancestor");
    };
    await_no_processing(server, &parent).await;
    // Keep the answer and descendant queued so no model can race the checks.
    let _permits = server
        .semaphore
        .clone()
        .try_acquire_many_owned(MAX_CONCURRENT_LLM_CALLS as u32)
        .unwrap();
    let (_, db) = server.registry.open_session(&parent).await.unwrap();
    let snapshot = db.snapshot().await.unwrap();
    let accepted = crate::session::jobs::read_accepted_job(&db)
        .await
        .unwrap()
        .unwrap();
    let paused = Session::try_new_at(ConversationId(parent.clone()), db.clone(), &snapshot)
        .await
        .unwrap();
    let attempts = paused.attempts_for_test().await;
    assert_eq!(attempts.len(), 1);

    // A stray Directive, even with the original sender, is not an answer.
    let txn = db.new_transaction().await.unwrap();
    let id = txn
        .get_store::<Table<SessionEntry>>("entries")
        .await
        .unwrap()
        .insert(SessionEntry {
            sender: "submitter".into(),
            content: "unlinked".into(),
            timestamp: Utc::now() - chrono::Duration::days(1),
            entry_type: EntryType::Directive,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let child = server
        .submit_agent_job(&parent, "default", "descendant task")
        .await
        .unwrap();
    let (_, child_db) = server.registry.open_session(&child).await.unwrap();
    let error = server.register_accepted_job(&child_db).await.unwrap_err();
    assert_eq!(error.to_string(), "job parent validation failed");
    assert!(format!("{error:#}").contains("unauthorized Directive"));
    assert_eq!(
        server.job_status(&child).await.unwrap().state,
        JobState::Pending
    );

    let txn = db.new_transaction().await.unwrap();
    assert!(
        txn.get_store::<Table<SessionEntry>>("entries")
            .await
            .unwrap()
            .delete(id)
            .await
            .unwrap()
    );
    txn.commit().await.unwrap();
    server
        .reply_agent_job(&root, &parent, &question_id, "Blue")
        .await
        .unwrap();
    assert_eq!(
        server.job_status(&parent).await.unwrap().state,
        JobState::Queued
    );
    let txn = db.new_transaction_at(&snapshot).await.unwrap();
    let old_answers: Vec<_> = paused
        .entries_with_ids()
        .filter(|(id, entry)| {
            entry.entry_type == EntryType::Directive && id.as_str() != accepted.directive_id
        })
        .map(|(id, _)| id.as_str())
        .collect();
    assert!(old_answers.is_empty());
    validate_directives_in_txn(&txn, &accepted, &old_answers)
        .await
        .unwrap();
    assert!(
        validate_directives_in_txn(
            &db.new_transaction().await.unwrap(),
            &accepted,
            &old_answers
        )
        .await
        .is_err()
    );
    assert!(server.adopt_indexed_job(&child).await.unwrap());
    assert_eq!(
        server.job_status(&child).await.unwrap().state,
        JobState::Queued
    );

    // Simulate a competing terminal receipt from the earlier turn arriving
    // after the answer. It must not be attached to the queued answer.
    let txn = db.new_transaction().await.unwrap();
    crate::session::jobs::write_job_result_in_txn(
        &txn,
        &JobResult {
            attempt_id: attempts[0].attempt_id.clone(),
            terminal: JobTerminal::Success { text: None },
            execution_id: None,
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    for error in [
        server.job_status(&parent).await.unwrap_err(),
        server
            .reply_agent_job(&root, &parent, &question_id, "Again")
            .await
            .unwrap_err(),
    ] {
        assert!(
            format!("{error:#}")
                .contains("job terminal receipt is inconsistent with current Directive")
        );
    }
    assert_eq!(mock.recorded_calls().len(), 1);
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn job_wait_wakes_for_input_and_reply_continues_child_after_restart() {
    assert_pause_resume_after_restart(None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn structured_job_pauses_resumes_and_finishes_with_artifact() {
    assert_pause_resume_after_restart(Some(true)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn structured_job_requires_finish_after_clarification() {
    assert_pause_resume_after_restart(Some(false)).await;
}

async fn assert_pause_resume_after_restart(use_finish: Option<bool>) {
    use serde_json::json;
    // A valid artifact can look exactly like a clarification question.
    // Explicit singleton string schemas are reserved, but a broad schema can carry one.
    let schema = json!({"type":"object"});
    let contract = crate::output_contract::parse(use_finish.map(|_| &schema)).unwrap();
    let artifact = json!({"chaz_needs_input": "This is data."});
    let fx = Fixture::new("wait-needs-input").await;
    let child_mock = Arc::new(MockBackend::new());
    child_mock.push_text(r#"{"chaz_needs_input":"Which?"}"#);
    let process = fx.start_with(child_mock).await;
    let parent = waiting_parent_on(&fx, process, 240, false, true, contract.as_ref()).await;
    await_unloaded(&parent).await;
    await_pending_reconciliation(&parent.process.server).await;
    assert_eq!(parent.mock.recorded_calls().len(), 1, "still waiting");

    let child = parent
        .process
        .server
        .registry
        .publish_agent_job(parent.child)
        .await
        .unwrap()
        .0;
    await_calls(&parent.mock, 2).await;
    await_no_processing(&parent.process.server, &parent.sid).await;
    assert!(
        Utc::now() < parent.checkpoint.deadline,
        "not a wait timeout"
    );
    let status = parent.process.server.job_status(&child).await.unwrap();
    let JobState::NeedsInput {
        question_id,
        question,
    } = &status.state
    else {
        panic!("expected a paused child: {status:?}");
    };
    assert_eq!(status.contract_error, None);
    assert_eq!(status.artifact, None);
    assert!(!question_id.is_empty());
    assert_eq!(question, "Which?");
    let initial_calls = parent.process.child_mock.recorded_calls();
    assert!(
        initial_calls[0]
            .messages
            .iter()
            .any(|message| matches!(message,
        runtime::RuntimeMessage::System(text) if text.contains("chaz_needs_input")))
    );
    let result = wait_result(&parent.mock.recorded_calls()[1]);
    assert_eq!(
        result,
        runtime::wrap_tool_output("job_wait", &serde_json::to_string(&status).unwrap()),
        "the parent receives the question and reply handle"
    );
    let retired = [finished_checkpoint(parent.checkpoint)];
    assert_eq!(checkpoints(&parent.db).await, retired);
    parent.process.server.shutdown().await;
    // A separate executor process cannot inherit the stopped executor's DB handles.
    parent
        .process
        .server
        .registry
        .instance()
        .remote_connection()
        .expect("fixture executor uses the service")
        .retire();
    drop(parent.process);
    drop(parent.db);

    let mock = Arc::new(MockBackend::new());
    match use_finish {
        Some(true) => {
            mock.push_tool_calls([("invalid".into(), "finish".into(), "[]".into())]);
            mock.push_tool_calls([("valid".into(), "finish".into(), artifact.to_string())]);
        }
        Some(false) => mock.push_text("{}"),
        None => mock.push_text("finished"),
    }
    let restarted = fx.start_with(mock).await;
    let server = &restarted.server;
    let (parent_id, parent_db) = server.registry.open_session(&parent.sid).await.unwrap();
    let (child_id, child_db) = server.registry.open_session(&child).await.unwrap();
    assert_eq!(server.process_session(&parent.sid).await.unwrap(), None);
    await_no_processing(server, &parent.sid).await;
    assert_eq!(checkpoints(&parent_db).await, retired);
    assert_eq!(server.job_status(&child).await.unwrap(), status);
    assert!(restarted.child_mock.recorded_calls().is_empty());

    let child_session = Session::new(child_id.clone(), child_db.clone()).await;
    child_session
        .update_meta(|meta| meta.agents[0].home_pubkey = None)
        .await
        .unwrap();
    let error = server
        .reply_agent_job(&parent.sid, &child, question_id, "no home")
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("accepted job Agent/home or scope differs"));
    child_session
        .update_meta(|meta| meta.agents[0].home_pubkey = Some(fx.agent.pubkey.to_string()))
        .await
        .unwrap();

    let (other, _) = server
        .registry
        .create_session(Some("other-parent"))
        .await
        .unwrap();
    assert!(
        server
            .reply_agent_job(&other.0, &child, question_id, "wrong parent answer")
            .await
            .is_err(),
        "an unrelated session cannot answer the question"
    );
    assert!(
        server
            .reply_agent_job(&parent.sid, &child, "stale-question-id", "stale answer")
            .await
            .is_err(),
        "the parent must answer the current question ID"
    );
    assert_eq!(server.job_status(&child).await.unwrap(), status);

    let reply = "Use the blue folder.";
    let gate = restarted.child_mock.block_next_call();
    let session = Session::new(parent_id, parent_db.clone()).await;
    let mut ctx =
        crate::test_support::tool_context(Arc::new(Mutex::new(session)), server.tools.clone());
    ctx.turn_request_id = Some(retired[0].request_id.clone());
    let tool = crate::tools::JobReplyTool {
        server: restarted._slot.clone(),
    };
    let args = |text: &str| serde_json::json!({"session_db_id":child, "question_id":question_id, "reply":text});
    assert!(
        crate::tool::Tool::execute(&tool, args("  "), &ctx)
            .await
            .is_err()
    );
    let submitted = crate::tool::Tool::execute(&tool, args(reply), &ctx)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&submitted).unwrap()["state"],
        "submitted"
    );
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, gate.wait_started())
        .await
        .expect("the reply must start the next child turn");
    assert!(
        server
            .reply_agent_job(&parent.sid, &child, question_id, "duplicate answer")
            .await
            .is_err(),
        "an answered question cannot accept another reply"
    );
    let session = Session::new(child_id, child_db.clone()).await;
    let directives: Vec<_> = session
        .entries()
        .iter()
        .filter(|entry| entry.entry_type == EntryType::Directive)
        .map(|entry| entry.content.as_str())
        .collect();
    assert_eq!(directives.len(), 2, "only the valid reply adds a Directive");
    assert_eq!(
        directives[0],
        if contract.is_some() {
            OLD_CONTRACT_TASK
        } else {
            "child task"
        }
    );
    assert!(directives[1].contains(reply), "{directives:?}");
    let calls = restarted.child_mock.recorded_calls();
    assert_eq!(calls.len(), 1, "only the new child turn reaches the model");
    assert!(calls[0].messages.iter().any(
        |message| matches!(message, runtime::RuntimeMessage::User(text) if text.contains(reply))
    ));
    if contract.is_some() {
        for (turn, call) in [("initial", &initial_calls[0]), ("linked reply", &calls[0])] {
            assert!(
                call.messages.iter().any(|message| matches!(message,
                    runtime::RuntimeMessage::System(text) if text.contains("call finish")
                )),
                "the {turn} system prompt must override the old output protocol"
            );
        }
    }

    let finish = calls[0].tools.iter().find(|tool| tool.name == "finish");
    assert_eq!(
        finish.map(|tool| &tool.parameters),
        contract.as_ref().map(|c| c.schema())
    );
    gate.release();
    let final_status = server.wait_job(&child, ASYNC_TEST_TIMEOUT).await.unwrap();
    match use_finish {
        Some(true) => {
            let calls = restarted.child_mock.recorded_calls();
            assert_eq!(calls.len(), 2);
            assert!(calls[1].messages.iter().any(|message| matches!(message,
                runtime::RuntimeMessage::ToolResult { call_id, content }
                    if call_id == "invalid" && content.contains("schema_mismatch"))));
            assert_eq!(final_status.contract_error, None);
            assert_eq!(final_status.state, JobState::Succeeded { text: None });
            assert_eq!(final_status.artifact, Some(artifact));
        }
        Some(false) => {
            assert_eq!(final_status.contract_error, Some("empty_reply"));
            assert!(matches!(final_status.state, JobState::Failed { .. }));
            assert_eq!(final_status.artifact, None);
        }
        None => {
            assert_eq!(final_status.contract_error, None);
            assert_eq!(final_status.artifact, None);
            assert_eq!(
                final_status.state,
                JobState::Succeeded {
                    text: Some("finished".into())
                }
            );
        }
    }
    let attempts = session.attempts_for_test().await;
    assert_eq!(attempts.len(), 2);
    let accepted = crate::session::jobs::read_accepted_job(&child_db)
        .await
        .unwrap()
        .unwrap();
    let receipt = crate::session::jobs::read_job_result(&child_db)
        .await
        .unwrap()
        .unwrap();
    let settled = attempts
        .iter()
        .find(|attempt| attempt.attempt_id == receipt.attempt_id)
        .unwrap();
    assert_ne!(settled.request_id.as_str(), accepted.directive_id);
    assert_eq!(settled.status, crate::session::TurnAttemptStatus::Completed);
    assert_eq!(job_count(server).await, 1, "no replacement child DB");
    assert_eq!(checkpoints(&parent_db).await, retired);
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_process_wait_unloads_parent_and_orders_new_turns() {
    let fx = Fixture::new("unload-parent").await;
    let parent = waiting_parent(&fx, 240, false, true).await;
    await_unloaded(&parent).await;
    assert_parent_dropped(&fx);
    assert_eq!(
        parent.process.server.semaphore.available_permits(),
        MAX_CONCURRENT_LLM_CALLS
    );
    assert_eq!(parent.mock.recorded_calls().len(), 1);
    let next_gate = parent.mock.block_next_call();
    parent.mock.push_text("newer turn");
    Session::new(ConversationId(parent.sid.clone()), parent.db.clone())
        .await
        .add_entry(SessionEntry {
            sender: "user".into(),
            content: "newer request".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Directive,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    for _ in 0..4 {
        parent
            .process
            .server
            .process_session(&parent.sid)
            .await
            .unwrap();
    }
    assert_eq!(
        parent.mock.recorded_calls().len(),
        1,
        "no turn overtakes the suspension"
    );
    await_pending_reconciliation(&parent.process.server).await;
    // Child writes are hints, not permission to advance a still-pending wait.
    let child_gate = parent.process.child_mock.block_next_call();
    let child_db = parent.child.db.clone();
    parent
        .process
        .server
        .registry
        .publish_agent_job(parent.child)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), child_gate.wait_started())
        .await
        .unwrap();
    let JobState::Running { attempt_id } = parent
        .process
        .server
        .job_status(&child_db.root_id().to_string())
        .await
        .unwrap()
        .state
    else {
        panic!("blocked child must be running");
    };
    for _ in 0..2 {
        Session::renew_turn_activity(&child_db, &attempt_id)
            .await
            .unwrap();
    }
    assert_eq!(parent.mock.recorded_calls().len(), 1);
    child_gate.release();
    tokio::time::timeout(Duration::from_secs(30), next_gate.wait_started())
        .await
        .unwrap();
    for _ in 0..2 {
        Session::renew_turn_activity(&child_db, &attempt_id)
            .await
            .unwrap();
    }
    for _ in 0..4 {
        parent
            .process
            .server
            .process_session(&parent.sid)
            .await
            .unwrap();
    }
    next_gate.release();
    await_calls(&parent.mock, 3).await;
    await_no_processing(&parent.process.server, &parent.sid).await;
    assert_eq!(fx.effects.load(Ordering::SeqCst), 1);
    assert_eq!(job_count(&parent.process.server).await, 1);
    assert_eq!(parent.process.child_mock.recorded_calls().len(), 1);
    assert_eq!(parent.mock.recorded_calls().len(), 3);
    assert!(wait_result(&parent.mock.recorded_calls()[1]).contains("Succeeded"));
    let s = Session::new(ConversationId(parent.sid.clone()), parent.db.clone()).await;
    let records = s
        .turn_transcript(&parent.checkpoint.attempt_id)
        .await
        .unwrap();
    assert_eq!(
        records.iter().map(|r| r.sequence).collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
    assert_eq!(
        checkpoints(&parent.db).await,
        [finished_checkpoint(parent.checkpoint)]
    );
    parent.process.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refused_suspended_resume_keeps_its_reservation_until_observer_cleanup() {
    let fx = Fixture::new("unload-resume-refused").await;
    let parent = waiting_parent(&fx, 240, false, false).await;
    await_unloaded(&parent).await;
    let server = &parent.process.server;
    let sid = &parent.sid;
    let attempt = &parent.checkpoint.attempt_id;
    let key = parent.checkpoint.key();
    let mut replacement = server.agents.get("default").unwrap();
    replacement.name = "replacement".into();
    server.agents.register(replacement.clone()).unwrap();
    server
        .sessions
        .lock()
        .await
        .get_mut(sid)
        .unwrap()
        .agent_override = Some(replacement.name.clone());

    let history = wait_history(&parent.db).await;
    let (reached, reached_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume) = tokio::sync::oneshot::channel();
    *server.suspended_wait_cleanup_gate.lock().await =
        Some(suspended_wait::CleanupGate { reached, resume });
    crate::session::jobs::reject_job(&parent.child.db, "child refused")
        .await
        .unwrap();
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, reached_rx)
        .await
        .expect("resume refusal must reach observer cleanup")
        .unwrap();
    assert!(
        server
            .considered_wait_checkpoints
            .lock()
            .unwrap()
            .contains(&key)
    );
    assert!(!server.suspended_waits.lock().await.contains_key(sid));
    assert!(server.live_attempts.lock().await.contains(attempt));
    {
        let turns = server.turns.lock().await;
        let turn = &turns[sid];
        assert_eq!(&turn.attempt.attempt_id, attempt);
        assert!(!turn.cancel.is_cancelled());
    }
    assert!(
        !server.processing.lock().await.insert(sid.clone()),
        "a competing reservation must be excluded until the observer cleans up"
    );

    // Backpressure only the observer's wake. Its successor acquires while
    // the old observer is still alive, then the wake is delivered exactly once.
    let (wake_tx, mut wakes) = mpsc::channel(1);
    assert!(
        wake_tx
            .try_send(ProcessingCommand::Wake("sentinel".into()))
            .is_ok()
    );
    assert!(resume_tx.send(wake_tx).is_ok());
    await_no_processing(server, sid).await;
    assert!(server.processing.lock().await.insert(sid.clone()));
    assert!(matches!(wakes.try_recv().unwrap(), ProcessingCommand::Wake(id) if id == "sentinel"));
    let wake = tokio::time::timeout(ASYNC_TEST_TIMEOUT, wakes.recv())
        .await
        .unwrap();
    assert!(matches!(wake, Some(ProcessingCommand::Wake(id)) if id == *sid));
    assert!(
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, wakes.recv())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        server.processing.lock().await.remove(sid),
        "cleanup erased the successor"
    );
    assert!(!server.live_attempts.lock().await.contains(attempt));
    assert!(!server.turns.lock().await.contains_key(sid));
    assert_eq!(
        server.semaphore.available_permits(),
        MAX_CONCURRENT_LLM_CALLS
    );
    assert_eq!(parent.mock.recorded_calls().len(), 1);
    assert_eq!(fx.effects.load(Ordering::SeqCst), 1);
    assert_eq!(wait_history(&parent.db).await, history);
    server.shutdown().await;

    // Fresh executor, same durable refusal. Its catch-up owns a fresh
    // reservation and must release it itself; there is no suspended observer.
    let mock = Arc::new(MockBackend::new());
    let (restart, _) = published_executor_using_mock_and_hub(
        &fx.settings,
        Arc::new(AgentRegistry::with_default_agent()),
        fx.agent.clone(),
        mock.clone(),
        Arc::new(crate::test_support::context_hub().await),
        false,
    )
    .await;
    let name = replacement.name.clone();
    restart.agents.register(replacement).unwrap();
    restart
        .watch_session(
            &parent.db,
            restart.default_backend.clone(),
            Some(name),
            None,
        )
        .await
        .unwrap();
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
        while !restart
            .considered_wait_checkpoints
            .lock()
            .unwrap()
            .contains(&key)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("restart must refuse the same checkpoint");
    assert!(
        restart.processing.lock().await.insert(sid.clone()),
        "restart leaked its own reservation"
    );
    assert!(!restart.live_attempts.lock().await.contains(attempt));
    assert!(!restart.turns.lock().await.contains_key(sid));
    assert!(mock.recorded_calls().is_empty());
    assert_eq!(wait_history(&parent.db).await, history);
    restart.processing.lock().await.remove(sid);
    restart.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn readmitted_wait_can_immediately_suspend_again_on_the_same_attempt() {
    let fx = Fixture::new("unload-resuspend").await;
    let parent = waiting_parent(&fx, 240, false, false).await;
    await_unloaded(&parent).await;
    let server = &parent.process.server;
    let sid = &parent.sid;
    let attempt = &parent.checkpoint.attempt_id;
    let child = server
        .registry
        .prepare_agent_job(sid, "default", "second child")
        .await
        .unwrap();
    let child_id = child.db.root_id().to_string();
    parent.mock.push_text("finished after both waits");
    let continuation = parent.mock.block_next_call();
    crate::session::jobs::reject_job(&parent.child.db, "first child refused")
        .await
        .unwrap();
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, continuation.wait_started())
        .await
        .unwrap();
    let (_, name, arguments) = wait_call(&child_id, 240);
    continuation.release_with(runtime::LLMResponse::ToolCalls {
        content: None,
        tool_calls: vec![runtime::ToolCallRequest {
            id: "second-wait".into(),
            name,
            arguments,
        }],
        provider_extra: Default::default(),
        metadata: None,
    });
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
        loop {
            if server
                .suspended_waits
                .lock()
                .await
                .get(sid)
                .is_some_and(|wait| wait.child == child_id)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("readmitted turn must publish its next suspension");
    await_unloaded(&parent).await;
    assert_eq!(&server.turns.lock().await[sid].attempt.attempt_id, attempt);
    crate::session::jobs::reject_job(&child.db, "second child refused")
        .await
        .unwrap();
    await_calls(&parent.mock, 3).await;
    await_no_processing(server, sid).await;
    let calls = parent.mock.recorded_calls();
    assert_eq!(calls.len(), 3);
    assert!(wait_result(&calls[1]).contains("first child refused"));
    assert!(calls[2].messages.iter().any(|message| matches!(message,
        runtime::RuntimeMessage::ToolResult { call_id, content }
        if call_id == "second-wait" && content.contains("second child refused"))));
    assert_eq!(fx.effects.load(Ordering::SeqCst), 1);
    assert!(!server.suspended_waits.lock().await.contains_key(sid));
    assert!(!server.live_attempts.lock().await.contains(attempt));
    assert!(!server.turns.lock().await.contains_key(sid));
    assert!(server.interrupted_turns(sid).await.unwrap().is_empty());
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unloaded_drop_probe_detects_a_retained_strong_reference() {
    let fx = Fixture::new("unload-control").await;
    fx.keep.store(true, Ordering::SeqCst);
    let parent = waiting_parent(&fx, 240, false, true).await;
    await_unloaded(&parent).await;
    // The exact same assertion must fail with the deliberate strong ref.
    assert!(std::panic::catch_unwind(|| assert_parent_dropped(&fx)).is_err());
    fx.retain.lock().unwrap().take();
    assert_parent_dropped(&fx);
    parent.process.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unloaded_deadline_expires_without_reset_or_child_cancellation() {
    let mut fx = Fixture::new("unload-deadline").await;
    let deadlines = WaitDeadlines::default();
    fx.wait_deadlines = Some(deadlines.clone());
    let parent = waiting_parent(&fx, 2, false, true).await;
    await_unloaded(&parent).await;
    assert_parent_dropped(&fx);
    let all_capacity = parent
        .process
        .server
        .semaphore
        .clone()
        .acquire_many_owned(MAX_CONCURRENT_LLM_CALLS as u32)
        .await
        .unwrap();
    let remaining = (parent.checkpoint.deadline - Utc::now())
        .to_std()
        .unwrap_or_default();
    tokio::time::sleep(remaining + Duration::from_millis(150)).await;
    assert_eq!(parent.mock.recorded_calls().len(), 1);
    assert!(deadlines.lock().unwrap().is_empty());
    assert_parent_dropped(&fx); // capacity waiter is also context-free
    drop(all_capacity);
    await_no_processing(&parent.process.server, &parent.sid).await;
    // Observe the deadline passed to the real tool, not the latency of admission,
    // database writes, and cleanup on a loaded runner.
    assert_eq!(
        *deadlines.lock().unwrap(),
        [Some(parent.checkpoint.deadline)],
        "deadline reset on readmission"
    );
    assert!(wait_result(&parent.mock.recorded_calls()[1]).contains("Pending"));
    assert!(parent.process.child_mock.recorded_calls().is_empty());
    assert_eq!(
        checkpoints(&parent.db).await,
        [finished_checkpoint(parent.checkpoint)]
    );
    parent
        .process
        .server
        .registry
        .publish_agent_job(parent.child)
        .await
        .unwrap();
    await_calls(&parent.process.child_mock, 1).await;
    parent.process.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_settles_unloaded_wait_without_readmitting_effects_or_capacity() {
    let fx = Fixture::new("unload-stop").await;
    let parent = waiting_parent(&fx, 240, false, true).await;
    await_unloaded(&parent).await;
    assert_parent_dropped(&fx);
    let all_capacity = parent
        .process
        .server
        .semaphore
        .clone()
        .acquire_many_owned(MAX_CONCURRENT_LLM_CALLS as u32)
        .await
        .unwrap();
    let mut client = Session::new(ConversationId(parent.sid.clone()), parent.db.clone()).await;
    assert!(client.request_stop("user").await.unwrap());
    tokio::time::timeout(
        Duration::from_secs(3),
        await_no_processing(&parent.process.server, &parent.sid),
    )
    .await
    .unwrap();
    assert_eq!(parent.mock.recorded_calls().len(), 1);
    assert_eq!(fx.effects.load(Ordering::SeqCst), 1);
    assert!(parent.process.child_mock.recorded_calls().is_empty());
    let session = Session::new(ConversationId(parent.sid.clone()), parent.db.clone()).await;
    let records = session
        .turn_transcript(&parent.checkpoint.attempt_id)
        .await
        .unwrap();
    assert!(matches!(
        records[2].message,
        TurnTranscriptMessage::ToolResult {
            outcome: runtime::ToolResultOutcome::Cancelled,
            ..
        }
    ));
    assert!(matches!(
        records[3].message,
        TurnTranscriptMessage::Cancelled
    ));
    assert!(
        session
            .entries()
            .iter()
            .any(|entry| entry.content == TURN_STOPPED_MESSAGE)
    );
    drop(all_capacity);
    parent
        .process
        .server
        .registry
        .publish_agent_job(parent.child)
        .await
        .unwrap();
    await_calls(&parent.process.child_mock, 1).await;
    for _ in 0..4 {
        parent
            .process
            .server
            .process_session(&parent.sid)
            .await
            .unwrap();
    }
    assert_eq!(
        parent.mock.recorded_calls().len(),
        1,
        "late hints cannot revive the stopped parent"
    );
    parent.process.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn worker_completion_channel_keeps_checkpointed_wait_resident() {
    let fx = Fixture::new("unload-worker-fallback").await;
    let parent = waiting_parent(&fx, 240, true, true).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !parent
            .process
            .server
            .suspended_waits
            .lock()
            .await
            .contains_key(&parent.sid)
    );
    assert!(fx.sessions.lock().unwrap()[0].upgrade().is_some());
    assert_eq!(
        parent.process.server.semaphore.available_permits(),
        MAX_CONCURRENT_LLM_CALLS
    );
    parent
        .process
        .server
        .registry
        .publish_agent_job(parent.child)
        .await
        .unwrap();
    await_no_processing(&parent.process.server, &parent.sid).await;
    assert!(wait_result(&parent.mock.recorded_calls()[1]).contains("Succeeded"));
    parent.process.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unloaded_wait_reconciles_without_hints_and_matches_restart() {
    let mut outcomes = Vec::new();
    for restart in [false, true] {
        let fx = Fixture::new(if restart {
            "unload-match-restart"
        } else {
            "unload-no-hints"
        })
        .await;
        let parent = waiting_parent(&fx, 240, false, false).await;
        await_unloaded(&parent).await;
        assert_parent_dropped(&fx);
        await_pending_reconciliation(&parent.process.server).await;
        let resumed = if restart {
            parent.process.server.shutdown().await;
            let resumed = fx.start().await;
            await_resumed(&resumed, &parent.checkpoint.attempt_id).await;
            Some(resumed)
        } else {
            None
        };
        crate::session::jobs::reject_job(&parent.child.db, "child refused")
            .await
            .unwrap();
        let (server, mock) = match &resumed {
            Some(process) => (&process.server, &process.child_mock),
            None => (&parent.process.server, &parent.mock),
        };
        await_no_processing(server, &parent.sid).await;
        let calls = mock.recorded_calls();
        let continuation = calls.last().unwrap();
        let text =
            wait_result(continuation).replace(&parent.child.db.root_id().to_string(), "CHILD");
        outcomes.push(text);
        assert_eq!(fx.effects.load(Ordering::SeqCst), 1);
        assert_eq!(
            parent.mock.recorded_calls().len(),
            if restart { 1 } else { 2 }
        );
        assert_eq!(calls.len(), if restart { 1 } else { 2 });
        assert!(
            server
                .interrupted_turns(&parent.sid)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            checkpoints(&parent.db).await,
            [finished_checkpoint(parent.checkpoint)]
        );
        server.shutdown().await;
    }
    assert_eq!(
        outcomes[0], outcomes[1],
        "in-process and restart loaders observe the same result"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn child_completed_before_suspension_registration_is_not_lost() {
    let fx = Fixture::new("unload-already-ready").await;
    let process = fx.start().await;
    let registry = process.server.registry.clone();
    let (sid, db) = registry
        .create_session(Some("already-ready-parent"))
        .await
        .unwrap();
    registry
        .attach_agent_to_session(&sid.0, &fx.agent)
        .await
        .unwrap();
    let child = process
        .server
        .submit_agent_job(&sid.0, "default", "child task")
        .await
        .unwrap();
    let result = process
        .server
        .wait_job(&child, Duration::from_secs(30))
        .await
        .unwrap();
    assert!(matches!(result.state, JobState::Succeeded { .. }));
    let mock = Arc::new(MockBackend::new());
    mock.push_tool_calls([
        ("effect-call".into(), "effect".into(), "{}".into()),
        wait_call(&child, 240),
    ]);
    mock.push_text("parent finished");
    process.register_parent(&db, &mock).await;
    Session::new(sid.clone(), db.clone())
        .await
        .add_entry(SessionEntry {
            sender: "user".into(),
            content: "observe already completed child".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Directive,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    await_calls(&mock, 2).await;
    await_no_processing(&process.server, &sid.0).await;
    assert_parent_dropped(&fx);
    assert!(wait_result(&mock.recorded_calls()[1]).contains("Succeeded"));
    assert_eq!(fx.effects.load(Ordering::SeqCst), 1);
    assert_eq!(process.child_mock.recorded_calls().len(), 1);
    assert_eq!(job_count(&process.server).await, 1);
    process.server.shutdown().await;
}

/// Publishes a preprepared child from an earlier parent tool call, counting
/// the actual durable submission. A replay would publish a second time.
struct SubmitChild {
    registry: Arc<SessionRegistry>,
    prepared: Mutex<Option<crate::session::PreparedAgentJob>>,
    count: Arc<AtomicUsize>,
}
impl crate::tool::Tool for SubmitChild {
    fn descriptor(&self) -> crate::tool::ToolDescriptor {
        crate::tool::ToolDescriptor {
            name: "submit_child".into(),
            description: "counted child submission".into(),
            parameters: serde_json::json!({"type":"object", "properties":{}}),
        }
    }
    fn execute<'a>(
        &'a self,
        _: serde_json::Value,
        _: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<String, crate::tool::ToolError>> + Send + 'a>> {
        Box::pin(async move {
            self.count.fetch_add(1, Ordering::SeqCst);
            let child = self
                .prepared
                .lock()
                .await
                .take()
                .ok_or_else(|| "submission replayed".to_string())?;
            self.registry
                .publish_agent_job(child)
                .await
                .map_err(|e| e.to_string())?;
            Ok("submitted child".into())
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unloaded_job_parent_continues_one_branch_without_resubmitting_child() {
    let fx = Fixture::new("unload-job-lineage").await;
    let mock = Arc::new(MockBackend::new());
    let process = fx.start_with(mock.clone()).await;
    let registry = process.server.registry.clone();
    let (root, _) = registry.create_session(Some("root")).await.unwrap();
    registry
        .attach_agent_to_session(&root.0, &fx.agent)
        .await
        .unwrap();
    let parent = registry
        .prepare_agent_job(&root.0, "default", "orchestrate")
        .await
        .unwrap();
    let sid = parent.db.root_id().to_string();
    let db = parent.db.clone();
    let child = registry
        .prepare_agent_job(&sid, "default", "child task")
        .await
        .unwrap();
    let child_id = child.db.root_id().to_string();
    let child_db = child.db.clone();
    let submissions = Arc::new(AtomicUsize::new(0));
    process.server.tools.register(SubmitChild {
        registry: registry.clone(),
        prepared: Mutex::new(Some(child)),
        count: submissions.clone(),
    });
    mock.push_tool_calls([
        ("effect-call".into(), "effect".into(), "{}".into()),
        ("submit-call".into(), "submit_child".into(), "{}".into()),
        wait_call(&child_id, 240),
    ]);
    mock.push_text("child finished");
    mock.push_text("parent finished");
    let parent_gate = mock.block_next_call();
    let child_gate = mock.block_next_call();
    registry.publish_agent_job(parent).await.unwrap();
    parent_gate.wait_started().await;
    parent_gate.release();
    tokio::time::timeout(Duration::from_secs(30), child_gate.wait_started())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while !process
            .server
            .suspended_waits
            .lock()
            .await
            .contains_key(&sid)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_parent_dropped(&fx);
    assert_eq!(submissions.load(Ordering::SeqCst), 1);
    let checkpoint = checkpoints(&db).await.pop().unwrap();
    let waits = crate::session::jobs::job_waits(&db).await.unwrap();
    assert_eq!(
        waits.len(),
        1,
        "unloaded wait is still visible to the job monitor"
    );
    assert!(!waits[0].finished);
    child_gate.release();
    process
        .server
        .wait_job(&sid, Duration::from_secs(30))
        .await
        .unwrap();
    await_no_processing(&process.server, &sid).await;
    for _ in 0..4 {
        process.server.process_session(&sid).await.unwrap();
    }
    assert_eq!(submissions.load(Ordering::SeqCst), 1);
    assert_eq!(fx.effects.load(Ordering::SeqCst), 1);
    assert_eq!(mock.recorded_calls().len(), 3);
    assert_eq!(job_count(&process.server).await, 2);
    assert!(matches!(
        process.server.job_status(&child_id).await.unwrap().state,
        JobState::Succeeded { .. }
    ));
    let starts = crate::session::execution::ordered_starts(&db)
        .await
        .unwrap();
    assert_eq!(starts.len(), 2);
    assert_eq!(
        starts[1].start.attempt.attempt_id,
        starts[0].start.attempt.attempt_id
    );
    assert_eq!(starts[1].start.incarnation, starts[0].start.incarnation);
    let continuation = starts[1].start.continuation.as_ref().unwrap();
    assert_eq!(continuation.predecessor, starts[0].start.id);
    assert_eq!(continuation.checkpoint, checkpoint.key());
    assert!(crate::session::jobs::job_waits(&db).await.unwrap()[0].finished);
    assert!(
        crate::session::jobs::read_job_result(&child_db)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        tool_names(&mock.recorded_calls()[0]),
        tool_names(&mock.recorded_calls()[2])
    );
    process.server.shutdown().await;
}
