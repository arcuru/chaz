//! Pinned handoff verbs and targeted idle delivery over disposable state.
//! Only the idle runner tests configure an in-process model stub.
use super::*;
use crate::agent_db::ExecutorRef;
use crate::routine::Trigger;
use crate::server::tests::{await_no_processing, seed_agent, server_fixture};
use crate::test_support::MockBackend;

pub(in crate::server) const SENTINEL: &str = "PRIVATE-WAKE-SENTINEL-7f3c";

pub(in crate::server) async fn arm_pinned_fixture(
    server: &Server,
    entry: &crate::hosted_index::DbEntry,
    agent: &AgentDb,
    sid: &str,
    max_fires: Option<u32>,
) -> (Arc<crate::routine::RoutineEngine>, String, DateTime<Utc>) {
    let registry = &server.registry;
    let slot = Utc::now() + chrono::Duration::hours(1);
    let mut schedule = Schedule::new(
        "wake",
        Trigger::OneShot { fire_at: slot },
        SENTINEL,
        ScheduleTarget::Pinned {
            session_db_id: sid.to_owned(),
        },
    );
    schedule.lifetime = Some(uuid::Uuid::new_v4().to_string());
    schedule.max_fires = max_fires;
    agent.upsert_schedule(schedule).await.unwrap();
    let owner = entry.db_id.to_string();
    {
        let mut user = registry.user_for_tests().await;
        crate::executor_db::ensure(&mut user, agent, &entry.pubkey)
            .await
            .unwrap();
    }
    let executor = agent.list_executors().await.unwrap().pop().unwrap();
    schedule_state::select_executor(agent, executor)
        .await
        .unwrap();
    let engine = crate::routine::RoutineEngine::new(registry.chaz_peer().clone(), None)
        .await
        .unwrap();
    engine.register_agent(&owner, agent).await.unwrap();
    server.set_routine_engine(engine.clone());
    let generation = engine
        .current_generation(&crate::routine::schedule_load::agent_routine_id(
            &owner, "wake",
        ))
        .await
        .expect("armed");
    (engine, generation, slot)
}

struct Fixture {
    _instance: eidetica::Instance,
    server: Arc<Server>,
    registry: Arc<crate::session::SessionRegistry>,
    entry: crate::hosted_index::DbEntry,
    agent: AgentDb,
    engine: Arc<crate::routine::RoutineEngine>,
    sid: String,
    owner: String,
    generation: String,
    slot: DateTime<Utc>,
}

#[tokio::test]
async fn armed_generation_cannot_prepare_a_definition_edited_before_reload() {
    let f = Fixture::new(Some(1)).await;
    let original = f.agent.find_schedule("wake").await.unwrap().unwrap();
    let mut changed = original.clone();
    changed.prompt = String::from("edited before the engine was notified");
    f.agent.upsert_schedule(changed).await.unwrap();
    assert!(matches!(f.prepare().await, PinnedHandoff::Held(_)));
    // Reverting the payload does not revive the old definition or its clock.
    f.agent.upsert_schedule(original).await.unwrap();
    assert!(matches!(f.prepare().await, PinnedHandoff::Held(_)));
    assert!(
        schedule_state::published(&f.ledger().await)
            .await
            .unwrap()
            .is_empty()
    );
    f.server.shutdown().await;
}

impl Fixture {
    /// An armed Pinned one-shot with this peer's owned selected Executor.
    async fn new(max_fires: Option<u32>) -> Self {
        Self::with_model(max_fires, None).await
    }

    async fn with_model(max_fires: Option<u32>, model: Option<Arc<MockBackend>>) -> Self {
        let (instance, server, registry) = server_fixture().await;
        let (entry, agent) = seed_agent(&server, &registry, "alpha").await;
        let (_, session_db) = registry.create_session(Some("chat")).await.unwrap();
        let sid = session_db.root_id().to_string();
        registry
            .attach_agent_to_session(&sid, &entry)
            .await
            .unwrap();
        let secrets = crate::security::SecretStore::new(registry.chaz_peer().clone()).await;
        let backend = match model {
            Some(model) => BackendManager::with_mock(model, secrets),
            None => BackendManager::new(&None, secrets),
        };
        server.agents.upsert(
            server
                .agents
                .build_from_db_config("alpha", &agent.read_config().await.unwrap()),
        );
        server
            .register_session(&session_db, backend, Some("alpha".into()), None)
            .await
            .unwrap();
        let owner = entry.db_id.to_string();
        let (engine, generation, slot) =
            arm_pinned_fixture(&server, &entry, &agent, &sid, max_fires).await;
        Self {
            _instance: instance,
            server,
            registry,
            entry,
            agent,
            engine,
            sid,
            owner,
            generation,
            slot,
        }
    }

    async fn prepare(&self) -> PinnedHandoff {
        self.server
            .prepare_pinned_schedule(&self.owner, "wake", &self.generation, self.slot)
            .await
            .unwrap()
    }

    async fn publish(&self, reference: &ScheduleReference) -> PinnedHandoff {
        self.server
            .publish_pinned_schedule(reference, &self.generation)
            .await
            .unwrap()
    }

    /// Freshly opened ledger handle.
    async fn ledger(&self) -> eidetica::Database {
        let executor = schedule_state::selected_executor(&self.agent)
            .await
            .unwrap();
        self.registry
            .open_scheduling_writer(&self.agent, &executor, &self.entry.pubkey)
            .await
            .unwrap()
    }

    /// Freshly opened target Session.
    async fn session(&self) -> Session {
        let (conversation, db) = self.registry.open_session(&self.sid).await.unwrap();
        Session::new(conversation, db).await
    }

    async fn deliver(&self, reference: &ScheduleReference) -> anyhow::Result<Option<String>> {
        self.server
            .deliver_idle_schedule(&self.sid, reference)
            .await
    }

    async fn schedule(&self) -> Schedule {
        self.agent.find_schedule("wake").await.unwrap().unwrap()
    }

    /// Ordinary selection and `/retry` inputs in the target Session.
    async fn runnable(&self) -> (usize, usize) {
        let queued = self
            .session()
            .await
            .turn_requests(|name| name == "alpha", &Default::default())
            .await
            .unwrap()
            .len();
        let retryable = self
            .server
            .interrupted_turns(&self.sid)
            .await
            .unwrap()
            .len();
        (queued, retryable)
    }

    async fn acks(&self) -> usize {
        self.session()
            .await
            .entries()
            .iter()
            .filter(|entry| entry.entry_type == EntryType::Ack)
            .count()
    }

    async fn clear_selection(&self) {
        let txn = self.agent.database().new_transaction().await.unwrap();
        let store = txn
            .get_store::<eidetica::store::Table<serde_json::Value>>(
                schedule_state::SCHEDULING_EXECUTOR_STORE,
            )
            .await
            .unwrap();
        for (key, _) in store.search(|_| true).await.unwrap() {
            store.delete(&key).await.unwrap();
        }
        txn.commit().await.unwrap();
    }
}

/// Serialized rows of the named stores, for private-text scans.
pub(in crate::server) async fn raw_schedule_test_rows(
    db: &eidetica::Database,
    stores: &[&str],
) -> String {
    let txn = db.new_transaction().await.unwrap();
    let mut out = String::new();
    for store in stores {
        let rows = txn
            .get_store::<eidetica::store::Table<serde_json::Value>>(*store)
            .await
            .unwrap()
            .search(|_| true)
            .await
            .unwrap();
        out.push_str(&serde_json::to_string(&rows).unwrap());
    }
    out
}

fn prepared(handoff: PinnedHandoff) -> ScheduleReference {
    match handoff {
        PinnedHandoff::Prepared(reference) => reference,
        other => panic!("expected preparation, got {other:?}"),
    }
}

fn published(handoff: PinnedHandoff) -> Occurrence {
    match handoff {
        PinnedHandoff::Published(occurrence) => occurrence,
        other => panic!("expected publication, got {other:?}"),
    }
}

/// Drop the reply after each commit and retry over reopened handles: one
/// reservation, one anchor, nothing runnable before publication, and exactly
/// one fire after it. `max_fires: 1` makes this the last slot, so every retry
/// also proves the occurrence's own reservation is recognized.
#[tokio::test]
async fn lost_acks_read_back_one_identity_and_publish_once() {
    let f = Fixture::new(Some(1)).await;
    // The selection moves this Agent to the handoff format: the legacy
    // standalone path never runs its schedules again.
    assert_eq!(
        crate::routine::schedule_load::read_format(&f.agent).await,
        crate::routine::schedule_load::ScheduleFormat::Handoff
    );

    // The Executor reservation commits but its reply is lost before the
    // Session write.
    let lost = match schedule_state::reserve(
        &f.ledger().await,
        &f.owner,
        &f.schedule().await,
        f.slot,
        Utc::now(),
    )
    .await
    .unwrap()
    {
        Reservation::Open(occurrence) => occurrence.reference,
        other => panic!("{other:?}"),
    };
    assert_eq!(f.acks().await, 0);

    let reference = prepared(f.prepare().await);
    assert_eq!(reference, lost, "same reservation and delivery ID");
    let anchor = f.session().await.schedule_input(&reference).await.unwrap();
    // The Session commit's reply is lost too.
    assert_eq!(prepared(f.prepare().await), reference);
    assert_eq!(
        f.session().await.schedule_input(&reference).await.unwrap(),
        anchor,
        "same anchor"
    );
    assert!(anchor.is_some());
    assert_eq!(f.acks().await, 1);
    assert_eq!(f.runnable().await, (0, 0), "inert before publication");
    assert!(
        schedule_state::published(&f.ledger().await)
            .await
            .unwrap()
            .is_empty()
    );

    let first = published(f.publish(&reference).await);
    // The publication's reply is lost; neither retry publishes again.
    assert_eq!(published(f.publish(&reference).await), first);
    assert_eq!(published(f.prepare().await), first);
    let fires = schedule_state::published(&f.ledger().await).await.unwrap();
    assert_eq!(fires, vec![first.clone()], "exactly one fire");
    let link = first.publication.unwrap();
    assert_eq!(link.session_db_id, f.sid);
    assert_eq!(Some(link.request_id), anchor.map(|a| a.request_id));
    assert_eq!(link.order, 1);
    assert_eq!(f.acks().await, 1);
    // Delivery belongs to a later runner, never ordinary selection or /retry.
    assert_eq!(f.runnable().await, (0, 0));

    // The private prompt never leaves the Agent definition (where the same
    // scan does find it).
    assert!(
        raw_schedule_test_rows(f.agent.database(), &["schedules"])
            .await
            .contains(SENTINEL)
    );
    let session = f.session().await;
    assert!(
        !session
            .entries()
            .iter()
            .any(|entry| entry.content.contains(SENTINEL))
    );
    assert!(
        !raw_schedule_test_rows(session.database(), &["entries", "scheduled_inputs"])
            .await
            .contains(SENTINEL)
    );
    assert!(
        !raw_schedule_test_rows(
            &f.ledger().await,
            &[
                "schedule_occurrences",
                "schedule_consumed_slots",
                "schedule_publication_order",
            ],
        )
        .await
        .contains(SENTINEL)
    );

    // A later edit does not undo a publication that won the boundary.
    let mut schedule = f.schedule().await;
    schedule.enabled = false;
    f.agent.upsert_schedule(schedule).await.unwrap();
    assert_eq!(published(f.publish(&reference).await), fires[0]);
    assert_eq!(
        schedule_state::published(&f.ledger().await).await.unwrap(),
        fires
    );
}

/// A definition that is replaced, disabled, removed, recreated or loses its
/// clock generation after preparation cannot publish or consume the slot.
#[tokio::test]
async fn changes_between_the_two_guards_cannot_publish() {
    for case in ["replace", "disable", "remove", "recreate", "generation"] {
        let f = Fixture::new(None).await;
        let reference = prepared(f.prepare().await);
        let mut schedule = f.schedule().await;
        match case {
            "replace" => {
                schedule.prompt = "edited".into();
                f.agent.upsert_schedule(schedule).await.unwrap();
            }
            "disable" => {
                schedule.enabled = false;
                f.agent.upsert_schedule(schedule).await.unwrap();
            }
            "remove" => {
                f.agent.remove_schedule("wake").await.unwrap();
            }
            "recreate" => {
                // Same ID and text, new lifetime.
                schedule.lifetime = Some(uuid::Uuid::new_v4().to_string());
                f.agent.remove_schedule("wake").await.unwrap();
                f.agent.upsert_schedule(schedule).await.unwrap();
            }
            _ => f.engine.deregister_agent(&f.owner).await,
        }
        assert!(
            matches!(f.publish(&reference).await, PinnedHandoff::Held(_)),
            "{case}"
        );
        let ledger = f.ledger().await;
        assert!(
            schedule_state::published(&ledger).await.unwrap().is_empty(),
            "{case}"
        );
        let unpublished = schedule_state::occurrence(&ledger, &reference)
            .await
            .unwrap()
            .unwrap();
        assert!(unpublished.publication.is_none(), "{case}");
        assert_eq!(f.runnable().await, (0, 0), "{case}");
    }
}

/// Queue a local edit and publication on the same Agent boundary, in that
/// order. The old generation is still live; the committed edit itself has to
/// defeat the pending publication, even when it uses a separately opened DB.
#[tokio::test]
async fn queued_disable_wins_over_pending_publication() {
    let f = Fixture::new(Some(1)).await;
    let reference = prepared(f.prepare().await);
    let ledger = f.ledger().await;
    let before = ledger.snapshot().await.unwrap();
    let editor = f
        .registry
        .open_agent_db(&f.entry.db_id, Some(&f.entry.pubkey))
        .await
        .unwrap()
        .unwrap();
    let mut schedule = f.schedule().await;
    schedule.enabled = false;

    let gate = AgentDb::lock_schedule_mutations(&f.entry.db_id).await;
    let edit = editor.upsert_schedule(schedule);
    let publish = f.publish(&reference);
    tokio::pin!(edit, publish);
    // Tokio's mutex queues waiters in poll order. Neither can commit yet.
    assert!(futures::poll!(&mut edit).is_pending());
    assert!(futures::poll!(&mut publish).is_pending());
    drop(gate);
    let (edit, handoff) = tokio::join!(edit, publish);
    edit.unwrap();

    assert!(!f.schedule().await.enabled);
    assert!(
        matches!(&handoff, PinnedHandoff::Held(reason) if reason.contains("disabled")),
        "{handoff:?}"
    );
    assert!(schedule_state::published(&ledger).await.unwrap().is_empty());
    assert_eq!(
        ledger.snapshot().await.unwrap(),
        before,
        "no slot consumption or other ledger write"
    );
}

/// Pinned routes to the Session's home. Without demonstrable existing write
/// authority on that peer the result is a hold with no target or ledger
/// write, never a repin, copied key, reattachment or replacement Executor.
#[tokio::test]
async fn split_homes_hold_without_existing_ledger_authority() {
    // With authority: the Agent's own home is elsewhere, but this peer is
    // the Session's home and owns the selected Executor.
    let f = Fixture::new(None).await;
    let other = f.registry.new_ephemeral_key("other-peer").await.unwrap();
    crate::db_kind::write_agent_home_pubkey(f.agent.database(), &other)
        .await
        .unwrap();
    prepared(f.prepare().await);

    for case in [
        "session-home",
        "foreign-executor",
        "conflicting",
        "unselected",
    ] {
        let f = Fixture::new(None).await;
        let other = f.registry.new_ephemeral_key("other-peer").await.unwrap();
        let ledger = f.ledger().await;
        let before = ledger.snapshot().await.unwrap();
        let executors = f.agent.list_executors().await.unwrap();
        match case {
            "session-home" => {
                let (_, db) = f.registry.open_session(&f.sid).await.unwrap();
                crate::session::update_meta_on_db(&db, |meta| {
                    meta.agents[0].home_pubkey = Some(other.to_string());
                })
                .await
                .unwrap();
            }
            "foreign-executor" | "conflicting" => {
                let foreign = ExecutorRef {
                    peer_pubkey: other.to_string(),
                    db_id: executors[0].db_id.clone(),
                };
                if case == "foreign-executor" {
                    f.clear_selection().await;
                }
                schedule_state::select_executor(&f.agent, foreign)
                    .await
                    .unwrap();
            }
            _ => f.clear_selection().await,
        }
        assert!(
            matches!(f.prepare().await, PinnedHandoff::Held(_)),
            "{case}"
        );
        assert_eq!(f.acks().await, 0, "{case}");
        assert_eq!(ledger.snapshot().await.unwrap(), before, "{case}");
        assert_eq!(f.agent.list_executors().await.unwrap(), executors, "{case}");
    }
}

#[tokio::test]
async fn idle_schedule_uses_one_ordinary_attempt_after_capacity() {
    let model = Arc::new(MockBackend::new());
    model.push_text("scheduled final");
    let f = Fixture::with_model(Some(1), Some(model.clone())).await;
    let reference = prepared(f.prepare().await);
    assert!(
        f.deliver(&reference)
            .await
            .unwrap_err()
            .to_string()
            .contains("no committed publication")
    );
    assert!(f.session().await.attempts_for_test().await.is_empty());
    let fire = published(f.publish(&reference).await);
    let request = fire.publication.unwrap().request_id;
    // Simulate an unrelated running turn occupying the last permit.
    let hold = f
        .server
        .semaphore
        .clone()
        .try_acquire_many_owned(f.server.semaphore.available_permits().try_into().unwrap())
        .unwrap();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(2), f.deliver(&reference))
            .await
            .expect("idle admission must not wait for capacity")
            .unwrap(),
        None
    );
    assert!(f.session().await.attempts_for_test().await.is_empty());
    assert!(model.recorded_calls().is_empty());
    assert_eq!(f.runnable().await, (0, 0));
    drop(hold);

    // The current generic route is not the authority for this wake.
    f.server
        .sessions
        .lock()
        .await
        .get_mut(&f.sid)
        .unwrap()
        .agent_override = Some("other-agent".into());
    let attempt_id = f.deliver(&reference).await.unwrap().unwrap();
    await_no_processing(&f.server, &f.sid).await;
    assert_eq!(f.deliver(&reference).await.unwrap(), None);
    let reopened = f.session().await;
    let attempts = reopened.attempts_for_test().await;
    assert_eq!(attempts.len(), 1);
    let attempt = &attempts[0];
    assert_eq!(attempt.attempt_id, attempt_id);
    assert_eq!(attempt.request_id, request);
    assert_eq!(attempt.status, crate::session::TurnAttemptStatus::Completed);
    let calls = model.recorded_calls();
    assert_eq!(calls.len(), 1, "entries: {:?}", reopened.entries());
    assert!(
        matches!(calls[0].messages.first(), Some(runtime::RuntimeMessage::System(wake)) if wake == SENTINEL)
    );
    assert!(
        reopened
            .entries()
            .iter()
            .any(|e| e.sender == "alpha" && e.content == "scheduled final")
    );
    assert!(
        !raw_schedule_test_rows(
            reopened.database(),
            &[
                "entries",
                "turn_transcript",
                "turn_attempts",
                "scheduled_inputs"
            ]
        )
        .await
        .contains(SENTINEL)
    );
    assert!(
        !serde_json::to_string(&reopened.try_read_meta().await.unwrap())
            .unwrap()
            .contains(SENTINEL)
    );
    assert!(
        reopened
            .latest_job_wait_checkpoint(&attempt_id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(f.runnable().await, (0, 0));
}

#[tokio::test]
async fn busy_schedule_refuses_wrong_agent_and_closed_input_before_idle_delivery() {
    use crate::session::TurnAttemptStatus;

    let model = Arc::new(MockBackend::new());
    model.push_text("beta final");
    model.push_text("alpha final");
    model.push_text("idle final");
    let beta_gate = model.block_next_call();
    let alpha_gate = model.block_next_call();
    let f = Fixture::with_model(Some(1), Some(model.clone())).await;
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
    let reference = prepared(f.prepare().await);
    published(f.publish(&reference).await);

    for (name, gate) in [("beta", beta_gate), ("alpha", alpha_gate)] {
        f.server
            .sessions
            .lock()
            .await
            .get_mut(&f.sid)
            .unwrap()
            .agent_override = Some(name.into());
        let mut session = f.session().await;
        session
            .add_entry(SessionEntry {
                sender: "user".into(),
                content: format!("{name} chat"),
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
        let (attempt, binding) = {
            let turns = f.server.turns.lock().await;
            let turn = &turns[&f.sid];
            assert_eq!(turn.schedule_agent.as_ref().unwrap().display_name, name);
            (turn.attempt.attempt_id.clone(), turn.input_binding.clone())
        };
        if name == "alpha" {
            // Exercise a late publication while the same turn is still
            // resident but its durable close already committed.
            let _guard = binding.lock().await;
            assert!(
                crate::session::steering::input_boundary(session.database(), &attempt, 1, true)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
        assert_eq!(
            f.server
                .bind_busy_schedule_input(&f.sid, &reference)
                .await
                .unwrap(),
            None
        );
        assert_eq!(f.deliver(&reference).await.unwrap(), None);
        assert!(
            f.session()
                .await
                .scheduled_binding(&reference)
                .await
                .unwrap()
                .is_none()
        );
        gate.release();
        await_no_processing(&f.server, &f.sid).await;
    }
    let idle = f.deliver(&reference).await.unwrap().unwrap();
    await_no_processing(&f.server, &f.sid).await;
    let session = f.session().await;
    let attempts = session.attempts_for_test().await;
    assert_eq!(attempts.len(), 3);
    assert!(
        attempts
            .iter()
            .all(|attempt| attempt.status == TurnAttemptStatus::Completed)
    );
    assert!(attempts.iter().any(|attempt| attempt.attempt_id == idle));
    let calls = model.recorded_calls();
    assert_eq!(calls.len(), 3);
    assert!(!format!("{:?} {:?}", calls[0].messages, calls[1].messages).contains(SENTINEL));
    assert!(
        matches!(&calls[2].messages[0], runtime::RuntimeMessage::System(text) if text == SENTINEL)
    );
}

#[tokio::test]
async fn idle_schedule_cancel_releases_the_runner_without_rebinding() {
    let model = Arc::new(MockBackend::new());
    model.push_text("this response should be cancelled");
    let gate = model.block_next_call();
    let f = Fixture::with_model(Some(1), Some(model.clone())).await;
    let reference = prepared(f.prepare().await);
    published(f.publish(&reference).await);
    let attempt_id = f.deliver(&reference).await.unwrap().unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), gate.wait_started())
        .await
        .unwrap();
    assert!(f.server.turns.lock().await[&f.sid].cancel.cancel());
    await_no_processing(&f.server, &f.sid).await;
    assert!(f.server.turns.lock().await.get(&f.sid).is_none());
    assert!(!f.server.live_attempts.lock().await.contains(&attempt_id));
    assert_eq!(
        f.server.semaphore.available_permits(),
        MAX_CONCURRENT_LLM_CALLS
    );
    let reopened = f.session().await;
    assert!(
        reopened
            .entries()
            .iter()
            .any(|e| e.content == TURN_STOPPED_MESSAGE)
    );
    assert_eq!(f.deliver(&reference).await.unwrap(), None);
    assert_eq!(model.recorded_calls().len(), 1);
    assert_eq!(reopened.attempts_for_test().await.len(), 1);
}

#[tokio::test]
async fn idle_schedule_transcript_failure_after_tool_does_not_replay() {
    use crate::tool::{Tool, ToolContext, ToolDescriptor, ToolError};
    use serde_json::{Value, json};

    struct Effect(Arc<AtomicUsize>);
    impl Tool for Effect {
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                name: "effect".into(),
                description: "records a simulated effect".into(),
                parameters: json!({"type":"object"}),
            }
        }
        fn execute<'a>(
            &'a self,
            _: Value,
            _: &'a ToolContext,
        ) -> Pin<Box<dyn Future<Output = Result<String, ToolError>> + Send + 'a>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok("effect happened".into()) })
        }
    }
    let model = Arc::new(MockBackend::new());
    model.push_tool_calls([("call".into(), "effect".into(), "{}".into())]);
    model.push_text("must not run");
    let f = Fixture::with_model(Some(1), Some(model.clone())).await;
    let effects = Arc::new(AtomicUsize::new(0));
    f.server.tools.register(Effect(effects.clone()));
    let reference = prepared(f.prepare().await);
    published(f.publish(&reference).await);
    // The private dispatch reference and then the paired response commit;
    // fail the write that would record the following tool result.
    f.server.fail_transcript_after(2);
    let id = f.deliver(&reference).await.unwrap().unwrap();
    await_no_processing(&f.server, &f.sid).await;
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    let reopened = f.session().await;
    let attempts = reopened.attempts_for_test().await;
    assert_eq!(attempts.len(), 1);
    assert_eq!(
        attempts[0].status,
        crate::session::TurnAttemptStatus::Started
    );
    assert_eq!(reopened.turn_transcript(&id).await.unwrap().len(), 2);
    assert!(
        matches!(
            reopened.pinned_schedule_outcome(&reference).await.unwrap(),
            Some(schedule_state::OccurrenceOutcome::Succeeded { attempt_id }) if attempt_id == id
        ),
        "Pinned inclusion is independent of the containing attempt's terminal result"
    );
    assert!(
        !reopened
            .entries()
            .iter()
            .any(|e| e.entry_type == EntryType::Message)
    );
    assert_eq!(f.runnable().await, (0, 0));
    assert_eq!(f.deliver(&reference).await.unwrap(), None);
    assert_eq!(model.recorded_calls().len(), 1);
}
