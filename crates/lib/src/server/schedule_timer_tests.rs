//! A new Pinned `schedule_once` through the real engine fire, the installed
//! handler, the Executor handoff and the processing loop's delivery.
//! Model requests use MockBackend; no provider clients or external tools.

use super::*;
use crate::routine::schedule_load::{self, ScheduleLoad};
use crate::schedule_state;
use crate::test_support::MockBackend;
use crate::tool::Tool;

const WAKE: &str = "PRIVATE-TIMER-WAKE-4b1e";
const MARKER: &str = "scheduled-probe-marker";

struct TimerFixture {
    _instance: Instance,
    server: Arc<Server>,
    registry: Arc<crate::session::SessionRegistry>,
    hub: Arc<crate::extension::ExtensionHub>,
    engine: Arc<crate::routine::RoutineEngine>,
    entry: DbEntry,
    adb: crate::agent_db::AgentDb,
    owner: String,
    sid: String,
    session_db: eidetica::Database,
    mock: Arc<MockBackend>,
}

/// An Agent that selected this peer's owned scheduling Executor, a Pinned
/// target Session, and the real handler installed on the engine's hub.
async fn timer_fixture() -> TimerFixture {
    use crate::extension::PeerHandles;
    use crate::extensions::agent_schedule::AgentScheduleExtension;

    let (instance, original, registry) = server_fixture().await;
    original.shutdown().await;
    let slot = crate::instance::ServerSlot::default();
    let tools = Arc::new(ToolRegistry::new());
    let mcp = Arc::new(crate::mcp::McpRegistry::new());
    let index = HostedIndex::empty("agent");
    let banks = HostedIndex::empty("bank");
    let skills = HostedIndex::empty("skill_bank");
    let mut hub = crate::extension::ExtensionHub::new();
    hub.set_session_registry(registry.clone());
    hub.set_peer_handles(Arc::new(PeerHandles {
        registry: registry.clone(),
        agent_index: index.clone(),
        memory_bank_index: banks.clone(),
        skill_bank_index: skills.clone(),
        embedder: None,
        secrets: None,
        server_slot: slot.clone(),
        mcp_registry: mcp.clone(),
        agent_state_allowlist: Default::default(),
        tool_registry: tools.clone(),
    }));
    hub.set_context_strategy_grant(&Default::default()).unwrap();
    hub.install_all(vec![
        Arc::new(crate::extensions::context::BaselineContext),
        Arc::new(AgentScheduleExtension::new(slot.clone())),
    ])
    .await
    .unwrap();
    let hub = Arc::new(hub);
    let mock = Arc::new(MockBackend::new());
    let backend = BackendManager::with_mock(
        mock.clone(),
        crate::security::SecretStore::new(registry.chaz_peer().clone()).await,
    );
    assert!(
        backend.list_known_backends().is_empty(),
        "no real API clients"
    );
    let server = Server::new(
        registry.clone(),
        registry.agents.clone(),
        index,
        banks,
        skills,
        tools,
        Arc::new(crate::tool::ToolPolicyRegistry::empty()),
        SecurityContext {
            leak_detector: crate::security::LeakDetector::new(
                crate::security::LeakPolicy::default(),
            ),
            // Scheduled turns have no interactive approver.
            auto_approved_tools: ["spawn_worker".to_string()].into_iter().collect(),
            approval_callback: None,
        },
        HashMap::new(),
        Default::default(),
        Arc::new(crate::test_support::MockHost::new()),
        hub.clone(),
        backend.clone(),
        mcp,
        Some(crate::instance::ExecutorCapability::for_test()),
    );
    slot.set(server.clone());
    let (entry, adb) = seed_agent(&server, &registry, "probe-agent").await;
    server.agents.upsert(
        server
            .agents
            .build_from_db_config("probe-agent", &adb.read_config().await.unwrap()),
    );
    let (_conv, session_db) = registry.create_session(Some("probe-pinned")).await.unwrap();
    let sid = session_db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &entry)
        .await
        .unwrap();
    server
        .register_session(&session_db, backend, Some("probe-agent".into()), None)
        .await
        .unwrap();
    {
        let mut user = registry.user_for_tests().await;
        crate::executor_db::ensure(&mut user, &adb, &entry.pubkey)
            .await
            .unwrap();
    }
    let executor = adb.list_executors().await.unwrap().pop().unwrap();
    schedule_state::select_executor(&adb, executor)
        .await
        .unwrap();
    let engine =
        crate::routine::RoutineEngine::new(registry.chaz_peer().clone(), Some(hub.clone()))
            .await
            .unwrap();
    server.set_routine_engine(engine.clone());
    let owner = entry.db_id.to_string();
    TimerFixture {
        _instance: instance,
        server,
        registry,
        hub,
        engine,
        entry,
        adb,
        owner,
        sid,
        session_db,
        mock,
    }
}

impl TimerFixture {
    /// The Agent's own `schedule_once` call in the target Session.
    async fn schedule_once(&self) -> crate::agent_db::Schedule {
        let before: Vec<_> = self.adb.list_schedules().await.unwrap();
        let session = Arc::new(tokio::sync::Mutex::new(
            Session::new(ConversationId(self.sid.clone()), self.session_db.clone()).await,
        ));
        let mut ctx = crate::test_support::tool_context(session, Arc::new(ToolRegistry::new()));
        ctx.agent_name = "probe-agent".into();
        let cap: Arc<dyn crate::extension::caps::AgentStateAdmin> =
            Arc::new(crate::extension::agent_state::ScopedAgentStateAdmin::new(
                self.registry.clone(),
                self.server.agent_index().clone(),
                None,
            ));
        crate::tools::ScheduleOnce::new(cap)
            .execute(
                serde_json::json!({ "after_seconds": 60, "task": WAKE }),
                &ctx,
            )
            .await
            .unwrap();
        let mut rows = self.adb.list_schedules().await.unwrap();
        rows.retain(|row| !before.iter().any(|prior| prior.id == row.id));
        let [row] = rows.as_slice() else {
            panic!("one new schedule: {rows:?}")
        };
        assert!(row.lifetime.is_some(), "handoff format assigns a lifetime");
        row.clone()
    }

    fn routine(&self, schedule: &str) -> crate::routine::RoutineId {
        schedule_load::agent_routine_id(&self.owner, schedule)
    }

    /// The real fire of the currently armed slot: engine → hub → handler,
    /// through the engine's acknowledgement handling.
    async fn fire(&self, schedule: &str) {
        let id = self.routine(schedule);
        let incarnation = self.engine.incarnation_for_test(&id).await.expect("armed");
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            self.engine.fire_popped_for_test(&id, incarnation),
        )
        .await
        .expect("handler is bounded");
    }

    async fn ledger(&self) -> eidetica::Database {
        let executor = schedule_state::selected_executor(&self.adb).await.unwrap();
        self.registry
            .open_scheduling_writer(&self.adb, &executor, &self.entry.pubkey)
            .await
            .unwrap()
    }

    async fn settle(&self) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let idle = !self.server.processing.lock().await.contains(&self.sid)
                    && self.server.turns.lock().await.get(&self.sid).is_none()
                    && self.server.scheduled_pending.lock().await.is_empty();
                if idle {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("delivery settles");
    }

    /// (model calls, Executor fires, final markers)
    async fn observed(&self) -> (usize, usize, usize) {
        let calls = self.mock.recorded_calls().len();
        let fires = schedule_state::published(&self.ledger().await)
            .await
            .unwrap()
            .len();
        let session = Session::new(ConversationId(self.sid.clone()), self.session_db.clone()).await;
        let markers = session
            .entries()
            .iter()
            .filter(|e| e.entry_type == EntryType::Message && e.content == MARKER)
            .count();
        (calls, fires, markers)
    }
}

#[tokio::test]
async fn registered_pinned_one_shot_runs_once_and_never_again_after_reload_or_reopen() {
    let f = timer_fixture().await;
    // Retained control: an overdue handoff-format one-shot at cold load.
    f.adb
        .upsert_schedule(crate::agent_db::Schedule::new(
            "overdue",
            Trigger::OneShot {
                fire_at: Utc::now() - chrono::Duration::days(30),
            },
            "stale",
            crate::agent_db::ScheduleTarget::Pinned {
                session_db_id: f.sid.clone(),
            },
        ))
        .await
        .unwrap();
    let wake = f.schedule_once().await;
    f.engine.register_agent(&f.owner, &f.adb).await.unwrap();
    assert!(
        f.engine
            .current_generation(&f.routine("overdue"))
            .await
            .is_none()
    );
    assert!(
        f.engine
            .current_generation(&f.routine(&wake.id))
            .await
            .is_some()
    );
    f.mock.push_text(MARKER);
    let Trigger::OneShot { fire_at } = wake.trigger else {
        panic!("expected a one-shot");
    };
    f.engine
        .fire_due_at(fire_at - chrono::Duration::milliseconds(1))
        .await;
    assert_eq!(f.observed().await, (0, 0, 0), "not before its slot");
    assert!(
        f.engine
            .current_generation(&f.routine(&wake.id))
            .await
            .is_some()
    );
    f.engine.fire_due_at(fire_at).await;
    assert!(
        f.engine
            .current_generation(&f.routine(&wake.id))
            .await
            .is_none(),
        "the acknowledged handoff retires the one-shot's generation"
    );
    f.settle().await;
    assert_eq!(f.observed().await, (1, 1, 1));
    let calls = f.mock.recorded_calls();
    assert!(
        matches!(calls[0].messages.first(), Some(runtime::RuntimeMessage::System(text)) if text == WAKE),
        "the intended Agent receives the private wake"
    );
    let fired = schedule_state::published(&f.ledger().await).await.unwrap();
    let publication = fired[0].publication.as_ref().unwrap();
    assert_eq!(publication.session_db_id, f.sid);
    assert_eq!(fired[0].reference.schedule_id, wake.id);
    assert!(
        matches!(
            fired[0].outcome,
            Some(schedule_state::OccurrenceOutcome::Succeeded { .. })
        ),
        "Pinned delivery settles from its durable inclusion"
    );
    let session = Session::new(ConversationId(f.sid.clone()), f.session_db.clone()).await;
    assert!(
        !crate::server::schedule_handoff::tests::raw_schedule_test_rows(
            session.database(),
            &[
                "entries",
                "turn_transcript",
                "turn_attempts",
                "scheduled_inputs"
            ]
        )
        .await
        .contains(WAKE),
        "the private wake is never stored in the Session"
    );

    // Wall time still precedes the simulated due instant, so a reload
    // re-arms the slot. Its committed occurrence must not deliver again.
    f.engine.reload_agent(&f.owner, &f.adb).await.unwrap();
    f.fire(&wake.id).await;
    f.settle().await;
    // A new engine over the same state keeps the overdue control unarmed,
    // and startup rediscovery finds the publication already claimed.
    let reopened =
        crate::routine::RoutineEngine::new(f.registry.chaz_peer().clone(), Some(f.hub.clone()))
            .await
            .unwrap();
    reopened.register_agent(&f.owner, &f.adb).await.unwrap();
    assert!(
        reopened
            .current_generation(&f.routine("overdue"))
            .await
            .is_none()
    );
    f.server.discover_scheduled_publications().await;
    f.server.deliver_pending_schedules().await;
    f.settle().await;
    assert_eq!(f.observed().await, (1, 1, 1), "no second delivery");
    assert_eq!(
        session.attempts_for_test().await.len(),
        1,
        "one attempt for one publication"
    );
    f.server.shutdown().await;
}

#[tokio::test]
async fn missed_handoff_slot_at_cold_start_is_not_replayed() {
    let f = timer_fixture().await;
    let fire_at = Utc::now() + chrono::Duration::milliseconds(300);
    f.adb
        .upsert_schedule(crate::agent_db::Schedule::new(
            "downtime",
            Trigger::OneShot { fire_at },
            WAKE,
            crate::agent_db::ScheduleTarget::Pinned {
                session_db_id: f.sid.clone(),
            },
        ))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    // The process comes up after the first slot passed: no cursor, no
    // committed preparation. Catch-up is off.
    f.engine.register_agent(&f.owner, &f.adb).await.unwrap();
    assert!(
        f.engine
            .current_generation(&f.routine("downtime"))
            .await
            .is_none()
    );
    let rows = f.adb.list_schedules().await.unwrap();
    assert_eq!(
        schedule_load::view(&f.adb, &rows, Some(&f.engine)).await,
        [ScheduleLoad::Inactive(
            schedule_load::PASSED_ONE_SHOT.into()
        )]
    );
    f.server.discover_scheduled_publications().await;
    f.server.deliver_pending_schedules().await;
    assert_eq!(f.observed().await, (0, 0, 0));
    assert_eq!(
        f.adb.list_schedules().await.unwrap(),
        rows,
        "nothing rewritten"
    );
    f.server.shutdown().await;
}

#[tokio::test]
async fn stale_pops_and_missing_tokens_cannot_hand_off() {
    let f = timer_fixture().await;
    let wake = f.schedule_once().await;
    f.engine.register_agent(&f.owner, &f.adb).await.unwrap();
    let id = f.routine(&wake.id);

    // Replacement between the heap pop and the later fire_one lookup.
    let popped = f.engine.incarnation_for_test(&id).await.unwrap();
    let mut edited = wake.clone();
    edited.prompt = "replacement".into();
    edited.lifetime = None; // an ordinary edit; the store keeps the lifetime
    f.adb.upsert_schedule(edited).await.unwrap();
    f.engine.reload_agent(&f.owner, &f.adb).await.unwrap();
    assert_eq!(
        f.adb
            .find_schedule(&wake.id)
            .await
            .unwrap()
            .unwrap()
            .lifetime,
        wake.lifetime,
        "an edit retains the lifetime"
    );
    assert_ne!(f.engine.incarnation_for_test(&id).await, Some(popped));
    f.engine.fire_popped_for_test(&id, popped).await;
    assert!(
        f.engine.current_generation(&id).await.is_some(),
        "the replacement stays armed"
    );

    // Removal between pop and lookup.
    let popped = f.engine.incarnation_for_test(&id).await.unwrap();
    f.adb.remove_schedule(&wake.id).await.unwrap();
    f.engine.reload_agent(&f.owner, &f.adb).await.unwrap();
    f.engine.fire_popped_for_test(&id, popped).await;

    // A payload without its clock token, or with a stale one, holds.
    let mut payload = AgentSchedulePayload {
        owner_agent_db_id: f.owner.clone(),
        schedule_id: wake.id.clone(),
        generation: None,
        slot: Some(match wake.trigger {
            Trigger::OneShot { fire_at } => fire_at,
            _ => unreachable!(),
        }),
        revision: None,
        prompt: WAKE.into(),
        target: serde_json::to_value(&wake.target).unwrap(),
        one_shot: true,
    };
    assert!(f.server.schedule_uses_handoff(&payload).await);
    let missing = f.server.hand_off_agent_schedule(payload.clone()).await;
    assert!(
        missing
            .unwrap_err()
            .to_string()
            .contains("no clock generation")
    );
    payload.generation = Some("stale:1".into());
    let stale = f.server.hand_off_agent_schedule(payload).await;
    assert!(stale.unwrap_err().to_string().contains("no longer live"));

    f.settle().await;
    assert_eq!(f.observed().await, (0, 0, 0));
    f.server.shutdown().await;
}

#[tokio::test]
async fn publication_while_the_target_is_busy_waits_for_it_in_order() {
    let f = timer_fixture().await;
    let (beta, beta_db) = seed_agent(&f.server, &f.registry, "beta").await;
    f.server.agents.upsert(
        f.server
            .agents
            .build_from_db_config("beta", &beta_db.read_config().await.unwrap()),
    );
    f.registry
        .attach_agent_to_session(&f.sid, &beta)
        .await
        .unwrap();
    let wake = f.schedule_once().await;
    f.engine.register_agent(&f.owner, &f.adb).await.unwrap();
    f.mock.push_text("beta final");
    f.mock.push_text(MARKER);
    let gate = f.mock.block_next_call();

    // Another Agent's turn owns the target when the slot is handed off.
    f.server
        .sessions
        .lock()
        .await
        .get_mut(&f.sid)
        .unwrap()
        .agent_override = Some("beta".into());
    let mut session = Session::new(ConversationId(f.sid.clone()), f.session_db.clone()).await;
    session
        .add_entry(SessionEntry {
            sender: "user".into(),
            content: "beta chat".into(),
            timestamp: Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), gate.wait_started())
        .await
        .unwrap();
    f.fire(&wake.id).await;
    assert_eq!(
        schedule_state::published(&f.ledger().await)
            .await
            .unwrap()
            .len(),
        1,
        "the clock did not wait for the busy target"
    );
    f.server.deliver_pending_schedules().await;
    assert_eq!(f.mock.recorded_calls().len(), 1, "never joins beta's turn");
    assert!(!f.server.scheduled_pending.lock().await.is_empty());

    gate.release();
    f.settle().await;
    let calls = f.mock.recorded_calls();
    assert_eq!(calls.len(), 2);
    assert!(!format!("{:?}", calls[0].messages).contains(WAKE));
    assert!(
        matches!(calls[1].messages.first(), Some(runtime::RuntimeMessage::System(text)) if text == WAKE)
    );
    assert_eq!(f.observed().await, (2, 1, 1));
    f.server.shutdown().await;
}

/// Startup discovery can precede a Pinned target's ordinary registration.
/// The committed wake waits without opening a runtime or losing its hint.
#[tokio::test]
async fn committed_pinned_wake_waits_for_ordinary_session_registration() {
    let f = timer_fixture().await;
    let permits = f
        .server
        .semaphore
        .clone()
        .try_acquire_many_owned(MAX_CONCURRENT_LLM_CALLS as u32)
        .unwrap();
    let wake = f.schedule_once().await;
    f.engine.register_agent(&f.owner, &f.adb).await.unwrap();
    f.fire(&wake.id).await;
    f.server.deregister_session(&f.sid).await;
    f.server.scheduled_pending.lock().await.clear();
    drop(permits);

    f.server.discover_scheduled_publications().await;
    f.server.deliver_pending_schedules().await;
    assert!(
        !f.server.is_session_open(&f.sid).await,
        "a Pinned wake never opens its target"
    );
    assert_eq!(f.observed().await, (0, 1, 0));
    assert!(
        f.server
            .scheduled_pending
            .lock()
            .await
            .contains_key(&(f.sid.clone(), f.owner.clone())),
        "startup retains the durable publication's hint until ordinary registration"
    );

    f.mock.push_text(MARKER);
    f.server
        .register_session(
            &f.session_db,
            f.server.default_backend.clone(),
            Some("probe-agent".into()),
            None,
        )
        .await
        .unwrap();
    // No human message or explicit delivery pass to wake the processing loop.
    f.settle().await;
    assert_eq!(f.observed().await, (1, 1, 1));
    f.server.shutdown().await;
}

#[tokio::test]
async fn revoked_unclaimed_wake_does_not_block_a_healthy_wake() {
    let f = timer_fixture().await;
    let stale = f.schedule_once().await;
    let mut healthy = stale.clone();
    healthy.id = "healthy".into();
    healthy.lifetime = None;
    f.adb.upsert_schedule(healthy).await.unwrap();
    f.engine.register_agent(&f.owner, &f.adb).await.unwrap();
    let permits = f
        .server
        .semaphore
        .clone()
        .try_acquire_many_owned(MAX_CONCURRENT_LLM_CALLS as u32)
        .unwrap();
    f.fire(&stale.id).await;
    f.fire("healthy").await;
    assert_eq!(f.observed().await, (0, 2, 0));

    let mut revised = stale;
    revised.prompt = "replacement instruction".into();
    f.adb.upsert_schedule(revised).await.unwrap();
    f.mock.push_text(MARKER);
    drop(permits);
    f.server.deliver_pending_schedules().await;
    f.settle().await;
    assert_eq!(f.observed().await, (1, 2, 1));
    let rows = schedule_state::published(&f.ledger().await).await.unwrap();
    assert_eq!(
        rows[0].outcome,
        Some(schedule_state::OccurrenceOutcome::Revoked)
    );
    assert!(matches!(
        rows[1].outcome,
        Some(schedule_state::OccurrenceOutcome::Succeeded { .. })
    ));
    f.server.shutdown().await;
}

/// The scheduled leg of the one-slot Worker join, through the registered
/// handler: with a single free permit the handed-off wake spawns one async
/// Worker and joins its exact committed outcome. The interactive control and
/// the legacy-path leg stay in `worker_capacity_tests`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn handed_off_wake_joins_its_worker_at_one_permit() {
    use crate::session::worker_links::worker_spawns;
    let f = timer_fixture().await;
    f.adb
        .write_config(&crate::agent_db::AgentDbConfig {
            model: Some("test-model".into()),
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
    let agent = f
        .server
        .hydrate_agent_from_db(f.server.agents.get("probe-agent").unwrap())
        .await;
    f.server.agents.upsert(agent);
    let slot = crate::instance::ServerSlot::default();
    slot.set(f.server.clone());
    let child = Arc::new(MockBackend::new());
    f.server.tools.register(crate::tools::SpawnWorker {
        server: slot.clone(),
        backend: BackendManager::with_mock(
            child.clone(),
            crate::security::SecretStore::new(f.registry.chaz_peer().clone()).await,
        ),
        security: crate::test_support::permissive_security(),
    });
    f.server.tools.register(crate::tools::WorkerWait {
        server: slot.clone(),
    });
    let wake = f.schedule_once().await;
    f.engine.register_agent(&f.owner, &f.adb).await.unwrap();

    child.push_text("scheduled worker result");
    f.mock.push_tool_calls([(
        "spawn".into(),
        "spawn_worker".into(),
        serde_json::json!({"name": "helper", "task": "do it", "async": true}).to_string(),
    )]);
    let spawned = f.mock.block_next_call();
    let join = f.mock.block_next_call();
    let reserved = f
        .server
        .semaphore
        .clone()
        .try_acquire_many_owned((MAX_CONCURRENT_LLM_CALLS - 1) as u32)
        .unwrap();

    f.fire(&wake.id).await;
    tokio::time::timeout(std::time::Duration::from_secs(10), spawned.wait_started())
        .await
        .expect("scheduled turn started");
    spawned.release();
    tokio::time::timeout(std::time::Duration::from_secs(10), join.wait_started())
        .await
        .expect("scheduled turn reached its join");
    let links = worker_spawns(&f.session_db).await.unwrap();
    let [link] = links.as_slice() else {
        panic!("one Worker: {links:?}")
    };
    assert!(link.call.request_id.as_str().starts_with("scheduled:"));
    assert_eq!(link.call.agent, "probe-agent");
    f.mock.push_text(MARKER);
    join.release_with(runtime::LLMResponse::ToolCalls {
        content: None,
        tool_calls: vec![runtime::ToolCallRequest {
            id: "join".into(),
            name: "worker_wait".into(),
            arguments: serde_json::json!({
                "session_db_id": link.child_session_id,
                "timeout_seconds": 10
            })
            .to_string(),
        }],
        provider_extra: Default::default(),
        metadata: None,
    });
    f.settle().await;
    let calls = f.mock.recorded_calls();
    let joined = calls
        .last()
        .unwrap()
        .messages
        .iter()
        .find_map(|m| match m {
            runtime::RuntimeMessage::ToolResult { call_id, content } if call_id == "join" => {
                Some(content.clone())
            }
            _ => None,
        })
        .expect("join result is model-visible");
    assert!(
        joined.contains("\"state\":\"completed\"") && joined.contains("scheduled worker result"),
        "{joined}"
    );
    assert_eq!(child.recorded_calls().len(), 1);
    assert_eq!(f.observed().await, (3, 1, 1));
    drop(reserved);
    assert_eq!(
        f.server.semaphore.available_permits(),
        MAX_CONCURRENT_LLM_CALLS
    );
    f.server.shutdown().await;
    slot.clear();
}
