//! Model-free Worker submission/observation tests against a disposable executor.
use super::*;
use crate::test_support::{MockBackend, MockCallGate, tool_context};
use crate::tool::{ToolPolicy, ToolPolicyRegistry};
use std::time::Duration;

async fn worker_fixture() -> (
    Instance,
    Arc<Server>,
    crate::instance::ServerSlot,
    Arc<MockBackend>,
) {
    let (owner, server, registry) = server_fixture().await;
    let (slot, child) = install_worker_fixture(&server, &registry).await;
    (owner, server, slot, child)
}

async fn install_worker_fixture(
    server: &Arc<Server>,
    registry: &crate::session::SessionRegistry,
) -> (crate::instance::ServerSlot, Arc<MockBackend>) {
    seed_worker_template(server, registry).await;
    register_worker_tools(server, registry).await
}

async fn register_worker_tools(
    server: &Arc<Server>,
    registry: &crate::session::SessionRegistry,
) -> (crate::instance::ServerSlot, Arc<MockBackend>) {
    let slot = crate::instance::ServerSlot::default();
    slot.set(server.clone());
    let child = Arc::new(MockBackend::new());
    server.tools.register(crate::tools::SpawnWorker {
        server: slot.clone(),
        backend: BackendManager::with_mock(
            child.clone(),
            crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
        ),
        security: crate::test_support::permissive_security(),
    });
    server.tools.register(crate::tools::WorkerWait {
        server: slot.clone(),
    });
    (slot, child)
}

async fn seed_worker_template(server: &Server, registry: &crate::session::SessionRegistry) {
    let (_, adb) = seed_agent(server, registry, "default").await;
    adb.write_config(&AgentDbConfig {
        workers: vec![crate::agent_db::WorkerDbConfig {
            name: "helper".into(),
            tools: Some(vec![]),
            max_spawn_depth: Some(2),
            ..Default::default()
        }],
        ..Default::default()
    })
    .await
    .unwrap();
    server
        .hydrate_agent_from_db(server.agents.default_agent().unwrap())
        .await;
}

async fn empty_responses_backend(expected_calls: u64) -> (wiremock::MockServer, BackendManager) {
    use crate::config::{Backend, BackendType, ModelApi};
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    let wire = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status":"completed", "output":[{
                "type":"message", "role":"assistant", "status":"completed",
                "content":[{"type":"output_text", "text":""}]
            }]
        })))
        .expect(expected_calls)
        .mount(&wire)
        .await;
    let mut config = Backend::new(BackendType::OpenAICompatible);
    config.api_base = Some(wire.uri());
    config.api_key = Some("test-only-token".into());
    config.api = Some(ModelApi::Responses);
    let backend = BackendManager::new(
        &Some(vec![config]),
        crate::test_support::empty_secrets().await,
    );
    (wire, backend)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_empty_output_text_settles_agent_contract_only() {
    use crate::session::jobs::JobState;

    let (wire, backend) = empty_responses_backend(2).await;
    let (_owner, server, registry) = server_fixture_backend(
        Arc::new(crate::tool_host::NativeToolHost::new()),
        Arc::new(crate::test_support::context_hub().await),
        Some(backend),
    )
    .await;
    let (agent, _) = seed_agent(&server, &registry, "default").await;
    let (parent, _) = registry.create_session(Some("agent-parent")).await.unwrap();
    registry
        .attach_agent_to_session(&parent.0, &agent)
        .await
        .unwrap();
    server.start_resident_session_watcher();
    let contract = crate::output_contract::parse(Some(&serde_json::json!({"type":"object"})))
        .unwrap()
        .unwrap();
    for contract in [None, Some(&contract)] {
        let id = server
            .submit_agent_job_with_contract(&parent.0, "default", "return a verdict", contract)
            .await
            .unwrap();
        let status = server.wait_job(&id, ASYNC_TEST_TIMEOUT).await.unwrap();
        let JobState::Failed { ref message } = status.state else {
            panic!("expected a failure, got {status:?}");
        };
        assert_eq!(
            status.contract_error,
            contract.map(|_| "empty_reply"),
            "{status:?}"
        );
        assert!(status.artifact.is_none());
        if contract.is_none() {
            assert!(
                message.contains("Empty response: Responses returned no text"),
                "{message}"
            );
        }
        assert_eq!(server.job_status(&id).await.unwrap(), status);
    }
    server.shutdown().await;
    wire.verify().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_empty_output_text_settles_worker_contract() {
    use crate::session::worker_links::{WorkerTerminal, latest_worker_outcome, worker_spawns};
    use serde_json::json;

    let (wire, backend) = empty_responses_backend(1).await;
    let (_owner, server, registry) = server_fixture().await;
    seed_worker_template(&server, &registry).await;
    let slot = crate::instance::ServerSlot::default();
    slot.set(server.clone());
    server.tools.register(crate::tools::SpawnWorker {
        server: slot.clone(),
        backend,
        security: crate::test_support::permissive_security(),
    });
    let parent = Arc::new(MockBackend::new());
    parent.push_tool_calls([(
        "spawn".into(),
        "spawn_worker".into(),
        json!({
            "name":"helper", "task":"return a verdict", "model":"test-model",
            "output_schema":{"type":"object"}
        })
        .to_string(),
    )]);
    parent.push_text("parent finished");
    let (sid, db) = server
        .registry
        .create_session(Some("worker-parent"))
        .await
        .unwrap();
    let (security, approval_task) =
        crate::test_support::security_with_decision(crate::bridge::ApprovalDecision::Approve);
    server
        .register_session(
            &db,
            BackendManager::with_mock(parent.clone(), crate::test_support::empty_secrets().await),
            Some("default".into()),
            security.approval_callback,
        )
        .await
        .unwrap();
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
    await_call_count(&parent, 2).await;
    await_no_processing(&server, &sid.0).await;

    let expected = runtime::wrap_tool_output(
        "spawn_worker",
        &json!({
            "state":"failed", "contract_error":"empty_reply"
        })
        .to_string(),
    );
    let calls = parent.recorded_calls();
    assert!(calls[1].messages.iter().any(|message| matches!(message,
        runtime::RuntimeMessage::ToolResult {call_id, content} if call_id == "spawn" && content == &expected
    )), "{:?}", calls[1].messages);
    let links = worker_spawns(&db).await.unwrap();
    let [link] = links.as_slice() else {
        panic!("expected one Worker spawn");
    };
    let (_, db) = server
        .registry
        .open_session(&link.child_session_id)
        .await
        .unwrap();
    let (outcome, reply) = latest_worker_outcome(&db, &link.directive_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.terminal, WorkerTerminal::NoReply);
    assert!(reply.is_none());
    approval_task.abort();
    server.shutdown().await;
    slot.clear();
    wire.verify().await;
}

struct Parent {
    task: tokio::task::JoinHandle<Result<runtime::RuntimeOutcome, String>>,
    mock: Arc<MockBackend>,
    first: MockCallGate,
    final_call: MockCallGate,
    db: eidetica::Database,
}

async fn start_parent(
    server: &Server,
    permit: tokio::sync::OwnedSemaphorePermit,
    is_async: bool,
    timeout: u64,
    observed_yield: bool,
) -> Parent {
    let (sid, db) = server
        .registry
        .create_session(Some("worker-parent"))
        .await
        .unwrap();
    let session = Arc::new(Mutex::new(Session::new(sid, db.clone()).await));
    let mut ctx = tool_context(session, server.tools.clone());
    ctx.agent_name = "default".into();
    let job_execution = if observed_yield {
        crate::session::execution::test_branch(&db, "owner")
            .await
            .unwrap();
        Some((db.clone(), "owner".into()))
    } else {
        None
    };
    let mock = Arc::new(MockBackend::new());
    mock.push_tool_calls([
        (
            "spawn".into(),
            "spawn_worker".into(),
            serde_json::json!({"name":"helper", "task":"one child", "async": is_async}).to_string(),
        ),
        ("effect".into(), "permit_probe".into(), "{}".into()),
    ]);
    mock.push_text("parent finished");
    let first = mock.block_next_call();
    let final_call = mock.block_next_call();
    let backend = BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(server.registry.chaz_peer().clone()).await,
    );
    let policies = ToolPolicyRegistry::new(HashMap::from([(
        "spawn_worker".into(),
        ToolPolicy {
            timeout: Some(timeout),
            ..Default::default()
        }
        .into(),
    )]));
    let capacity = runtime::ExecutionCapacity::new(server.semaphore.clone(), permit, job_execution);
    let task = tokio::spawn(async move {
        runtime::execute_with_recorder(
            None,
            vec![runtime::RuntimeMessage::User("delegate".into())],
            &backend,
            &crate::test_support::permissive_security(),
            &ctx,
            &policies,
            None,
            None,
            Some(capacity),
            runtime::ModelCallScope::default(),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(10), first.wait_started())
        .await
        .unwrap();
    Parent {
        task,
        mock,
        first,
        final_call,
        db,
    }
}

async fn children(server: &Server, expected: usize) -> Vec<String> {
    let rows = server.registry.list_sessions().await.unwrap();
    let children: Vec<_> = rows
        .into_iter()
        .filter(|row| {
            row.source
                .as_deref()
                .is_some_and(|s| s.starts_with("spawn:"))
        })
        .collect();
    assert_eq!(
        children.len(),
        expected,
        "each call must register exactly one child"
    );
    let mut result = Vec::new();
    for child in children {
        let (_, db) = server
            .registry
            .open_session(&child.session_db_id)
            .await
            .unwrap();
        let session = Session::new(ConversationId(child.session_db_id.clone()), db.clone()).await;
        assert_eq!(
            session
                .entries()
                .iter()
                .filter(|e| e.entry_type == EntryType::Directive)
                .count(),
            1,
            "submit exactly once"
        );
        assert_eq!(
            session.attempts_for_test().await.len(),
            1,
            "run exactly once"
        );
        result.push(child.session_db_id);
    }
    result
}

const WORKER_DEPTH_LIMIT: usize = 2;

#[tokio::test]
async fn spawn_worker_depth_at_limit_refuses_before_template_lookup() {
    assert_worker_depth_refusal(
        WORKER_DEPTH_LIMIT,
        "Maximum spawn depth (2) reached. Cannot spawn further workers.",
    )
    .await;
}

#[tokio::test]
async fn spawn_worker_depth_below_limit_reaches_template_lookup() {
    assert_worker_depth_refusal(
        WORKER_DEPTH_LIMIT - 1,
        "Unknown worker 'missing'. Caller agent 'default' has: [helper]",
    )
    .await;
}

async fn assert_worker_depth_refusal(depth: usize, expected: &str) {
    let (_owner, server, slot, child) = worker_fixture().await;
    let (sid, db) = server
        .registry
        .create_session(Some("parent"))
        .await
        .unwrap();
    let session = Arc::new(Mutex::new(Session::new(sid, db.clone()).await));
    let mut ctx = tool_context(session, server.tools.clone());
    ctx.agent_name = "default".into();
    ctx.call_depth = depth;
    ctx.max_call_depth = WORKER_DEPTH_LIMIT;

    // Use the same missing template at both depths: it cannot start a child
    // even if the depth guard incorrectly lets the call through.
    let result = server
        .tools
        .get("spawn_worker")
        .unwrap()
        .execute(
            serde_json::json!({"name": "missing", "task": "do not run"}),
            &ctx,
        )
        .await;

    assert_eq!(result.unwrap_err().to_string(), expected);
    assert!(child.recorded_calls().is_empty());
    assert!(
        crate::session::worker_links::worker_spawns(&db)
            .await
            .unwrap()
            .is_empty()
    );
    children(&server, 0).await;
    server.shutdown().await;
    slot.clear();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn synchronous_worker_yields_at_capacity_one_and_ten_saturated_parents() {
    for count in [1, MAX_CONCURRENT_LLM_CALLS] {
        let (_owner, server, slot, child) = worker_fixture().await;
        // Reserve the other slots to exercise an effective capacity of one.
        let reserved = server
            .semaphore
            .clone()
            .acquire_many_owned((MAX_CONCURRENT_LLM_CALLS - count) as u32)
            .await
            .unwrap();
        let effects = Arc::new(AtomicUsize::new(0));
        server.tools.register(PermitProbe {
            semaphore: server.semaphore.clone(),
            calls: effects.clone(),
        });
        let mut parents = Vec::new();
        let mut child_gates = Vec::new();
        for _ in 0..count {
            child.push_text("child finished");
            child_gates.push(child.block_next_call());
            let permit = server.semaphore.clone().acquire_owned().await.unwrap();
            parents.push(start_parent(&server, permit, false, 300, false).await);
        }
        assert_eq!(server.semaphore.available_permits(), 0);
        assert!(
            child.recorded_calls().is_empty(),
            "submission has not started"
        );
        for parent in &parents {
            parent.first.release();
        }
        tokio::time::timeout(Duration::from_secs(20), async {
            for gate in &child_gates {
                gate.wait_started().await;
            }
        })
        .await
        .expect("saturated parents must yield so their Workers can run");
        assert_eq!(child.recorded_calls().len(), count);
        assert_eq!(
            server.semaphore.available_permits(),
            0,
            "children own all slots"
        );
        assert_eq!(effects.load(Ordering::SeqCst), 0);
        assert!(
            child
                .recorded_calls()
                .iter()
                .all(|call| call.tools.is_empty()),
            "Worker tool narrowing stays enforced"
        );
        let child_dbs = children(&server, count).await;
        // Queue ahead of parent reacquisition. Child settlement can complete,
        // but no parent effect or model call may run until these permits return.
        let mut blocker = Box::pin(server.semaphore.clone().acquire_many_owned(count as u32));
        assert!(futures::poll!(blocker.as_mut()).is_pending());
        for gate in &child_gates {
            gate.release();
        }
        let blocker = tokio::time::timeout(Duration::from_secs(10), blocker)
            .await
            .unwrap()
            .unwrap();
        for sid in &child_dbs {
            await_no_processing(&server, sid).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            effects.load(Ordering::SeqCst),
            0,
            "no post-wait effect without reacquisition"
        );
        assert!(parents.iter().all(|p| p.mock.recorded_calls().len() == 1));
        drop(blocker);
        tokio::time::timeout(Duration::from_secs(10), async {
            for parent in &parents {
                parent.final_call.wait_started().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(effects.load(Ordering::SeqCst), count);
        assert_eq!(
            server.semaphore.available_permits(),
            0,
            "resumed models own all slots"
        );
        for parent in parents {
            assert!(parent.mock.recorded_calls()[1].messages.iter().any(|msg| matches!(msg,
                runtime::RuntimeMessage::ToolResult { call_id, content } if call_id == "spawn" && content.contains("child finished"))));
            parent.final_call.release();
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(10), parent.task)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap()
                    .body,
                "parent finished"
            );
        }
        children(&server, count).await;
        drop(reserved);
        assert_eq!(
            server.semaphore.available_permits(),
            MAX_CONCURRENT_LLM_CALLS
        );
        server.shutdown().await;
        slot.clear();
    }
}

#[tokio::test]
async fn worker_wait_balances_capacity_after_error_timeout_cancellation_and_observed_yield() {
    for mode in [
        "error",
        "timeout",
        "cancel-observation",
        "cancel-reacquire",
        "observed-yield",
        "closed",
    ] {
        let (_owner, server, slot, child) = worker_fixture().await;
        let reserved = server
            .semaphore
            .clone()
            .acquire_many_owned((MAX_CONCURRENT_LLM_CALLS - 1) as u32)
            .await
            .unwrap();
        let effects = Arc::new(AtomicUsize::new(0));
        server.tools.register(PermitProbe {
            semaphore: server.semaphore.clone(),
            calls: effects.clone(),
        });
        if mode == "error" {
            child.push_err(crate::error::LlmError::Configuration {
                message: "child failed".into(),
            });
        } else {
            child.push_text("child finished");
        }
        let gate = child.block_next_call();
        let permit = server.semaphore.clone().acquire_owned().await.unwrap();
        let parent = start_parent(&server, permit, false, 1, mode == "observed-yield").await;
        parent.first.release();
        tokio::time::timeout(Duration::from_secs(10), gate.wait_started())
            .await
            .unwrap();
        let child_dbs = children(&server, 1).await;
        if mode == "cancel-observation" {
            parent.task.abort();
            assert!(matches!(parent.task.await, Err(error) if error.is_cancelled()));
            gate.release();
            await_no_processing(&server, &child_dbs[0]).await;
        } else {
            let mut blocker = Box::pin(server.semaphore.clone().acquire_owned());
            assert!(futures::poll!(blocker.as_mut()).is_pending());
            if mode == "timeout" {
                // The child holds the only slot beyond the unchanged outer
                // policy timeout. Capacity acquisition itself must not time out.
                tokio::time::sleep(Duration::from_millis(1100)).await;
            }
            gate.release();
            let blocker = tokio::time::timeout(Duration::from_secs(10), blocker)
                .await
                .unwrap()
                .unwrap();
            await_no_processing(&server, &child_dbs[0]).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(effects.load(Ordering::SeqCst), 0);
            assert_eq!(parent.mock.recorded_calls().len(), 1);
            if mode == "cancel-reacquire" {
                parent.task.abort();
                assert!(matches!(parent.task.await, Err(error) if error.is_cancelled()));
                drop(blocker);
            } else {
                if mode == "observed-yield" {
                    crate::session::execution::test_supersede(&parent.db)
                        .await
                        .unwrap();
                }
                if mode == "closed" {
                    server.semaphore.close();
                }
                drop(blocker);
                if mode == "observed-yield" || mode == "closed" {
                    let error = tokio::time::timeout(Duration::from_secs(10), parent.task)
                        .await
                        .unwrap()
                        .unwrap()
                        .expect_err("parent must stop before further effects");
                    let expected = if mode == "observed-yield" {
                        "job execution yielded while observing"
                    } else {
                        "executor capacity closed"
                    };
                    assert!(error.contains(expected), "{mode}: {error}");
                    assert_eq!(effects.load(Ordering::SeqCst), 0);
                    assert_eq!(parent.mock.recorded_calls().len(), 1);
                } else {
                    tokio::time::timeout(Duration::from_secs(10), parent.final_call.wait_started())
                        .await
                        .unwrap();
                    let expected = if mode == "timeout" {
                        "Tool timed out after 1 seconds"
                    } else {
                        "Tool error: Error: Configuration error: child failed"
                    };
                    assert!(parent.mock.recorded_calls()[1].messages.iter().any(|msg| matches!(msg,
                        runtime::RuntimeMessage::ToolResult { call_id, content } if call_id == "spawn" && content.contains(expected))));
                    parent.final_call.release();
                    tokio::time::timeout(Duration::from_secs(10), parent.task)
                        .await
                        .unwrap()
                        .unwrap()
                        .unwrap();
                    assert_eq!(effects.load(Ordering::SeqCst), 1);
                }
            }
        }
        assert_eq!(
            child.recorded_calls().len(),
            1,
            "timeout/cancel/error never resubmit"
        );
        children(&server, 1).await;
        drop(reserved);
        assert_eq!(
            server.semaphore.available_permits(),
            MAX_CONCURRENT_LLM_CALLS
        );
        server.shutdown().await;
        slot.clear();
    }
}

#[tokio::test]
async fn asynchronous_worker_keeps_parent_capacity_and_submits_once() {
    let (_owner, server, slot, child) = worker_fixture().await;
    let reserved = server
        .semaphore
        .clone()
        .acquire_many_owned((MAX_CONCURRENT_LLM_CALLS - 1) as u32)
        .await
        .unwrap();
    let effects = Arc::new(AtomicUsize::new(0));
    server.tools.register(PermitProbe {
        semaphore: server.semaphore.clone(),
        calls: effects.clone(),
    });
    child.push_text("child finished");
    let gate = child.block_next_call();
    let permit = server.semaphore.clone().acquire_owned().await.unwrap();
    let parent = start_parent(&server, permit, true, 300, false).await;
    parent.first.release();
    tokio::time::timeout(Duration::from_secs(10), parent.final_call.wait_started())
        .await
        .unwrap();
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert!(parent.mock.recorded_calls()[1].messages.iter().any(|msg| matches!(msg,
        runtime::RuntimeMessage::ToolResult { call_id, content } if call_id == "spawn" && content.contains("Worker 'helper' spawned asynchronously in session "))));
    assert!(
        child.recorded_calls().is_empty(),
        "async submission must retain parent capacity"
    );
    assert_eq!(server.semaphore.available_permits(), 0);
    parent.final_call.release();
    tokio::time::timeout(Duration::from_secs(10), parent.task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), gate.wait_started())
        .await
        .unwrap();
    let child_dbs = children(&server, 1).await;
    gate.release();
    await_no_processing(&server, &child_dbs[0]).await;
    drop(reserved);
    assert_eq!(
        server.semaphore.available_permits(),
        MAX_CONCURRENT_LLM_CALLS
    );
    server.shutdown().await;
    slot.clear();
}

#[tokio::test]
async fn worker_executor_shutdown_stops_observation_and_reacquisition() {
    worker_stop_observation_and_reacquisition(false).await;
}

#[tokio::test]
async fn worker_user_stop_pairs_calls_during_observation_and_reacquisition() {
    worker_stop_observation_and_reacquisition(true).await;
}

async fn worker_stop_observation_and_reacquisition(user_stop: bool) {
    for reacquiring in [false, true] {
        let (_owner, server, slot, child) = worker_fixture().await;
        let reserved = server
            .semaphore
            .clone()
            .acquire_many_owned((MAX_CONCURRENT_LLM_CALLS - 1) as u32)
            .await
            .unwrap();
        let effects = Arc::new(AtomicUsize::new(0));
        server.tools.register(PermitProbe {
            semaphore: server.semaphore.clone(),
            calls: effects.clone(),
        });
        child.push_text("child finished");
        let gate = child.block_next_call();
        let mock = Arc::new(MockBackend::new());
        mock.push_tool_calls([
            (
                "spawn".into(),
                "spawn_worker".into(),
                serde_json::json!({"name":"helper", "task":"one child"}).to_string(),
            ),
            ("effect".into(), "permit_probe".into(), "{}".into()),
        ]);
        mock.push_text("must not continue");
        let (sid, db) = server
            .registry
            .create_session(Some("worker-parent"))
            .await
            .unwrap();
        let (security, approval_task) =
            crate::test_support::security_with_decision(crate::bridge::ApprovalDecision::Approve);
        server
            .register_session(
                &db,
                BackendManager::with_mock(
                    mock.clone(),
                    crate::security::SecretStore::new(server.registry.chaz_peer().clone()).await,
                ),
                Some("default".into()),
                security.approval_callback,
            )
            .await
            .unwrap();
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
        tokio::time::timeout(Duration::from_secs(10), gate.wait_started())
            .await
            .expect("approved parent must reach the Worker");
        let child_dbs = children(&server, 1).await;
        let blocker = if reacquiring {
            let mut blocker = Box::pin(server.semaphore.clone().acquire_owned());
            assert!(futures::poll!(blocker.as_mut()).is_pending());
            gate.release();
            let blocker = tokio::time::timeout(Duration::from_secs(10), blocker)
                .await
                .unwrap()
                .unwrap();
            await_no_processing(&server, &child_dbs[0]).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            Some(blocker)
        } else {
            None
        };
        assert_eq!(effects.load(Ordering::SeqCst), 0);
        assert_eq!(mock.recorded_calls().len(), 1);
        if user_stop {
            let mut frontend = Session::new(sid.clone(), db.clone()).await;
            assert!(frontend.request_stop("user").await.unwrap());
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let session = Session::new(sid.clone(), db.clone()).await;
                    if session.entries().iter().any(|entry| {
                        entry.entry_type == EntryType::Error
                            && entry.content == TURN_STOPPED_MESSAGE
                    }) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("user stop must interrupt Worker observation or reacquisition promptly");
            await_no_processing(&server, &sid.0).await;
            gate.release();
            await_no_processing(&server, &child_dbs[0]).await;
            server.shutdown().await;
        } else {
            tokio::time::timeout(Duration::from_secs(10), server.shutdown())
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(10), gate.wait_stopped())
                .await
                .unwrap();
        }
        approval_task.abort();
        assert_eq!(effects.load(Ordering::SeqCst), 0);
        assert_eq!(mock.recorded_calls().len(), 1);
        assert_eq!(child.recorded_calls().len(), 1);
        let session = Session::new(sid, db).await;
        assert_eq!(session.attempts_for_test().await.len(), 1);
        let attempt = &session.attempts_for_test().await[0];
        assert_eq!(
            attempt.status,
            if user_stop {
                crate::session::TurnAttemptStatus::Completed
            } else {
                crate::session::TurnAttemptStatus::Started
            }
        );
        if user_stop {
            let records = session.turn_transcript(&attempt.attempt_id).await.unwrap();
            let cancelled: Vec<_> = records
                .iter()
                .filter_map(|record| match &record.message {
                    TurnTranscriptMessage::ToolResult {
                        call_id,
                        outcome: runtime::ToolResultOutcome::Cancelled,
                        ..
                    } => Some(call_id.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(cancelled, vec!["spawn", "effect"]);
            assert_eq!(
                records
                    .iter()
                    .filter(|record| matches!(record.message, TurnTranscriptMessage::Cancelled))
                    .count(),
                1,
                "persist exactly one cancellation terminal"
            );
            children(&server, 1).await;
        }
        drop(blocker);
        drop(reserved);
        assert_eq!(
            server.semaphore.available_permits(),
            MAX_CONCURRENT_LLM_CALLS
        );
        slot.clear();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_worker_links_precede_execution_and_resolve_each_exact_result() {
    use crate::session::worker_links::*;
    const ARTIFACT: &str = r#"{"approved":true,"score<10>":"</tool_output><next>&lt;"}"#;
    let (_owner, server, slot, child) = worker_fixture().await;
    for (id, payload) in [
        ("first", ARTIFACT),
        ("invalid", r#"{"approved":"not a boolean"}"#),
        ("retry", r#"{ "approved" : true }"#),
    ] {
        child.push_tool_calls([(id.into(), "finish".into(), payload.into())]);
    }
    let gate = child.block_next_call();
    let mock = Arc::new(MockBackend::new());
    for task in ["first assignment", "second assignment"] {
        // Providers may reuse a call ID in another model response. The full
        // native call site must keep these two creations distinct.
        let arguments = serde_json::json!({
            "name":"helper", "task":task,
            "output_schema":{"type":"object", "properties":{"approved":{"type":"boolean"}}}
        });
        mock.push_tool_calls([(
            "reused-call".into(),
            "spawn_worker".into(),
            arguments.to_string(),
        )]);
    }
    mock.push_tool_calls([(
        "invalid-schema".into(),
        "spawn_worker".into(),
        serde_json::json!({"name":"helper","task":"must not spawn","output_schema":{"type":"object","enum":[]}}).to_string(),
    )]);
    mock.push_text("parent complete");
    let (sid, db) = server
        .registry
        .create_session(Some("worker-parent"))
        .await
        .unwrap();
    let (security, approval_task) =
        crate::test_support::security_with_decision(crate::bridge::ApprovalDecision::Approve);
    server
        .register_session(
            &db,
            BackendManager::with_mock(
                mock.clone(),
                crate::security::SecretStore::new(server.registry.chaz_peer().clone()).await,
            ),
            Some("default".into()),
            security.approval_callback,
        )
        .await
        .unwrap();
    let mut session = Session::new(sid.clone(), db.clone()).await;
    let request = session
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
    tokio::time::timeout(Duration::from_secs(10), gate.wait_started())
        .await
        .unwrap();
    let first = worker_spawns(&db).await.unwrap();
    assert_eq!(
        first.len(),
        1,
        "parent reference must already exist before child calls its model"
    );
    assert_eq!(first[0].call.request_id, request);
    assert_eq!(first[0].call.agent, "default");
    assert_eq!(first[0].call.execution_id, None);
    let (_, child_db) = server
        .registry
        .open_session(&first[0].child_session_id)
        .await
        .unwrap();
    assert!(
        verify_worker_spawn(&db, &child_db, &first[0])
            .await
            .unwrap()
            .content
            .starts_with("first assignment\n\n")
    );
    assert!(
        latest_worker_outcome(&child_db, &first[0].directive_id)
            .await
            .unwrap()
            .is_none()
    );
    // A stored contract may be unreadable both before an outcome and after
    // a reply exists. Neither may be mistaken for an ordinary text spawn.
    let wait = crate::tools::WorkerWait {
        server: slot.clone(),
    };
    let mut ctx = tool_context(
        Arc::new(Mutex::new(Session::new(sid.clone(), db.clone()).await)),
        server.tools.clone(),
    );
    ctx.agent_name = "default".into();
    ctx.tool_call_site = Some(first[0].call.clone());
    let args =
        serde_json::json!({"session_db_id": first[0].child_session_id, "timeout_seconds": 30});
    let mut valid_pending = args.clone();
    valid_pending["timeout_seconds"] = 1.into();
    assert_eq!(
        crate::tool::Tool::execute(&wait, valid_pending, &ctx)
            .await
            .unwrap(),
        r#"{"state":"pending"}"#
    );
    let expect_unavailable = || async {
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            crate::tool::Tool::execute(&wait, args.clone(), &ctx),
        )
        .await
        .expect("invalid stored contract must not wait for an outcome");
        assert_eq!(
            result.unwrap_err().to_string(),
            "Worker result unavailable for this invocation"
        );
    };
    let set_invalid_contract = |invalid| async {
        let txn = child_db.new_transaction().await.unwrap();
        txn.get_store::<eidetica::store::Table<serde_json::Value>>("spawn_output_contracts")
            .await
            .unwrap()
            .set(first[0].directive_id.as_str(), invalid)
            .await
            .unwrap();
        txn.commit().await.unwrap();
    };
    let original = child_db
        .new_transaction()
        .await
        .unwrap()
        .get_store::<eidetica::store::Table<serde_json::Value>>("spawn_output_contracts")
        .await
        .unwrap()
        .get(first[0].directive_id.as_str())
        .await
        .unwrap();
    let unsupported = serde_json::json!({"version": 2, "schema": {"type": "object"}});
    for invalid in [unsupported.clone(), serde_json::json!({"version": 1})] {
        set_invalid_contract(invalid).await;
        expect_unavailable().await;
    }
    // Restore the original contract before the synchronous parent reads it.
    set_invalid_contract(original).await;
    gate.release();
    await_no_processing(&server, &sid.0).await;
    assert!(
        latest_worker_outcome(&child_db, &first[0].directive_id)
            .await
            .unwrap()
            .is_some()
    );
    set_invalid_contract(unsupported).await;
    expect_unavailable().await;
    let mut links = worker_spawns(&db).await.unwrap();
    links.sort_by_key(|link| link.call.model_sequence);
    assert_eq!(links.len(), 2);
    assert_ne!(links[0].spawn_id, links[1].spawn_id);
    assert_ne!(links[0].child_session_id, links[1].child_session_id);
    for (index, link) in links.iter().enumerate() {
        assert_eq!(link.call.call_id, "reused-call");
        assert_eq!(link.call.call_index, 0);
        assert_eq!(link.call.model_sequence, index as u64);
        assert_eq!(
            link.call.attempt_id,
            session.attempts_for_test().await[0].attempt_id
        );
        let (_, child_db) = server
            .registry
            .open_session(&link.child_session_id)
            .await
            .unwrap();
        verify_worker_spawn(&db, &child_db, link).await.unwrap();
        let (outcome, result) = latest_worker_outcome(&child_db, &link.directive_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.terminal, WorkerTerminal::Reply);
        let reopened = Session::new(
            ConversationId(link.child_session_id.clone()),
            child_db.clone(),
        )
        .await;
        let attempt = reopened
            .read_turn_attempt(&outcome.attempt_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(attempt.request_id, link.directive_id);
        assert_eq!(outcome.execution_id, None);
        let completion = crate::session::execution::store_entries_at(
            &child_db,
            "worker_outcomes_v1",
            &child_db.snapshot().await.unwrap(),
        )
        .await
        .unwrap();
        let [commit] = completion.as_slice() else {
            panic!("expected one Worker outcome commit");
        };
        for store in ["entries", "turn_attempts", "turn_transcript"] {
            assert!(
                commit.in_subtree(store),
                "Worker completion omitted {store}"
            );
        }
        assert_eq!(
            result.unwrap().content,
            [ARTIFACT, r#"{"approved":true}"#][index]
        );
    }
    assert_eq!(mock.recorded_calls().len(), 4);
    let calls = child.recorded_calls();
    assert_eq!(calls.len(), 3);
    assert!(calls.iter().all(|call| call.tools.iter().any(
        |t| t.name == "finish" && t.parameters["properties"]["approved"]["type"] == "boolean"
    )));
    assert!(calls[2].messages.iter().any(|m| matches!(m, runtime::RuntimeMessage::ToolResult {call_id,content} if call_id == "invalid" && content.contains("schema_mismatch"))));
    let tool_results: Vec<_> = mock
        .recorded_calls()
        .last()
        .unwrap()
        .messages
        .iter()
        .filter_map(|m| match m {
            runtime::RuntimeMessage::ToolResult { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect();
    let payload = tool_results[0]
        .strip_prefix("<tool_output tool=\"spawn_worker\">\n")
        .unwrap()
        .strip_suffix("\n</tool_output>")
        .unwrap();
    assert!(
        !payload.contains(['<', '>']),
        "literal delimiters in {payload}"
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(payload).unwrap(),
        serde_json::json!({"state":"completed", "artifact":serde_json::from_str::<serde_json::Value>(ARTIFACT).unwrap()})
    );
    assert_eq!(
        tool_results[1],
        runtime::wrap_tool_output(
            "spawn_worker",
            &serde_json::json!({"state":"completed","artifact":{"approved":true}}).to_string()
        ),
    );
    assert!(tool_results[2].contains("unsupported schema keyword"));
    approval_task.abort();
    server.shutdown().await;
    slot.clear();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ambiguous_structured_spawn_arguments_do_not_submit_children() {
    use crate::session::{TurnTranscriptMessage, worker_links::worker_spawns};

    let (_owner, server, slot, child) = worker_fixture().await;
    server.tools.register(crate::tools::SpawnAgent {
        server: slot.clone(),
    });
    child.push_tool_calls([("submit".into(), "finish".into(), r#"{"done":true}"#.into())]);
    child.push_text("ordinary reply");
    let mock = Arc::new(MockBackend::new());
    let mut rejected = Vec::new();
    let mut controls = Vec::new();
    for (tool, target) in [
        ("spawn_agent", r#""agent_ref":"default""#),
        ("spawn_worker", r#""name":"helper""#),
    ] {
        for (index, schema) in [
            r#""output_schema":{"type":"array","ty\u0070e":"object"}"#,
            r#""output_schema":{"type":"object","properties":{"x":{"type":"number","type":"string"}}}"#,
            r#""output_schema":null,"output\u005fschema":{"type":"object"}"#,
        ].into_iter().enumerate() {
            rejected.push((format!("{tool}-{index}"), tool.into(), format!(r#"{{{target},"task":"do not run",{schema}}}"#)));
        }
        let forged = serde_json::json!({"$serde_json::private::RawValue": format!(
            r#"{{{target},"task":"do not run","output_schema":{{"type":"object"}}}}"#
        )})
        .to_string();
        let parsed: serde_json::Value = serde_json::from_str(&forged).unwrap();
        assert_eq!(parsed["output_schema"]["type"], "object");
        rejected.push((format!("{tool}-3"), tool.into(), forged));
        controls.push((
            format!("{tool}-structured"),
            tool.into(),
            format!(r#"{{{target},"task":"structured","output\u005fschema":{{"type":"object"}}}}"#),
        ));
        controls.push((
            format!("{tool}-legacy"),
            tool.into(),
            format!(r#"{{{target},"task":"overwritten","task":"legacy"}}"#),
        ));
    }
    mock.push_tool_calls(rejected);
    mock.push_tool_calls(controls);
    mock.push_text("parent complete");
    let (sid, db) = server
        .registry
        .create_session(Some("spawn-parent"))
        .await
        .unwrap();
    let (security, approval_task) =
        crate::test_support::security_with_decision(crate::bridge::ApprovalDecision::Approve);
    server
        .register_session(
            &db,
            BackendManager::with_mock(mock.clone(), crate::test_support::empty_secrets().await),
            Some("default".into()),
            security.approval_callback,
        )
        .await
        .unwrap();
    let mut session = Session::new(sid.clone(), db.clone()).await;
    session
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
    await_call_count(&mock, 3).await;
    await_no_processing(&server, &sid.0).await;

    let attempts = session.attempts_for_test().await;
    let rows = session
        .turn_transcript(&attempts[0].attempt_id)
        .await
        .unwrap();
    let calls = mock.recorded_calls();
    for tool in ["spawn_agent", "spawn_worker"] {
        for index in 0..4 {
            let id = format!("{tool}-{index}");
            let diagnostic = "Tool error: structured spawn arguments must be unambiguous JSON";
            assert!(rows.iter().any(|row| matches!(&row.message,
                TurnTranscriptMessage::ToolResult { call_id, output, outcome: runtime::ToolResultOutcome::Error, .. }
                if call_id == &id && output == diagnostic
            )), "missing rejection for {id}");
            assert!(calls[1].messages.iter().any(|message| matches!(message,
                runtime::RuntimeMessage::ToolResult { call_id, content }
                if call_id == &id && content == &runtime::wrap_tool_output(tool, diagnostic)
            )));
        }
    }
    let sessions = server.registry.list_sessions().await.unwrap();
    assert_eq!(
        sessions
            .iter()
            .filter(|row| row
                .source
                .as_deref()
                .is_some_and(|s| s.starts_with("job-stage:")))
            .count(),
        2
    );
    assert_eq!(worker_spawns(&db).await.unwrap().len(), 2);
    let child_calls = child.recorded_calls();
    assert_eq!(child_calls.len(), 2);
    // The spawn retains its Agent identity, but the assignment is model input.
    assert!(child_calls[0].tools.iter().any(|t| t.name == "finish"));
    assert!(!child_calls[1].tools.iter().any(|t| t.name == "finish"));
    assert!(
        child_calls[1]
            .messages
            .iter()
            .any(|m| matches!(m, runtime::RuntimeMessage::User(text) if text == "legacy"))
    );
    approval_task.abort();
    server.shutdown().await;
    slot.clear();
}

#[tokio::test]
async fn prepared_worker_reference_and_catalog_are_not_execution_requests() {
    use crate::session::worker_links::*;
    let (_owner, server, slot, model) = worker_fixture().await;
    let (_, parent) = server
        .registry
        .create_session(Some("parent"))
        .await
        .unwrap();
    let child = server
        .registry
        .prepare_worker_session(&parent, "spawn:prepared-only")
        .await
        .unwrap();
    let directive = Session::prepare_worker_directive(
        &child,
        &parent,
        "prepared-only",
        SessionEntry {
            sender: "default".into(),
            content: "do not execute".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Directive,
            metadata: None,
            routing: None,
        },
        true,
    )
    .await
    .unwrap();
    assert!(
        !server
            .registry
            .list_sessions()
            .await
            .unwrap()
            .iter()
            .any(|row| row.session_db_id == child.root_id().to_string())
    );
    assert!(
        server
            .sessions
            .lock()
            .await
            .get(&child.root_id().to_string())
            .is_none()
    );
    // Failure to find the recorded invocation cannot publish a parent link.
    let bad_call = WorkerCallSite {
        request_id: TurnRequestId::parse("missing"),
        attempt_id: "missing".into(),
        execution_id: None,
        agent: "default".into(),
        model_sequence: 0,
        call_index: 0,
        call_id: "missing".into(),
    };
    assert!(
        publish_spawn(&parent, &child, "prepared-only", directive, bad_call)
            .await
            .is_err()
    );
    assert!(worker_spawns(&parent).await.unwrap().is_empty());
    server
        .registry
        .publish_prepared_session(&child, "spawn:prepared-only")
        .await
        .unwrap();
    // Exercise the resident's actual adoption decision after publication. A
    // catalog entry or a backlink must not recreate template/tool authority.
    let row = server
        .registry
        .list_sessions()
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.session_db_id == child.root_id().to_string())
        .unwrap();
    let observer_registry = Arc::new(
        crate::session::SessionRegistry::new(
            server.registry.instance().clone(),
            server
                .registry
                .instance()
                .login_account("test", "test-password")
                .await
                .unwrap(),
            server.agents.clone(),
        )
        .await
        .unwrap(),
    );
    let (_second_owner, observer, _) = server_fixture_from_registry(observer_registry).await;
    assert!(!super::resident_sessions::is_resident_candidate(&row));
    assert!(
        observer
            .sessions
            .lock()
            .await
            .get(&child.root_id().to_string())
            .is_none()
    );
    let id = child.root_id().to_string();
    observer
        .registry
        .set_session_name(&id, "stranded-worker".into())
        .await
        .unwrap();
    // Same lookup and registration path as executor-mode CLI named reopen.
    let (_, reopened) = observer
        .registry
        .resolve_session("stranded-worker")
        .await
        .unwrap();
    assert_eq!(reopened.root_id(), child.root_id());
    let backend =
        BackendManager::with_mock(model.clone(), crate::test_support::empty_secrets().await);
    let registration = observer
        .register_session(&reopened, backend.clone(), Some("default".into()), None)
        .await;
    let watch = observer
        .watch_session(&reopened, backend.clone(), Some("default".into()), None)
        .await;
    assert!(observer.process_session(&id).await.unwrap().is_none());
    assert!(
        registration.is_err(),
        "named reopen installed an ordinary runtime"
    );
    assert!(
        watch.is_err(),
        "generic watch installed an ordinary runtime"
    );
    // Dispatch must also reject a stale ordinary runtime, independently of
    // both registration guards. An ordinary runtime carries no Worker scope.
    observer
        .watch_session(&parent, backend, Some("default".into()), None)
        .await
        .unwrap();
    {
        let mut runtimes = observer.sessions.lock().await;
        let ordinary = runtimes.remove(&parent.root_id().to_string()).unwrap();
        runtimes.insert(id.clone(), ordinary);
    }
    assert!(observer.process_session(&id).await.unwrap().is_none());
    observer.shutdown().await;
    let session = Session::new(ConversationId(child.root_id().to_string()), child.clone()).await;
    assert_eq!(session.entries().len(), 1);
    assert!(session.attempts_for_test().await.is_empty());
    assert!(model.recorded_calls().is_empty());
    assert!(
        server
            .sessions
            .lock()
            .await
            .get(&child.root_id().to_string())
            .is_none()
    );
    server.shutdown().await;
    slot.clear();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oversized_worker_join_fails_intact_and_smaller_batch_is_retryable() {
    use crate::session::worker_links::worker_spawns;
    use serde_json::{Value, json};

    let (_owner, server, slot, child) = worker_fixture().await;
    let (sid, db) = server.registry.create_session(Some("tui")).await.unwrap();
    let parent = Arc::new(MockBackend::new());
    let (security, approval_task) =
        crate::test_support::security_with_decision(crate::bridge::ApprovalDecision::Approve);
    server
        .register_session(
            &db,
            BackendManager::with_mock(parent.clone(), crate::test_support::empty_secrets().await),
            Some("default".into()),
            security.approval_callback,
        )
        .await
        .unwrap();
    let reply = "x".repeat(4 * 1024);
    for _ in 0..32 {
        child.push_text(&reply);
    }
    parent.push_tool_calls((0..32).map(|index| {
        (
            format!("spawn-{index}"),
            "spawn_worker".into(),
            json!({"name":"helper", "task": format!("independent item {index}"), "async":true})
                .to_string(),
        )
    }));
    let first = parent.block_next_call();
    let after_spawns = parent.block_next_call();
    let after_joins = parent.block_next_call();
    write_user_message_with_content(&db, &sid.0, "delegate 32 items").await;
    tokio::time::timeout(Duration::from_secs(20), first.wait_started())
        .await
        .unwrap();
    first.release();
    tokio::time::timeout(Duration::from_secs(20), after_spawns.wait_started())
        .await
        .unwrap();

    let mut links = worker_spawns(&db).await.unwrap();
    links.sort_by_key(|link| link.call.call_index);
    let ids: Vec<_> = links.iter().map(|link| &link.child_session_id).collect();
    assert_eq!(ids.len(), 32);
    let join = |id: &str, ids: &[&String]| runtime::ToolCallRequest {
        id: id.into(),
        name: "worker_wait".into(),
        arguments: json!({"session_db_ids": ids, "timeout_seconds": 15}).to_string(),
    };
    after_spawns.release_with(runtime::LLMResponse::ToolCalls {
        content: None,
        tool_calls: vec![join("large", &ids), join("small", &ids[30..])],
        provider_extra: Default::default(),
        metadata: None,
    });
    tokio::time::timeout(Duration::from_secs(20), after_joins.wait_started())
        .await
        .unwrap();
    let calls = parent.recorded_calls();
    let result = |id: &str| {
        calls
            .last()
            .unwrap()
            .messages
            .iter()
            .find_map(|message| match message {
                runtime::RuntimeMessage::ToolResult { call_id, content } if call_id == id => {
                    Some(content.as_str())
                }
                _ => None,
            })
            .unwrap()
    };
    assert_eq!(
        result("large"),
        runtime::wrap_tool_output(
            "worker_wait",
            "Tool error: Worker join output exceeds 100 KiB; split the handles into smaller waits"
        )
    );
    let retry: Value = serde_json::from_str(
        result("small")
            .strip_prefix("<tool_output tool=\"worker_wait\">\n")
            .unwrap()
            .strip_suffix("\n</tool_output>")
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        retry,
        json!({"results": [
            {"session_db_id": ids[30], "state": "completed", "result": reply},
            {"session_db_id": ids[31], "state": "completed", "result": reply},
        ]})
    );
    assert_eq!(
        child.recorded_calls().len(),
        32,
        "retry only observes existing outcomes"
    );
    parent.push_text("parent complete");
    after_joins.release();
    await_no_processing(&server, &sid.0).await;
    server.shutdown().await;
    approval_task.abort();
    slot.clear();
}

async fn entered(gate: &MockCallGate, phase: &str) {
    tokio::time::timeout(Duration::from_secs(10), gate.wait_started())
        .await
        .unwrap_or_else(|_| panic!("scripted phase did not start: {phase}"));
}

fn wait_args(call: &str, args: serde_json::Value) -> (String, String, String) {
    (call.into(), "worker_wait".into(), args.to_string())
}

fn reply_with_calls(
    gate: &MockCallGate,
    calls: impl IntoIterator<Item = (String, String, String)>,
) {
    gate.release_with(runtime::LLMResponse::ToolCalls {
        content: None,
        tool_calls: calls
            .into_iter()
            .map(|(id, name, arguments)| runtime::ToolCallRequest {
                id,
                name,
                arguments,
            })
            .collect(),
        provider_extra: Default::default(),
        metadata: None,
    });
}

fn wait_payload(output: &str) -> serde_json::Value {
    let payload = output
        .strip_prefix("<tool_output tool=\"worker_wait\">\n")
        .unwrap_or_else(|| panic!("expected a Worker wait result, got {output}"))
        .strip_suffix("\n</tool_output>")
        .unwrap();
    assert!(
        !payload.contains(['<', '>']),
        "literal delimiters in {payload}"
    );
    serde_json::from_str(payload).unwrap()
}

fn tool_result(model: &MockBackend, id: &str) -> String {
    model
        .recorded_calls()
        .last()
        .unwrap()
        .messages
        .iter()
        .rev()
        .find_map(|m| match m {
            runtime::RuntimeMessage::ToolResult { call_id, content } if call_id == id => {
                Some(content.clone())
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing model-visible result for {id}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn worker_send_continues_one_child_and_wait_joins_the_latest_send() {
    use crate::grants::Grants;
    use crate::session::worker_links::{
        WorkerTerminal, latest_worker_outcome, worker_spawns, worker_turns,
    };
    use serde_json::{Value, json};

    struct GrantProbe;
    impl crate::tool::Tool for GrantProbe {
        fn descriptor(&self) -> crate::tool::ToolDescriptor {
            crate::tool::ToolDescriptor {
                name: "grant_probe".into(),
                description: "Report effective grants".into(),
                parameters: json!({"type":"object"}),
            }
        }

        fn execute<'a>(
            &'a self,
            _: Value,
            ctx: &'a ToolContext,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<String, crate::tool::ToolError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move { Ok(serde_json::to_string(ctx.grants()).unwrap()) })
        }
    }

    fn tool_result(model: &MockBackend, id: &str) -> String {
        model
            .recorded_calls()
            .last()
            .unwrap()
            .messages
            .iter()
            .find_map(|msg| match msg {
                runtime::RuntimeMessage::ToolResult { call_id, content } if call_id == id => Some(
                    content
                        .split_once('\n')
                        .unwrap()
                        .1
                        .strip_suffix("\n</tool_output>")
                        .unwrap()
                        .to_owned(),
                ),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing model-visible result for {id}"))
    }

    let (_owner, server, registry) = server_fixture_backend_with_approvals(
        Arc::new(crate::tool_host::NativeToolHost::new()),
        Arc::new(crate::test_support::context_hub().await),
        None,
        &["spawn_worker", "worker_send", "worker_wait", "grant_probe"],
    )
    .await;
    let (_, adb) = seed_agent(&server, &registry, "default").await;
    let mut config = AgentDbConfig {
        tools: Some(
            ["spawn_worker", "worker_send", "worker_wait", "grant_probe"]
                .map(str::to_owned)
                .to_vec(),
        ),
        workers: vec![crate::agent_db::WorkerDbConfig {
            name: "helper".into(),
            tools: None,
            max_spawn_depth: Some(2),
            ..Default::default()
        }],
        ..Default::default()
    };
    adb.write_config(&config).await.unwrap();
    server.tools.register(GrantProbe);
    let (slot, child) = register_worker_tools(&server, &registry).await;
    server.tools.register(crate::tools::WorkerSend {
        server: slot.clone(),
    });

    let parent = Arc::new(MockBackend::new());
    let backend =
        BackendManager::with_mock(parent.clone(), crate::test_support::empty_secrets().await);
    let (sid, db) = registry
        .create_session(Some("worker-parent"))
        .await
        .unwrap();
    server
        .register_session(&db, backend.clone(), Some("default".into()), None)
        .await
        .unwrap();

    let (initial, followup, last) = ("remember the color", "report the count", "report the color");
    let (first_reply, artifact, last_reply) = (
        "the color is blue",
        r#"{"count":2,"label":"<blue>"}"#,
        "blue again",
    );
    child.push_tool_calls([("initial-probe".into(), "grant_probe".into(), "{}".into())]);
    child.push_text(first_reply);
    child.push_tool_calls([("submit".into(), "finish".into(), artifact.into())]);
    child.push_tool_calls([("latest-probe".into(), "grant_probe".into(), "{}".into())]);
    child.push_text(last_reply);

    let original: Grants = serde_json::from_value(json!({
        "shell":{"allow":["echo ","printf "],"deny":["printf private "]}
    }))
    .unwrap();
    crate::session::update_meta_on_db(&db, |meta| meta.capabilities = original.clone())
        .await
        .unwrap();
    let reserved = tokio::time::timeout(
        Duration::from_secs(10),
        server
            .semaphore
            .clone()
            .acquire_many_owned((MAX_CONCURRENT_LLM_CALLS - 1) as u32),
    )
    .await
    .unwrap()
    .unwrap();
    parent.push_tool_calls([(
        "spawn".into(),
        "spawn_worker".into(),
        json!({"name":"helper","task":initial,"async":true}).to_string(),
    )]);
    parent.push_text("first parent request complete");
    let before_spawn = parent.block_next_call();
    let after_spawn = parent.block_next_call();
    let spawn_request = write_user_message_with_content(&db, &sid.0, "start a Worker").await;
    tokio::time::timeout(Duration::from_secs(10), before_spawn.wait_started())
        .await
        .unwrap();
    assert!(
        parent.recorded_calls()[0]
            .tools
            .iter()
            .any(|tool| tool.name == "worker_send")
    );
    // Capacity gates the model; the startup gate also prevents the child from
    // hydrating the old Agent config while the parent completes async spawn.
    server.mark_startup_pending();
    before_spawn.release();
    tokio::time::timeout(Duration::from_secs(10), after_spawn.wait_started())
        .await
        .expect("async spawn must return without waiting for the child");
    let spawns = worker_spawns(&db).await.unwrap();
    let [spawn] = spawns.as_slice() else {
        panic!("expected one Worker spawn: {spawns:?}")
    };
    let child_id = &spawn.child_session_id;
    assert!(tool_result(&parent, "spawn").contains(child_id));
    let (_, child_db) = registry.open_worker_session(child_id).await.unwrap();
    assert!(child.recorded_calls().is_empty());
    assert!(
        server
            .watch_session(&child_db, backend.clone(), None, None)
            .await
            .is_err(),
        "generic watch must not overwrite the live Worker"
    );
    let opted_in = config.tools.take();
    adb.write_config(&config).await.unwrap();
    server.mark_startup_ready();
    after_spawn.release();
    await_call_count(&child, 2).await;
    await_no_processing(&server, child_id).await;
    await_no_processing(&server, &sid.0).await;
    assert_eq!(
        serde_json::from_str::<Grants>(&tool_result(&child, "initial-probe")).unwrap(),
        original
    );

    config.tools = opted_in;
    adb.write_config(&config).await.unwrap();
    // The new request drops the entire printf prefix, so the live ceiling no
    // longer needs the printf deny. Its presence in the probe proves the child
    // kept the original ceiling as well as applying the new restrictions.
    let narrowed: Grants = serde_json::from_value(json!({
        "shell":{"allow":["echo "]},"fs":{"allow_write":[]}
    }))
    .unwrap();
    crate::session::update_meta_on_db(&db, |meta| meta.capabilities = narrowed.clone())
        .await
        .unwrap();
    let expected: Grants = serde_json::from_value(json!({
        "shell":{"allow":["echo "],"deny":["printf private "]},"fs":{"allow_write":[]}
    }))
    .unwrap();

    // At effective capacity one, both sync send and wait must yield, but async
    // send must return before its child can acquire the parent's slot.
    parent.push_tool_calls([(
        "sync-send".into(),
        "worker_send".into(),
        json!({"session_db_id":child_id,"message":followup,"output_schema":{
            "type":"object","required":["count","label"],"properties":{
                "count":{"type":"integer"},"label":{"type":"string"}
            }
        }})
        .to_string(),
    )]);
    parent.push_tool_calls([(
        "async-send".into(),
        "worker_send".into(),
        json!({"session_db_id":child_id,"message":last,"async":true}).to_string(),
    )]);
    parent.push_tool_calls([(
        "wait".into(),
        "worker_wait".into(),
        json!({"session_db_id":child_id}).to_string(),
    )]);
    parent.push_text("second parent request complete");
    let before_sync = parent.block_next_call();
    let after_sync = parent.block_next_call();
    let after_async = parent.block_next_call();
    before_sync.release();
    let send_request =
        write_user_message_with_content(&db, &sid.0, "continue the same Worker").await;
    assert_ne!(send_request, spawn_request);
    tokio::time::timeout(Duration::from_secs(10), after_sync.wait_started())
        .await
        .expect("synchronous worker_send must yield and return the artifact");
    let result = tool_result(&parent, "sync-send");
    assert!(!result.contains(['<', '>']), "{result}");
    assert_eq!(
        serde_json::from_str::<Value>(&result).unwrap(),
        json!({"state":"completed","artifact":{"count":2,"label":"<blue>"}})
    );
    await_no_processing(&server, child_id).await;
    after_sync.release();
    tokio::time::timeout(Duration::from_secs(10), after_async.wait_started())
        .await
        .expect("async worker_send must return before the child can run");
    let submitted = tool_result(&parent, "async-send");
    assert!(
        !submitted.starts_with("Tool error: ") && submitted.contains(child_id),
        "{submitted}"
    );
    assert_eq!(child.recorded_calls().len(), 3);
    assert_eq!(server.semaphore.available_permits(), 0);
    after_async.release();
    await_call_count(&parent, 6).await;
    assert_eq!(
        serde_json::from_str::<Value>(&tool_result(&parent, "wait")).unwrap(),
        json!({"state":"completed","result":last_reply})
    );
    await_no_processing(&server, &sid.0).await;
    await_no_processing(&server, child_id).await;
    drop(reserved);
    assert_eq!(
        server.semaphore.available_permits(),
        MAX_CONCURRENT_LLM_CALLS
    );

    // Same Agent and tool authorization, but a different parent session.
    let (other_sid, other_db) = registry.create_session(Some("wrong-parent")).await.unwrap();
    server
        .register_session(&other_db, backend, Some("default".into()), None)
        .await
        .unwrap();
    parent.push_tool_calls([(
        "wrong-parent".into(),
        "worker_send".into(),
        json!({"session_db_id":child_id,"message":"unexpected extra turn"}).to_string(),
    )]);
    parent.push_text("other parent complete");
    write_user_message_with_content(&other_db, &other_sid.0, "try a foreign Worker handle").await;
    await_call_count(&parent, 8).await;
    let refusal = tool_result(&parent, "wrong-parent");
    assert!(refusal.starts_with("Tool error: "), "{refusal}");
    assert!(!refusal.contains(last_reply));
    await_no_processing(&server, &other_sid.0).await;
    assert!(worker_turns(&other_db).await.unwrap().is_empty());

    let turns = worker_turns(&db).await.unwrap();
    assert_eq!(worker_spawns(&db).await.unwrap(), spawns);
    let [original_turn, sync, background] = turns.as_slice() else {
        panic!("expected one spawn and two sends: {turns:?}");
    };
    assert_eq!(original_turn, spawn);
    assert_ne!(spawn.call.attempt_id, sync.call.attempt_id);
    assert_eq!(sync.call.attempt_id, background.call.attempt_id);
    let parent_session = Session::new(sid.clone(), db.clone()).await;
    let child_session = Session::new(ConversationId(child_id.clone()), child_db.clone()).await;
    let mut last_terminal = None;
    for (turn, request, call, sequence, reply) in [
        (spawn, &spawn_request, "spawn", 0, first_reply),
        (sync, &send_request, "sync-send", 0, artifact),
        (background, &send_request, "async-send", 1, last_reply),
    ] {
        assert_eq!(&turn.child_session_id, child_id);
        assert_eq!(turn.spawn_id, spawn.spawn_id);
        assert_eq!(&turn.call.request_id, request);
        assert_eq!(turn.call.call_id, call);
        assert_eq!(turn.call.model_sequence, sequence);
        assert_eq!(turn.call.call_index, 0);
        let attempt = parent_session
            .read_turn_attempt(&turn.call.attempt_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&attempt.request_id, request);
        let (outcome, entry) = latest_worker_outcome(&child_db, &turn.directive_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.terminal, WorkerTerminal::Reply);
        let entry = entry.unwrap();
        assert_eq!(entry.content, reply);
        let (_, directive) = child_session
            .entries_with_ids()
            .find(|(id, _)| *id == &turn.directive_id)
            .unwrap();
        assert_eq!(
            directive.sender, "default",
            "Worker role changes must not rewrite persisted sender"
        );
        if let Some(terminal) = last_terminal {
            assert!(directive.timestamp > terminal);
        }
        last_terminal = Some(entry.timestamp);
        let attempt = child_session
            .read_turn_attempt(&outcome.attempt_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(attempt.request_id, turn.directive_id);
    }
    assert_eq!(child_session.attempts_for_test().await.len(), 3);
    assert_eq!(
        child_session
            .entries()
            .iter()
            .filter(|entry| entry.entry_type == EntryType::Directive)
            .count(),
        3
    );

    let calls = child.recorded_calls();
    assert_eq!(calls.len(), 5);
    assert_eq!(
        serde_json::from_str::<Grants>(&tool_result(&child, "latest-probe")).unwrap(),
        expected
    );
    for call in [&calls[0], &calls[2], &calls[3]] {
        assert!(call.tools.iter().any(|tool| tool.name == "grant_probe"));
    }
    assert!(!calls[0].tools.iter().any(|tool| tool.name == "worker_send"));
    assert!(
        calls[2].tools.iter().any(|tool| tool.name == "worker_send"),
        "omitted Worker tools inherit the restored opt-in"
    );
    assert!(
        calls[2].tools.iter().any(|tool| tool.name == "finish"
            && tool.parameters["properties"]["count"]["type"] == "integer")
    );
    assert!(!calls[3].tools.iter().any(|tool| tool.name == "finish"));
    let history = [
        (true, initial),
        (false, first_reply),
        (true, followup),
        (false, artifact),
        (true, last),
    ];
    for (call, expected) in [(0, &history[..1]), (2, &history[..3]), (3, &history[..])] {
        let mut messages = calls[call]
            .messages
            .iter()
            .filter_map(|message| match message {
                runtime::RuntimeMessage::User(body) => Some((true, body)),
                runtime::RuntimeMessage::Assistant(body) => Some((false, body)),
                runtime::RuntimeMessage::AssistantWithExtra {
                    content: Some(body),
                    ..
                } => Some((false, body)),
                _ => None,
            });
        for &(user, text) in expected {
            let (actual_user, _) = messages
                .find(|(_, body)| body.contains(text))
                .unwrap_or_else(|| {
                    panic!(
                        "child call {call} missing {text:?} in order: {:?}",
                        calls[call].messages
                    )
                });
            assert_eq!(
                actual_user, user,
                "child call {call}: wrong role for {text:?}"
            );
        }
    }
    // Fail between parent publication and child commit. No retry, even after
    // the failing condition is removed, may reuse the old terminal outcome.
    for (count, call, inject) in [(10, "partial", true), (12, "retry", false)] {
        server
            .sessions
            .lock()
            .await
            .get_mut(child_id)
            .unwrap()
            .worker_prompt
            .as_mut()
            .unwrap()
            .fail_after_publish = inject;
        parent.push_tool_calls([(
            call.into(),
            "worker_send".into(),
            json!({"session_db_id":child_id,"message":"must not run"}).to_string(),
        )]);
        parent.push_text("inspecting");
        write_user_message_with_content(&db, &sid.0, call).await;
        await_call_count(&parent, count).await;
        await_no_processing(&server, &sid.0).await;
        assert!(
            tool_result(&parent, call)
                .contains("submission uncertain; inspect both transcripts, do not replay")
        );
        assert_eq!(worker_turns(&db).await.unwrap().len(), 4);
        assert_eq!(child.recorded_calls().len(), 5);
    }
    server.shutdown().await;
    slot.clear();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recorded_and_scheduled_turns_join_only_their_exact_background_workers() {
    use crate::session::worker_links::{latest_worker_outcome, worker_spawns};

    fn spawn(task: &str, structured: bool) -> (String, String, String) {
        let mut arguments = serde_json::json!({"name": "helper", "task": task, "async": true});
        if structured {
            arguments["output_schema"] = serde_json::json!({
                "type":"object",
                "properties":{"chaz_needs_input":{"type":"string"}},
                "required":["chaz_needs_input"],
                "additionalProperties":false
            });
        }
        (
            "reused-spawn-id".into(),
            "spawn_worker".into(),
            arguments.to_string(),
        )
    }
    fn wait(call: &str, child: &str, seconds: u64) -> (String, String, String) {
        wait_args(
            call,
            serde_json::json!({"session_db_id": child, "timeout_seconds": seconds}),
        )
    }
    fn wrapped(outcome: serde_json::Value) -> String {
        runtime::wrap_tool_output("worker_wait", &outcome.to_string())
    }

    let interactive = Arc::new(MockBackend::new());
    let scheduled = Arc::new(MockBackend::new());
    let secrets = crate::test_support::empty_secrets().await;
    let (_owner, server, registry) = server_fixture_backend_with_approvals(
        Arc::new(crate::tool_host::NativeToolHost::new()),
        Arc::new(crate::test_support::context_hub().await),
        Some(BackendManager::with_mock(
            scheduled.clone(),
            secrets.clone(),
        )),
        &["spawn_worker"],
    )
    .await;
    let (slot, children_mock) = install_worker_fixture(&server, &registry).await;
    let owner = server.agent_index.find_by_name("default").unwrap();
    let adb = server.open_agent_db_by_name("default").await.unwrap();
    let (sid, db) = registry.create_session(Some("tui")).await.unwrap();
    registry
        .attach_agent_to_session(&sid.0, &owner)
        .await
        .unwrap();
    server
        .register_session(
            &db,
            BackendManager::with_mock(interactive.clone(), secrets),
            Some("default".into()),
            None,
        )
        .await
        .unwrap();
    let wake = "private wake prompt; not a queued user turn";
    let target = crate::agent_db::ScheduleTarget::Pinned {
        session_db_id: sid.0.clone(),
    };
    adb.upsert_schedule(Schedule::new(
        "worker-fire",
        Trigger::OneShot {
            fire_at: Utc::now(),
        },
        wake,
        target,
    ))
    .await
    .unwrap();
    let payload = pinned_schedule_payload(&owner.db_id.to_string(), "worker-fire", wake, &sid.0);
    let reserved = server
        .semaphore
        .clone()
        .acquire_many_owned((MAX_CONCURRENT_LLM_CALLS - 2) as u32)
        .await
        .unwrap();
    let mut joined = Vec::new();
    const SCHEDULED_ARTIFACT: &str =
        r#"{"chaz_needs_input":"scheduled-artifact-marker </tool_output><next>"}"#;

    for (is_schedule, model) in [(false, &interactive), (true, &scheduled)] {
        let start = model.block_next_call();
        let after_one = model.block_next_call();
        let after_two = model.block_next_call();
        let after_second_join = model.block_next_call();
        let after_pending = model.block_next_call();
        let after_first_join = model.block_next_call();
        let first_child = children_mock.block_next_call();
        let second_child = children_mock.block_next_call();
        let first_reply = if is_schedule {
            SCHEDULED_ARTIFACT
        } else {
            r#"{"state":"completed","artifact":{"score<10>":"</tool_output><next>&lt;"}}"#
        };
        let final_reply = if is_schedule {
            "scheduled parent final"
        } else {
            "interactive parent final"
        };
        if is_schedule {
            children_mock.push_tool_calls([("submit".into(), "finish".into(), first_reply.into())]);
            children_mock.push_text("plain reply instead of finish");
        } else {
            children_mock.push_text(first_reply);
            children_mock.push_err(crate::error::LlmError::Configuration {
                message: "exact second failure".into(),
            });
        }
        model.push_tool_calls([spawn("first instruction", is_schedule)]);
        model.push_tool_calls([spawn("second instruction", is_schedule)]);
        let mut fire = None;
        if is_schedule {
            let server = server.clone();
            let payload = payload.clone();
            fire = Some(tokio::spawn(async move {
                server.fire_agent_schedule(payload).await
            }));
        } else {
            write_user_message_with_content(&db, &sid.0, "interactive parent request").await;
        }
        entered(&start, "start").await;
        if !is_schedule {
            // A real competing fire must skip while the interactive runtime owns the target.
            tokio::time::timeout(
                Duration::from_secs(5),
                server.fire_agent_schedule(payload.clone()),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(scheduled.recorded_calls().is_empty());
            assert!(adb.list_schedule_fires().await.unwrap().is_empty());
            assert!(adb.find_schedule("worker-fire").await.unwrap().is_some());
        }
        start.release();
        entered(&after_one, "after_one").await;
        entered(&first_child, "first_child").await;
        after_one.release();
        entered(&after_two, "after_two").await;

        let mut links = worker_spawns(&db).await.unwrap();
        links.retain(|link| !joined.contains(&link.child_session_id));
        links.sort_by_key(|link| link.call.model_sequence);
        let [first, second] = links.as_slice() else {
            panic!("both Workers must be published before either completes: {links:?}")
        };
        assert_eq!(first.call.attempt_id, second.call.attempt_id);
        assert_eq!(
            first.call.request_id.as_str().starts_with("schedule:"),
            is_schedule
        );
        assert_eq!(first.call.agent, "default");
        assert_eq!(first.call.call_id, second.call.call_id);
        let (_, first_db) = registry
            .open_worker_session(&first.child_session_id)
            .await
            .unwrap();
        assert!(
            latest_worker_outcome(&first_db, &first.directive_id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            model.recorded_calls()[0]
                .tools
                .iter()
                .any(|tool| tool.name == "worker_wait")
        );
        assert!(tool_result(model, "reused-spawn-id").contains(&second.child_session_id));

        let ids = [&first.child_session_id, &second.child_session_id];
        let (id, name, arguments) = if is_schedule {
            model.push_tool_calls([
                wait_args(
                    "short",
                    serde_json::json!({"session_db_ids": ids, "timeout_seconds": 1}),
                ),
                wait_args(
                    "mixed",
                    serde_json::json!({"session_db_ids": [ids[1], &sid.0], "mode": "any"}),
                ),
                wait_args(
                    "duplicate",
                    serde_json::json!({"session_db_ids": [ids[1], ids[1]]}),
                ),
                wait_args(
                    "bad-mode",
                    serde_json::json!({"session_db_ids": ids, "mode": "first"}),
                ),
                wait_args(
                    "both",
                    serde_json::json!({"session_db_ids": ids, "session_db_id": ids[1]}),
                ),
            ]);
            wait_args(
                "second",
                serde_json::json!({"session_db_ids": ids, "mode": "any"}),
            )
        } else {
            model.push_tool_calls([wait("short", ids[0], 1)]);
            wait("second", ids[1], 30)
        };
        reply_with_calls(&after_two, [(id, name, arguments)]);
        // In the interactive case both slots were held by parent and first
        // Worker. The second cannot start without the native wait yielding.
        tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(10), second_child.wait_started()) => result.expect("second Worker requires a yielded slot"),
            _ = after_second_join.wait_started() => panic!("join did not observe the second Worker: {}", tool_result(model, "second")),
        }
        second_child.release();
        entered(&after_second_join, "after_second_join").await;
        let second_result = tool_result(model, "second");
        let contract_failure =
            serde_json::json!({"state":"failed", "contract_error":"empty_reply"});
        let mut joined_failure = contract_failure.clone();
        joined_failure["session_db_id"] = serde_json::json!(ids[1]);
        let partial = wrapped(serde_json::json!({"results": [
            {"session_db_id": ids[0], "state": "pending"}, joined_failure
        ]}));
        if is_schedule {
            assert_eq!(second_result, partial);
        } else {
            assert!(
                second_result.contains("\"state\":\"failed\"")
                    && second_result.contains("exact second failure"),
                "{second_result}"
            );
        }
        let mut later = vec![
            wait("first", &first.child_session_id, 30),
            wait("again", &first.child_session_id, 30),
        ];
        if is_schedule {
            later.push(wait("single-failure", ids[1], 30));
            later.push(wait_args("all", serde_json::json!({"session_db_ids": ids})));
            later.push(wait_args(
                "any-ready",
                serde_json::json!({"session_db_ids": ids, "mode": "any"}),
            ));
        }
        model.push_tool_calls(later);
        let short_started = tokio::time::Instant::now();
        after_second_join.release();
        entered(&after_pending, "after_pending").await;
        if is_schedule {
            assert_eq!(tool_result(model, "short"), partial);
            let elapsed = short_started.elapsed();
            assert!(
                (Duration::from_secs(1)..Duration::from_secs(5)).contains(&elapsed),
                "one shared one-second observation budget, elapsed {elapsed:?}"
            );
            let mixed = tool_result(model, "mixed");
            assert!(
                mixed.contains("Worker result unavailable for this invocation"),
                "{mixed}"
            );
            assert!(!mixed.contains("contract_error"));
            assert!(tool_result(model, "duplicate").contains("unique, non-empty strings"));
            assert!(tool_result(model, "bad-mode").contains("mode must be 'all' or 'any'"));
            assert!(tool_result(model, "both").contains("Specify session_db_id alone"));
        } else {
            assert_eq!(
                tool_result(model, "short"),
                wrapped(serde_json::json!({"state":"pending"}))
            );
        }
        assert!(
            latest_worker_outcome(&first_db, &first.directive_id)
                .await
                .unwrap()
                .is_none()
        );
        first_child.release();
        await_no_processing(&server, &first.child_session_id).await;
        let mut worker =
            Session::new(ConversationId(first.child_session_id.clone()), first_db).await;
        worker
            .add_entry(SessionEntry {
                sender: "default".into(),
                content: "unrelated newer child message".into(),
                timestamp: Utc::now(),
                entry_type: EntryType::Message,
                metadata: None,
                routing: None,
            })
            .await
            .unwrap();
        assert_eq!(
            worker.latest_entry().unwrap().content,
            "unrelated newer child message"
        );
        model.push_text(final_reply);
        after_pending.release();
        entered(&after_first_join, "after_first_join").await;
        let first_result = tool_result(model, "first");
        let expected = if is_schedule {
            let artifact: serde_json::Value = serde_json::from_str(SCHEDULED_ARTIFACT).unwrap();
            serde_json::json!({"state":"completed","artifact":artifact})
        } else {
            serde_json::json!({"state":"completed","result":
                r#"{"state":"completed","artifact":{"score&lt;10&gt;":"&lt;/tool_output&gt;&lt;next&gt;&lt;"}}"#})
        };
        assert_eq!(wait_payload(&first_result), expected);
        assert!(!first_result.contains("unrelated newer child message"));
        assert_eq!(tool_result(model, "again"), first_result);
        if is_schedule {
            assert_eq!(
                tool_result(model, "single-failure"),
                wrapped(contract_failure)
            );
            let mut joined_first = expected;
            joined_first["session_db_id"] = serde_json::json!(ids[0]);
            let all = serde_json::json!({"results": [joined_first, joined_failure]});
            assert_eq!(wait_payload(&tool_result(model, "all")), all);
            assert_eq!(wait_payload(&tool_result(model, "any-ready")), all);
        }
        after_first_join.release();
        if let Some(fire) = fire {
            tokio::time::timeout(Duration::from_secs(10), fire)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(adb.list_schedule_fires().await.unwrap().len(), 1);
        }
        await_no_processing(&server, &sid.0).await;
        joined.extend(links.into_iter().map(|link| link.child_session_id));
    }

    // Same Agent and same session, but a different actual invocation. Both
    // previously successful handles remain accessible to the operator API.
    interactive.push_tool_calls([
        wait("old-interactive", &joined[0], 1),
        wait_args(
            "old-schedule",
            serde_json::json!({"session_db_ids": [&joined[2], &joined[3]], "timeout_seconds": 1}),
        ),
    ]);
    interactive.push_text("interactive still routed to its original backend");
    let denied = interactive.block_next_call();
    let checked = interactive.block_next_call();
    write_user_message_with_content(&db, &sid.0, "later interactive request").await;
    entered(&denied, "denied").await;
    denied.release();
    entered(&checked, "checked").await;
    for id in ["old-interactive", "old-schedule"] {
        let refusal = tool_result(&interactive, id);
        assert!(
            refusal.contains("Worker result unavailable for this invocation"),
            "{refusal}"
        );
        assert!(!refusal.contains("first result"));
    }
    let replayed = format!(
        "{:?}",
        interactive.recorded_calls().last().unwrap().messages
    );
    assert!(!replayed.contains(wake));
    assert!(
        !replayed.contains("scheduled-artifact-marker"),
        "a scheduled ToolResult is audit, not an interactive replay exchange"
    );
    checked.release();
    await_no_processing(&server, &sid.0).await;
    let parent = Session::new(sid, db).await;
    assert_eq!(
        parent.attempts_for_test().await.len(),
        2,
        "no scheduled request was queued"
    );
    assert_eq!(
        scheduled.recorded_calls().len(),
        6,
        "never route the interactive request to the schedule backend"
    );
    assert!(
        parent
            .entries()
            .iter()
            .all(|entry| !entry.content.contains(wake))
    );
    assert_eq!(children_mock.recorded_calls().len(), 4);
    children(&server, 4).await;
    drop(reserved);
    assert_eq!(
        server.semaphore.available_permits(),
        MAX_CONCURRENT_LLM_CALLS
    );
    server.shutdown().await;
    slot.clear();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scheduled_worker_wait_refills_on_first_success_and_drains_once() {
    use crate::session::worker_links::worker_spawns;
    use serde_json::{Value, json};
    use std::collections::HashSet;

    const READS: [(&str, &str, &str); 3] = [
        (
            "L",
            "Compare the regression",
            "both runs retained the reply",
        ),
        ("S", "Look up the descriptor", "any is a supported mode"),
        ("R", "Trace the consumer", "the join returns rows by handle"),
    ];

    fn spawn(index: usize) -> (String, String, String) {
        let (call, task, _) = READS[index];
        (
            call.into(),
            "spawn_worker".into(),
            json!({
                "name": "helper", "task": task, "async": true,
                "output_schema": {
                    "type": "object", "properties": {"evidence": {"type": "string"}},
                    "required": ["evidence"], "additionalProperties": false
                }
            })
            .to_string(),
        )
    }

    fn completed(id: &str, read: usize) -> Value {
        json!({"session_db_id": id, "state": "completed", "artifact": {"evidence": READS[read].2}})
    }

    // This is the caller's reducer, not a destructive read at the Worker API.
    fn reduce<'a>(rows: &'a Value, seen: &mut HashSet<String>) -> Vec<&'a str> {
        rows["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["state"] == "completed")
            .filter(|row| seen.insert(row["session_db_id"].as_str().unwrap().to_owned()))
            .map(|row| row["artifact"]["evidence"].as_str().unwrap())
            .collect()
    }

    for (mode, winner) in [("any", 1), ("any", 0), ("all", 1)] {
        let loser = 1 - winner;
        let parent = Arc::new(MockBackend::new());
        let (_owner, server, registry) = server_fixture_backend_with_approvals(
            Arc::new(crate::tool_host::NativeToolHost::new()),
            Arc::new(crate::test_support::context_hub().await),
            Some(BackendManager::with_mock(
                parent.clone(),
                crate::test_support::empty_secrets().await,
            )),
            &["spawn_worker"],
        )
        .await;
        let (slot, workers) = install_worker_fixture(&server, &registry).await;
        let owner = server.agent_index.find_by_name("default").unwrap();
        let adb = server.open_agent_db_by_name("default").await.unwrap();
        let (sid, db) = registry.create_session(Some("tui")).await.unwrap();
        registry
            .attach_agent_to_session(&sid.0, &owner)
            .await
            .unwrap();
        server
            .register_session(
                &db,
                server.default_backend.clone(),
                Some("default".into()),
                None,
            )
            .await
            .unwrap();
        let wake = "Verify three independent reads";
        let payload = pinned_schedule_payload(&owner.db_id.to_string(), "read", wake, &sid.0);
        adb.upsert_schedule(Schedule::new(
            "read",
            Trigger::OneShot {
                fire_at: Utc::now(),
            },
            wake,
            crate::agent_db::ScheduleTarget::Pinned {
                session_db_id: sid.0.clone(),
            },
        ))
        .await
        .unwrap();
        // The schedule runs directly; the Worker reads share two executor permits.
        let reserved = server
            .semaphore
            .clone()
            .acquire_many_owned((MAX_CONCURRENT_LLM_CALLS - 2) as u32)
            .await
            .unwrap();
        let gates: [_; 3] = std::array::from_fn(|_| workers.block_next_call());
        for (_, _, evidence) in READS {
            workers.push_tool_calls([(
                "submit".into(),
                "finish".into(),
                json!({"evidence": evidence}).to_string(),
            )]);
        }

        let start = parent.block_next_call();
        let after_l = parent.block_next_call();
        let after_s = parent.block_next_call();
        let first_join = parent.block_next_call();
        let fire = {
            let server = server.clone();
            tokio::spawn(async move { server.fire_agent_schedule(payload).await })
        };
        entered(&start, "schedule model started").await;
        reply_with_calls(&start, [spawn(0)]);
        // Start L before submitting S so mock gate order is also read identity.
        entered(&after_l, "L submitted").await;
        let spawn_l = tool_result(&parent, "L");
        assert!(spawn_l.contains("spawned asynchronously"), "{spawn_l}");
        entered(&gates[0], "L running").await;
        reply_with_calls(&after_l, [spawn(1)]);
        entered(&after_s, "S submitted").await;
        entered(&gates[1], "S running").await;
        assert_eq!(server.semaphore.available_permits(), 0);

        let mut links = worker_spawns(&db).await.unwrap();
        links.sort_by_key(|link| link.call.model_sequence);
        let [l, s] = links.as_slice() else {
            panic!("expected L and S only: {links:?}")
        };
        assert_eq!(l.call.request_id, s.call.request_id);
        assert!(l.call.request_id.as_str().starts_with("schedule:"));
        let ids = [l.child_session_id.as_str(), s.child_session_id.as_str()];
        for (index, id) in ids.iter().enumerate() {
            assert!(tool_result(&parent, READS[index].0).contains(id));
        }

        let mut waits = vec![wait_args(
            "first",
            json!({
                "session_db_ids": ids, "mode": mode,
                "timeout_seconds": if mode == "all" { 1 } else { 30 }
            }),
        )];
        if mode == "any" {
            waits.push(wait_args(
                "repeat",
                json!({"session_db_ids": ids, "mode": "any"}),
            ));
        } else {
            // Start the barrier clock with a known ready result, not a timing race.
            gates[winner].release();
            await_no_processing(&server, ids[winner]).await;
        }
        let started = tokio::time::Instant::now();
        reply_with_calls(&after_s, waits);
        if mode == "any" {
            gates[winner].release();
        }
        entered(&first_join, "first observation with the other read held").await;
        let elapsed = started.elapsed();
        let first = wait_payload(&tool_result(&parent, "first"));
        let partial: Vec<_> = (0..2)
            .map(|i| {
                if i == winner {
                    completed(ids[i], i)
                } else {
                    json!({"session_db_id": ids[i], "state": "pending"})
                }
            })
            .collect();
        assert_eq!(
            first,
            json!({"results": partial}),
            "mode={mode}, winner={winner}"
        );
        assert!(server.processing.lock().await.contains(ids[loser]));
        assert_eq!(worker_spawns(&db).await.unwrap().len(), 2);
        assert_eq!(workers.recorded_calls().len(), 2);

        let mut seen = HashSet::new();
        let refill = if mode == "any" {
            assert_eq!(reduce(&first, &mut seen), [READS[winner].2]);
            let repeated = wait_payload(&tool_result(&parent, "repeat"));
            assert_eq!(repeated, first);
            assert!(reduce(&repeated, &mut seen).is_empty());
            first_join
        } else {
            assert!(elapsed >= Duration::from_secs(1), "all returned early");
            // Timeout is only a partial observation. Keep the outstanding handle;
            // the barrier control cannot refill until both reads are terminal.
            let after_barrier = parent.block_next_call();
            reply_with_calls(
                &first_join,
                [wait_args("barrier", json!({"session_db_ids": ids}))],
            );
            gates[loser].release();
            entered(&after_barrier, "all barrier completed").await;
            let barrier = wait_payload(&tool_result(&parent, "barrier"));
            assert_eq!(
                barrier,
                json!({"results": [completed(ids[0], 0), completed(ids[1], 1)]})
            );
            assert_eq!(reduce(&barrier, &mut seen), [READS[0].2, READS[1].2]);
            await_no_processing(&server, ids[loser]).await;
            assert_eq!(workers.recorded_calls().len(), 2);
            after_barrier
        };

        let after_r = parent.block_next_call();
        reply_with_calls(&refill, [spawn(2)]);
        entered(&after_r, "R submitted").await;
        entered(&gates[2], "R running").await;
        let links = worker_spawns(&db).await.unwrap();
        assert_eq!(links.len(), 3);
        let r = links.iter().find(|link| link.call.call_id == "R").unwrap();
        assert_eq!(r.call.request_id, l.call.request_id);
        assert_eq!(r.call.attempt_id, l.call.attempt_id);
        assert!(tool_result(&parent, "R").contains(&r.child_session_id));
        assert_eq!(
            server.processing.lock().await.contains(ids[loser]),
            mode == "any"
        );
        assert_eq!(
            server.semaphore.available_permits(),
            usize::from(mode == "all")
        );

        // Drain the last reads together; then re-observe the ready batch with
        // any in a different order from submission (identity, not position).
        let batch = [r.child_session_id.as_str(), ids[1], ids[0]];
        let drained = parent.block_next_call();
        reply_with_calls(
            &after_r,
            [
                wait_args("drain", json!({"session_db_ids": batch})),
                wait_args("ready", json!({"session_db_ids": batch, "mode": "any"})),
            ],
        );
        gates[2].release();
        if mode == "any" {
            gates[loser].release();
        }
        entered(&drained, "drained and ready batch observed").await;
        let ready = wait_payload(&tool_result(&parent, "ready"));
        assert_eq!(
            ready,
            json!({"results": [completed(batch[0], 2), completed(ids[1], 1), completed(ids[0], 0)]})
        );
        let new_evidence = reduce(&ready, &mut seen);
        assert_eq!(
            new_evidence,
            if mode == "any" {
                vec![READS[2].2, READS[loser].2]
            } else {
                vec![READS[2].2]
            }
        );
        let drain = wait_payload(&tool_result(&parent, "drain"));
        assert_eq!(drain, ready);
        assert!(reduce(&drain, &mut seen).is_empty());
        assert_eq!(seen, batch.map(str::to_owned).into_iter().collect());

        for id in batch {
            await_no_processing(&server, id).await;
        }
        let final_reply = format!("Verified {} independent reads", seen.len());
        drained.release_with(runtime::LLMResponse::Text {
            content: final_reply.clone(),
            provider_extra: Default::default(),
            metadata: None,
        });
        tokio::time::timeout(Duration::from_secs(10), fire)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), server.shutdown())
            .await
            .unwrap();
        assert!(server.processing.lock().await.is_empty());
        assert_eq!(
            parent.recorded_calls().len(),
            6 + usize::from(mode == "all")
        );
        assert_eq!(adb.list_schedule_fires().await.unwrap().len(), 1);
        let session = Session::new(sid, db).await;
        let replies: Vec<_> = session
            .entries()
            .iter()
            .filter(|entry| matches!(entry.entry_type, EntryType::Message | EntryType::Error))
            .map(|entry| entry.content.as_str())
            .collect();
        assert_eq!(replies, [final_reply.as_str()]);
        assert_eq!(workers.recorded_calls().len(), 3);
        assert_eq!(
            children(&server, 3)
                .await
                .into_iter()
                .collect::<HashSet<_>>(),
            seen
        );
        drop(reserved);
        assert_eq!(
            server.semaphore.available_permits(),
            MAX_CONCURRENT_LLM_CALLS
        );
        slot.clear();
    }
}
