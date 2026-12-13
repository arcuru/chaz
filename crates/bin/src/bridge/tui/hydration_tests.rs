//! Synthetic read amplification controls; no models or production state.
use super::super::activity_backend::counting_eidetica;
use super::*;
use eidetica::store::Table;

async fn seed(user: &mut eidetica::AccountSession, history: usize) -> eidetica::Database {
    let key = user.get_default_key().unwrap();
    let db = user
        .create_database(eidetica::crdt::Doc::new(), &key)
        .await
        .unwrap();
    let txn = db.new_transaction().await.unwrap();
    let entries = txn
        .get_store::<Table<SessionEntry>>("entries")
        .await
        .unwrap();
    for n in 0..history {
        entries
            .set(
                format!("row-{n:05}"),
                SessionEntry {
                    sender: "user".into(),
                    content: format!("synthetic transcript row {n}"),
                    timestamp: chrono::Utc::now(),
                    entry_type: EntryType::Message,
                    metadata: None,
                    routing: None,
                },
            )
            .await
            .unwrap();
    }
    txn.commit().await.unwrap();
    db
}

#[tokio::test]
async fn hydration_one_transcript_per_rebuild() {
    let (_owner, mut user, reads) = counting_eidetica().await;
    let db = seed(&mut user, 1024).await;
    // Warm native materialization so resolutions are distinguished from raw I/O.
    load_session_snapshot("fixture", db.clone()).await.unwrap();
    let before = reads.tables();
    let raw = reads.count();
    let loaded = load_session_snapshot("fixture", db).await.unwrap();
    let after = reads.tables();
    let entries =
        after.get("entries").copied().unwrap_or(0) - before.get("entries").copied().unwrap_or(0);
    eprintln!(
        "HYDRATION session history=1024 transcript_resolutions={entries} raw_entry_gets={} before={before:?} after={after:?}",
        reads.count() - raw
    );
    assert_eq!(loaded.entries.len(), 1024);
    assert_eq!(
        entries, 1,
        "one rebuild must hydrate the transcript only once"
    );
}

#[tokio::test]
async fn hydration_component_observation_many_tabs() {
    let (_owner, mut user, reads) = counting_eidetica().await;
    let mut dbs = Vec::new();
    for _ in 0..16 {
        dbs.push(seed(&mut user, 1024).await);
    }
    for db in &dbs {
        load_session_snapshot("fixture", db.clone()).await.unwrap();
    }
    let before = reads.tables();
    let raw = reads.count();
    for db in &dbs {
        load_session_snapshot("fixture", db.clone()).await.unwrap();
    }
    let after = reads.tables();
    let delta: std::collections::BTreeMap<_, _> = after
        .into_iter()
        .map(|(key, n)| {
            let count = n - before.get(&key).copied().unwrap_or(0);
            (key, count)
        })
        .collect();
    eprintln!(
        "HYDRATION embedded tabs=16 history=1024 rebuilds=16 raw_entry_gets={} store_resolutions={delta:?}",
        reads.count() - raw
    );
    assert!(delta["entries"] >= 16, "detecting transcript control");
}

use super::tests::{resolved, tab};
use chaz_core::session::jobs::{JobState, StagedAgentDefinition};
use std::{sync::atomic::AtomicUsize, time::Duration};
use tokio::sync::watch;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hydration_service_rpc_counts_and_unchanged_views() {
    use eidetica::service::{
        ServiceServer,
        protocol::{ServiceRequest, read_frame, write_frame},
    };
    let (owner, mut user, reads) = counting_eidetica().await;
    let mut dbs = Vec::new();
    for _ in 0..16 {
        dbs.push(seed(&mut user, 1024).await);
    }
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("owner.sock");
    let proxy_socket = dir.path().join("proxy.sock");
    let service = ServiceServer::bind(owner, &socket).await.unwrap();
    let (shutdown, receiver) = watch::channel(());
    let service_task = tokio::spawn(service.run(receiver));
    let listener = tokio::net::UnixListener::bind(&proxy_socket).unwrap();
    let rpcs = Arc::new(AtomicUsize::new(0));
    let proxy = tokio::spawn({
        let rpcs = rpcs.clone();
        async move {
            let (client, _) = listener.accept().await.unwrap();
            let service = tokio::net::UnixStream::connect(socket).await.unwrap();
            let (mut input, mut output) = client.into_split();
            let (mut replies, mut requests) = service.into_split();
            let upstream = async {
                while let Some(frame) = read_frame::<_, serde_json::Value>(&mut input)
                    .await
                    .unwrap()
                {
                    if let Ok(ServiceRequest::AuthenticatedDb(_)) =
                        serde_json::from_value(frame.clone())
                    {
                        rpcs.fetch_add(1, Ordering::SeqCst);
                    }
                    write_frame(&mut requests, &frame).await.unwrap();
                }
            };
            let downstream = async {
                let _ = tokio::io::copy(&mut replies, &mut output).await;
            };
            tokio::select! { _ = upstream => {}, _ = downstream => {} }
        }
    });
    let client = eidetica::Instance::connect(format!("unix://{}", proxy_socket.display()))
        .await
        .unwrap();
    let user = client.login_account("test", "test-password").await.unwrap();
    let mut app = App::hub(HashSet::new());
    for db in &dbs {
        let remote = user.open_database(db.root_id()).await.unwrap();
        app.push_tab(tab(&db.root_id().to_string(), remote));
    }
    // Warm the transcripts under test before auxiliary views can fill the
    // per-login cache budget. This counts warm reads, not cache capacity.
    for tab in &app.tabs {
        let db = &tab.session_db;
        let snapshot = db.snapshot().await.unwrap();
        let entries = Session::entries_at_snapshot(db, &snapshot).await.unwrap();
        assert_eq!(entries.len(), 1024);
    }
    let (tx, inbox) = presentation::channel();
    let before = rpcs.load(Ordering::SeqCst);
    let tables = reads.tables();
    for i in 0..app.tabs.len() {
        app.tabs[i].live.observation = Some(
            jobs::observe(&app.tabs[i].session_db, tx.clone(), false)
                .await
                .unwrap(),
        );
        apply_next(&mut app, &inbox).await;
    }
    let entries = reads.tables()["entries"] - tables["entries"];
    eprintln!(
        "HYDRATION service tabs=16 history=1024 candidate_rebuild_db_rpcs={} transcript_resolutions={entries}",
        rpcs.load(Ordering::SeqCst) - before
    );
    assert_eq!(entries, 16);
    let before = rpcs.load(Ordering::SeqCst);
    let tables = reads.tables();
    for _ in 0..10 {
        age_activity(&mut app, chrono::Utc::now());
        age_steering(&mut app, chrono::Utc::now());
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!apply_pending(&mut app));
    let after = reads.tables();
    assert_eq!(
        rpcs.load(Ordering::SeqCst),
        before,
        "quiet tabs must not poll the service"
    );
    for store in [
        "entries",
        "call_telemetry",
        "turn_transcript",
        "turn_attempts",
        "turn_activity",
    ] {
        assert_eq!(after[store], tables[store], "unchanged {store}");
    }
    drop(app);
    proxy.abort();
    let _ = proxy.await;
    drop(shutdown);
    service_task.await.unwrap().unwrap();
}

async fn started_job(db: &eidetica::Database) -> (Session, chaz_core::session::TurnAttempt) {
    use chaz_core::session::EntryType;
    let mut session = Session::try_new(
        chaz_core::types::ConversationId(db.root_id().to_string()),
        db.clone(),
    )
    .await
    .unwrap();
    let directive = SessionEntry {
        sender: "parent".into(),
        content: "synthetic job".into(),
        timestamp: chrono::Utc::now(),
        entry_type: EntryType::Directive,
        metadata: None,
        routing: None,
    };
    session.add_entry(directive).await.unwrap();
    let request = session.entries_with_ids().last().unwrap().0.clone();
    let definition = StagedAgentDefinition {
        target: "fixture".into(),
        task: "synthetic job".into(),
        executor_pubkey: "fixture".into(),
        call_depth: 0,
        max_call_depth: 1,
        allowed_tools: vec![],
        tool_ceilings: Default::default(),
        capability_ceiling: Default::default(),
    };
    let txn = db.new_transaction().await.unwrap();
    txn.get_store::<eidetica::store::DocStore>("job_acceptance").await.unwrap().set_string("v1",serde_json::json!({"parent_id":"fixture","definition":definition,"directive_id":request.as_str()}).to_string()).await.unwrap();
    txn.commit().await.unwrap();
    let attempt = session.start_turn_attempt(request).await.unwrap();
    (session, attempt)
}

#[tokio::test]
async fn hydration_job_ticks_skip_transcript_and_telemetry_but_age_and_observe_changes() {
    let (_owner, mut user, reads) = counting_eidetica().await;
    let db = seed(&mut user, 1024).await;
    let (mut session, attempt) = started_job(&db).await;
    let id = db.root_id().to_string();
    let mut job_tab = tab(&id, db.clone());
    job_tab.job = Some(jobs::JobTab {
        state: None,
        details: false,
    });
    let mut app = App::new(HashSet::new(), job_tab);
    let (tx, inbox) = presentation::channel();
    install_watch(&mut app, &tx).await;
    apply_next(&mut app, &inbox).await;
    assert!(matches!(
        app.active().job.as_ref().unwrap().state,
        Some(JobState::StartedUnknown {
            activity_recent: true,
            ..
        })
    ));
    let before = reads.tables();
    let activity_reads = reads.activity_tables();
    for _ in 0..10 {
        age_activity(&mut app, chrono::Utc::now());
        age_steering(&mut app, chrono::Utc::now());
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!apply_pending(&mut app));
    let after = reads.tables();
    for store in [
        "entries",
        "call_telemetry",
        "turn_transcript",
        "turn_attempts",
        "turn_activity",
    ] {
        assert_eq!(
            after[store], before[store],
            "unchanged job tick read {store}"
        );
    }
    assert!(age_steering(
        &mut app,
        attempt.started_at + chrono::Duration::seconds(45)
    ));
    assert_eq!(app.active().active_turns, 0);
    assert_eq!(
        reads.activity_tables(),
        activity_reads,
        "quiet Job performed activity I/O"
    );
    assert!(matches!(
        app.active().job.as_ref().unwrap().state,
        Some(JobState::StartedUnknown {
            activity_recent: false,
            ..
        })
    ));
    assert_eq!(reads.tables(), after, "expiry performs no storage I/O");
    // A real change still performs exactly one transcript hydration.
    let before = reads.tables();
    session
        .update_meta(|m| m.name = Some("renamed job".into()))
        .await
        .unwrap();
    apply_next(&mut app, &inbox).await;
    assert_eq!(reads.tables()["entries"] - before["entries"], 1);
    assert_eq!(app.active().session_name.as_deref(), Some("renamed job"));
    session.complete_turn_attempt(&attempt, None).await.unwrap();
    apply_next(&mut app, &inbox).await;
    assert!(matches!(
        app.active().job.as_ref().unwrap().state,
        Some(JobState::Succeeded { .. })
    ));
}

#[tokio::test]
async fn hydration_failure_keeps_last_good_but_applies_readable_activity_then_recovers() {
    use chaz_core::session::TurnRequestId;
    use eidetica::store::DocStore;
    let (_owner, mut user, _) = counting_eidetica().await;
    let db = seed(&mut user, 8).await;
    let id = db.root_id().to_string();
    let mut session = Session::try_new(chaz_core::types::ConversationId(id.clone()), db.clone())
        .await
        .unwrap();
    let attempt = session
        .start_turn_attempt(TurnRequestId::parse("active"))
        .await
        .unwrap();
    let mut app = App::new(HashSet::new(), tab(&id, db.clone()));
    let (tx, inbox) = presentation::channel();
    install_watch(&mut app, &tx).await;
    apply_next(&mut app, &inbox).await;
    assert!(app.active().live.covered.is_some());
    assert_eq!(app.active().active_turns, 1);
    let write_meta = async |payload: &str| {
        let txn = db.new_transaction().await.unwrap();
        txn.get_store::<DocStore>("meta")
            .await
            .unwrap()
            .set_string("agents", payload)
            .await
            .unwrap();
        txn.commit().await.unwrap();
    };
    write_meta("malformed-json").await;
    apply_next(&mut app, &inbox).await;
    assert!(app.active().live.covered.is_none());
    assert!(app.active().live.error.is_some());
    assert_eq!(app.active().entries.len(), 8);
    assert_eq!(app.active().active_turns, 1);
    session.complete_turn_attempt(&attempt, None).await.unwrap();
    apply_next(&mut app, &inbox).await;
    assert_eq!(
        app.active().active_turns,
        0,
        "failed transcript hid completion"
    );
    assert!(app.active().live.error.is_some());
    write_meta("[]").await;
    apply_next(&mut app, &inbox).await;
    assert!(app.active().live.error.is_none());
    assert_eq!(
        app.active().live.covered.as_ref(),
        Some(&db.snapshot().await.unwrap())
    );
}

#[tokio::test]
async fn checklist_partial_hydration_tracks_coverage_and_recovers() {
    use chaz_core::{
        agent::AgentRegistry,
        extension::{ExtensionHub, ExtensionOutput, write_extension_outputs},
        hosted_index::HostedIndex,
        mcp::McpRegistry,
        security::{LeakDetector, LeakPolicy, SecretStore, SecurityContext},
        session::{
            SessionRegistry,
            steps::{Step, StepStatus},
        },
        tool::{ToolPolicyRegistry, ToolRegistry},
        tool_host::NativeToolHost,
    };
    use eidetica::{Instance, NewAccount, backend::database::InMemory, store::DocStore};
    use std::collections::BTreeMap;

    let (instance, user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("steps-hydration", "test-password"),
    )
    .await
    .unwrap();
    let agents = Arc::new(AgentRegistry::default());
    let registry = Arc::new(
        SessionRegistry::new(instance.clone(), user, agents.clone())
            .await
            .unwrap(),
    );
    let backend = BackendManager::new(&None, SecretStore::new(registry.chaz_peer().clone()).await);
    let mcp = Arc::new(McpRegistry::new());
    let server = Server::new(
        registry.clone(),
        agents,
        HostedIndex::empty("agent"),
        HostedIndex::empty("bank"),
        HostedIndex::empty("skill_bank"),
        Arc::new(ToolRegistry::new()),
        Arc::new(ToolPolicyRegistry::empty()),
        SecurityContext {
            leak_detector: LeakDetector::new(LeakPolicy::default()),
            auto_approved_tools: HashSet::new(),
            approval_callback: None,
        },
        HashMap::new(),
        Default::default(),
        Arc::new(NativeToolHost::new()),
        Arc::new(ExtensionHub::new()),
        backend.clone(),
        mcp,
        None,
    );
    let (session_id, db) = registry.create_session(Some("steps-test")).await.unwrap();
    let id = session_id.to_string();
    let mut session = Session::try_new(session_id, db.clone()).await.unwrap();
    session
        .add_entry(SessionEntry {
            sender: "user".into(),
            content: "hello".into(),
            timestamp: chrono::Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    write_extension_outputs(
        &db,
        &BTreeMap::from([(
            "core".into(),
            ExtensionOutput {
                status: BTreeMap::from([("fixture".into(), "healthy".into())]),
            },
        )]),
    )
    .await
    .unwrap();
    let write_steps = async |payload: &str| {
        let txn = db.new_transaction().await.unwrap();
        txn.get_store::<DocStore>("step_checklist")
            .await
            .unwrap()
            .set_string("value", payload)
            .await
            .unwrap();
        txn.commit().await.unwrap();
    };

    // Corrupt checklist on initial open: transcript/status still hydrate, but
    // tab_from_snapshot must not mark a partial initial read as covered.
    write_steps("malformed-json").await;
    let initial_tab = build_tab(&server, &backend, db.clone(), id.clone())
        .await
        .unwrap();
    assert_eq!(initial_tab.entries.len(), 1);
    assert_eq!(initial_tab.live.status_segments, ["healthy"]);
    assert!(initial_tab.live.steps.is_empty());
    assert!(initial_tab.live.error.is_some());
    assert!(
        initial_tab.live.covered.is_none(),
        "initial tab with failed checklist read must not be marked covered"
    );

    // Live refresh agrees on coverage and recovers once the checklist is readable.
    let mut app = App::new(HashSet::new(), initial_tab);
    let (tx, inbox) = presentation::channel();
    install_watch(&mut app, &tx).await;
    apply_next(&mut app, &inbox).await;
    assert!(app.active().live.covered.is_none());
    assert!(app.active().live.error.is_some());

    let in_progress = vec![Step {
        title: "Verify build".into(),
        status: StepStatus::InProgress,
    }];
    write_steps(r#"{"steps":[{"title":"Verify build","status":"in_progress"}]}"#).await;
    apply_next(&mut app, &inbox).await;
    assert!(app.active().live.error.is_none());
    assert_eq!(
        app.active().live.covered.as_ref(),
        Some(&db.snapshot().await.unwrap())
    );
    assert_eq!(app.active().live.steps, in_progress);

    // Subsequent checklist corruption drops coverage while retaining last-good steps.
    write_steps("malformed-json").await;
    apply_next(&mut app, &inbox).await;
    assert!(app.active().live.covered.is_none());
    assert!(app.active().live.error.is_some());
    assert_eq!(app.active().live.steps, in_progress);

    // Partial hydration updates a readable checklist even when meta/session read fails.
    let done = vec![Step {
        title: "Verify build".into(),
        status: StepStatus::Done,
    }];
    let txn = db.new_transaction().await.unwrap();
    txn.get_store::<DocStore>("meta")
        .await
        .unwrap()
        .set_string("agents", "malformed-json")
        .await
        .unwrap();
    txn.get_store::<DocStore>("step_checklist")
        .await
        .unwrap()
        .set_string(
            "value",
            r#"{"steps":[{"title":"Verify build","status":"done"}]}"#,
        )
        .await
        .unwrap();
    txn.commit().await.unwrap();
    apply_next(&mut app, &inbox).await;
    assert!(app.active().live.covered.is_none());
    assert!(app.active().live.error.is_some());
    assert_eq!(app.active().live.steps, done);

    // Repairing meta restores full coverage and keeps the updated checklist,
    // including when reopening via build_tab / tab_from_snapshot.
    let txn = db.new_transaction().await.unwrap();
    txn.get_store::<DocStore>("meta")
        .await
        .unwrap()
        .set_string("agents", "[]")
        .await
        .unwrap();
    txn.commit().await.unwrap();
    apply_next(&mut app, &inbox).await;
    let recovered = db.snapshot().await.unwrap();
    assert!(app.active().live.error.is_none());
    assert_eq!(app.active().live.covered.as_ref(), Some(&recovered));
    assert_eq!(app.active().live.steps, done);

    let reopened = build_tab(&server, &backend, db.clone(), id).await.unwrap();
    assert!(reopened.live.error.is_none());
    assert_eq!(reopened.live.covered.as_ref(), Some(&recovered));
    assert_eq!(reopened.live.steps, done);
}

#[tokio::test]
async fn hydration_equal_frontier_is_not_cached_authority() {
    use eidetica::{
        auth::{AuthKey, SigKey, types::Permission},
        service::ServiceServer,
    };
    for service_mode in [false, true] {
        let (owner, mut user, _reads) = counting_eidetica().await;
        let db = seed(&mut user, 8).await;
        user.admin()
            .await
            .unwrap()
            .create_account(eidetica::NewAccount::with_password(
                "reader",
                "test-password",
            ))
            .await
            .unwrap();
        let mut reader = owner
            .login_account("reader", "test-password")
            .await
            .unwrap();
        let key = reader.add_private_key(Some("view-reader")).await.unwrap();
        let txn = db.new_transaction().await.unwrap();
        txn.get_settings()
            .unwrap()
            .set_auth_key(&key, AuthKey::active(Some("reader"), Permission::Read))
            .await
            .unwrap();
        txn.commit().await.unwrap();
        reader
            .map_key(&key, db.root_id(), SigKey::from_pubkey(&key))
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("owner.sock");
        let (shutdown, receiver) = watch::channel(());
        let service = if service_mode {
            let server = ServiceServer::bind(owner.clone(), &socket).await.unwrap();
            Some(tokio::spawn(server.run(receiver)))
        } else {
            None
        };
        let client = if service_mode {
            Some(
                eidetica::Instance::connect(format!("unix://{}", socket.display()))
                    .await
                    .unwrap(),
            )
        } else {
            None
        };
        let observed = if let Some(client) = &client {
            let reader = client
                .login_account("reader", "test-password")
                .await
                .unwrap();
            let key = reader.find_keys_by_display_name("view-reader")[0].clone();
            reader
                .open_database_with_key(db.root_id(), &key)
                .await
                .unwrap()
        } else {
            reader
                .open_database_with_key(db.root_id(), &key)
                .await
                .unwrap()
        };
        assert_eq!(
            observed.current_permission().await.unwrap(),
            Permission::Read
        );
        let id = db.root_id().to_string();
        let mut app = App::new(HashSet::new(), tab(&id, db.clone()));
        let (tx, inbox) = presentation::channel();
        install_watch(&mut app, &tx).await;
        apply_next(&mut app, &inbox).await;
        assert_eq!(
            app.active().live.covered.as_ref(),
            Some(&observed.snapshot().await.unwrap())
        );
        // A previously displayed view, same root and same frontier, grants nothing.
        assert!(jobs::observe(&observed, tx.clone(), true).await.is_err());
        // A native read-only subscription can still deliver; it is not proof
        // that the already-open write-capable view may reuse its old values.
        let watch = presentation::SessionWatch::open(&observed, tx.clone(), true)
            .await
            .unwrap();
        app.active_mut().session_db = observed;
        app.active_mut().live.observation = Some(Observation {
            id: presentation::next_id(),
            watch,
            _forwarder: None,
        });
        apply_next(&mut app, &inbox).await;
        assert!(app.active().live.covered.is_none());
        assert_eq!(
            app.active().entries.len(),
            8,
            "last-good display must remain clearly stale"
        );
        assert!(
            app.active()
                .live
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("Write")
        );
        app.active_mut().session_db = db;
        install_watch(&mut app, &tx).await;
        apply_next(&mut app, &inbox).await;
        assert!(app.active().live.error.is_none());
        drop(app);
        drop(client);
        drop(shutdown);
        if let Some(task) = service {
            task.await.unwrap().unwrap();
        }
    }
}

async fn install_watch(app: &mut App, tx: &presentation::Sender) {
    let tab = app.active_mut();
    tab.live.observation = Some(
        jobs::observe(&tab.session_db, tx.clone(), tab.job.is_some())
            .await
            .unwrap(),
    );
}

fn apply_pending(app: &mut App) -> bool {
    presentation::apply_latest(app, |app, idx| derive_fixture(&mut app.tabs[idx], resolved))
}

async fn apply_next(app: &mut App, inbox: &tokio::sync::Notify) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !apply_pending(app) {
            inbox.notified().await;
        }
    })
    .await
    .expect("new database projection");
}

async fn wait_for_snapshot(app: &App, inbox: &tokio::sync::Notify, tips: &eidetica::Snapshot) {
    let watch = &app.active().live.observation.as_ref().unwrap().watch;
    while !watch.has_snapshot(tips) {
        inbox.notified().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hydration_latest_projection_does_not_wait_for_gui() {
    for connected in [false, true] {
        tokio::time::timeout(Duration::from_secs(15), latest_round(connected))
            .await
            .expect("latest projection did not arrive with the GUI stalled");
    }
}

async fn latest_round(connected: bool) {
    let (owner, mut user, _) = counting_eidetica().await;
    let db = seed(&mut user, 3).await;
    let other = seed(&mut user, 1).await;
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("watch.sock");
    let (shutdown, receiver) = watch::channel(());
    let service = if connected {
        let service = eidetica::service::ServiceServer::bind(owner.clone(), &socket)
            .await
            .unwrap();
        Some(tokio::spawn(service.run(receiver)))
    } else {
        None
    };
    let client = if connected {
        Some(
            eidetica::Instance::connect(format!("unix://{}", socket.display()))
                .await
                .unwrap(),
        )
    } else {
        None
    };
    let (observed, independent) = if let Some(client) = &client {
        let login = client.login_account("test", "test-password").await.unwrap();
        (
            login.open_database(db.root_id()).await.unwrap(),
            login.open_database(other.root_id()).await.unwrap(),
        )
    } else {
        (db.clone(), other.clone())
    };
    let id = db.root_id().to_string();
    let mut app = App::new(HashSet::new(), tab(&id, observed.clone()));
    let mut elsewhere = App::new(
        HashSet::new(),
        tab(&other.root_id().to_string(), independent),
    );
    let (tx, inbox) = presentation::channel();
    let (other_tx, other_inbox) = presentation::channel();
    install_watch(&mut app, &tx).await;
    install_watch(&mut elsewhere, &other_tx).await;
    apply_next(&mut app, &inbox).await;
    apply_next(&mut elsewhere, &other_inbox).await;
    assert_eq!(app.active().entries.len(), 3);
    assert_eq!(app.active().session_name, None);

    // Don't apply or remove any GUI result while these writes commit and the
    // callback hydrates them. The other database shares the same transport.
    let second_writer = app.active().session_db.clone();
    for (name, writer) in [("one", &db), ("two", &second_writer), ("three", &db)] {
        chaz_core::session::update_meta_on_db(writer, |m| m.name = Some(name.into()))
            .await
            .unwrap();
    }
    let outputs = std::collections::BTreeMap::from([(
        "fixture".into(),
        chaz_core::extension::ExtensionOutput {
            status: [("phase".into(), "new status".into())].into(),
        },
    )]);
    chaz_core::extension::write_extension_outputs(&db, &outputs)
        .await
        .unwrap();
    chaz_core::session::update_meta_on_db(&other, |m| m.name = Some("independent".into()))
        .await
        .unwrap();
    let other_latest = other.snapshot().await.unwrap();
    wait_for_snapshot(&elsewhere, &other_inbox, &other_latest).await;
    assert!(apply_pending(&mut elsewhere));
    assert_eq!(
        elsewhere.active().session_name.as_deref(),
        Some("independent")
    );

    let latest = db.snapshot().await.unwrap();
    wait_for_snapshot(&app, &inbox, &latest).await;
    assert_eq!(
        app.active().session_name,
        None,
        "the GUI has not applied any update"
    );
    assert!(apply_pending(&mut app));
    assert_eq!(app.active().live.covered.as_ref(), Some(&latest));
    assert!(
        !apply_pending(&mut app),
        "a burst must leave no queued intermediate view"
    );
    assert_eq!(app.active().session_name.as_deref(), Some("three"));
    assert_eq!(app.active().live.status_segments, ["new status"]);
    app.close_tab_at(0);
    app.push_tab(tab(&id, observed.clone()));
    install_watch(&mut app, &tx).await;
    apply_next(&mut app, &inbox).await;
    assert_eq!(app.active().session_name.as_deref(), Some("three"));
    drop(app);
    drop(elsewhere);
    drop(client);
    drop(shutdown);
    if let Some(service) = service {
        service.await.unwrap().unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hydration_retirement_finishes_started_verification() {
    tokio::time::timeout(Duration::from_secs(10), async {
        use eidetica::{
            Database, auth::crypto::PrivateKey, backend::VerificationStatus, store::DocStore,
        };
        let (source, _, _) = counting_eidetica().await;
        let signer = PrivateKey::generate();
        let writer = Database::create(&source, signer.clone(), Default::default())
            .await
            .unwrap();
        let (owner, _, reads) = counting_eidetica().await;
        owner
            .put_entry(
                writer.root_id(),
                VerificationStatus::Unverified,
                writer.get_entry(writer.root_id()).await.unwrap(),
                eidetica::WriteSource::Remote,
            )
            .await
            .unwrap();
        let db = Database::open(&owner, writer.root_id())
            .await
            .unwrap()
            .with_key(signer);
        let id = db.root_id().to_string();
        let (tx, old_inbox) = presentation::channel();
        let (surviving, live_inbox) = presentation::channel();
        let mut app = App::new(HashSet::new(), tab(&id, db.clone()));
        let mut other = App::new(HashSet::new(), tab(&id, db.clone()));
        install_watch(&mut other, &surviving).await;
        apply_next(&mut other, &live_inbox).await;
        let held = tx.hold_reads().await;
        install_watch(&mut app, &tx).await;

        let txn = writer.new_transaction().await.unwrap();
        txn.get_store::<DocStore>("meta")
            .await
            .unwrap()
            .set_string("name", "promoted")
            .await
            .unwrap();
        let entry = txn.commit().await.unwrap();
        db.insert_raw(writer.get_entry(&entry).await.unwrap())
            .await
            .unwrap();
        let (promoted, release) = reads.pause_after_promotion(entry.clone());
        // Reading the initial historical view rechecks *live* native Write
        // authority. That check verifies the newer signed entry. Its lifetime
        // is the owned load, not the callback waiting for it.
        drop(held);
        promoted.await.unwrap();
        for c in "still typing".chars() {
            input::handle_chat_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            );
        }
        assert_eq!(app.input, "still typing");
        app.close_tab_at(0);
        release.send(()).unwrap();
        // No retry, new read or later write can heal a missed publication.
        apply_next(&mut other, &live_inbox).await;
        assert_eq!(
            other.active().live.covered.as_ref().unwrap().tips(),
            &[entry]
        );
        assert_eq!(other.active().session_name.as_deref(), Some("promoted"));
        app.push_tab(tab(&id, db));
        assert!(
            !apply_pending(&mut app),
            "retired route must not publish into a replacement"
        );
        assert_eq!(app.active().session_name, None);
        install_watch(&mut app, &tx).await;
        apply_next(&mut app, &old_inbox).await;
        assert_eq!(app.active().session_name.as_deref(), Some("promoted"));
    })
    .await
    .expect("retiring one observer lost another observer's promotion");
}
