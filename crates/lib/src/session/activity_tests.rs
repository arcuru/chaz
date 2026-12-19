//! Synthetic native materialization and service RPC regressions.
use super::*;
use crate::test_support::counting_backend::counting_eidetica;
use eidetica::service::{
    ServiceServer,
    protocol::{DatabaseOp, ServiceRequest, read_frame, write_frame},
};
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Instant;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;

async fn relay_service<F: Future<Output = ()>>(
    listener: UnixListener,
    socket: PathBuf,
    mut observe: impl FnMut(DatabaseOp) -> F,
) {
    let (client, _) = listener.accept().await.unwrap();
    let service = UnixStream::connect(socket).await.unwrap();
    let (mut input, mut output) = client.into_split();
    let (mut replies, mut requests) = service.into_split();
    let upstream = async {
        while let Some(frame) = read_frame::<_, serde_json::Value>(&mut input)
            .await
            .unwrap()
        {
            if let Ok(ServiceRequest::AuthenticatedDb(request)) =
                serde_json::from_value(frame.clone())
            {
                observe(request.op).await;
            }
            write_frame(&mut requests, &frame).await.unwrap();
        }
    };
    let downstream = async {
        let _ = tokio::io::copy(&mut replies, &mut output).await;
    };
    tokio::select! { _ = upstream => {}, _ = downstream => {} }
}

async fn seed(user: &mut eidetica::AccountSession, history: usize) -> Database {
    let key = user.get_default_key().unwrap();
    let db = user
        .create_database(eidetica::crdt::Doc::new(), &key)
        .await
        .unwrap();
    let tx = db.new_transaction().await.unwrap();
    let attempts = tx
        .get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
        .await
        .unwrap();
    let activity = tx
        .get_store::<Table<DateTime<Utc>>>(TURN_ACTIVITY_STORE)
        .await
        .unwrap();
    for n in 0..history {
        let id = format!("old-{n}");
        attempts
            .set(
                &id,
                TurnAttempt {
                    attempt_id: id.clone(),
                    request_id: TurnRequestId::parse(&id),
                    started_at: Utc::now() - chrono::Duration::hours(1),
                    completed_at: Some(Utc::now()),
                    status: TurnAttemptStatus::Completed,
                    generation: 1,
                },
            )
            .await
            .unwrap();
        activity.set(&id, Utc::now()).await.unwrap();
    }
    tx.commit().await.unwrap();
    db
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn activity_polling_component_baseline() {
    for history in [0, 1024] {
        for active in [false, true] {
            let (owner, mut user, reads) = counting_eidetica().await;
            let mut dbs = Vec::new();
            let mut observed_at = Vec::new();
            for _ in 0..16 {
                let db = seed(&mut user, history).await;
                if active {
                    let session =
                        Session::new(ConversationId(db.root_id().to_string()), db.clone()).await;
                    session
                        .start_turn_attempt(TurnRequestId::parse("active"))
                        .await
                        .unwrap();
                }
                // This observes fixed fixtures, not heartbeat/expiry behavior.
                // Slow RPC measurement must not age an active fixture past its TTL.
                observed_at.push(Utc::now());
                dbs.push(db);
            }
            for db in &dbs {
                Session::active_turn_attempts(db).await.unwrap();
            }
            let values: Vec<_> = {
                let mut values = Vec::new();
                for db in &dbs {
                    values.push(Session::turn_activity(db).await.unwrap());
                }
                values
            };
            let before = (reads.count(), reads.activity_tables());
            let started = Instant::now();
            for _ in 0..10 {
                for (db, now) in dbs.iter().zip(&observed_at) {
                    assert_eq!(
                        Session::turn_activity(db)
                            .await
                            .unwrap()
                            .active_at(*now)
                            .count(),
                        usize::from(active)
                    );
                }
            }
            eprintln!(
                "ACTIVITY baseline embedded sessions=16 history={history} active={active} ticks=10 raw_entry_gets={} activity_table_resolutions={} elapsed_us={}",
                reads.count() - before.0,
                reads.activity_tables() - before.1,
                started.elapsed().as_micros()
            );
            assert!(
                reads.activity_tables() > before.1,
                "positive table-read control"
            );
            let before = (reads.count(), reads.activity_tables());
            let started = Instant::now();
            for _ in 0..10 {
                for (value, now) in values.iter().zip(&observed_at) {
                    assert_eq!(value.active_at(*now).count(), usize::from(active));
                }
            }
            eprintln!(
                "ACTIVITY candidate embedded sessions=16 history={history} active={active} ticks=10 raw_entry_gets={} activity_table_resolutions={} elapsed_us={}",
                reads.count() - before.0,
                reads.activity_tables() - before.1,
                started.elapsed().as_micros()
            );
            assert_eq!((reads.count(), reads.activity_tables()), before);

            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("owner.sock");
            let proxy_socket = dir.path().join("proxy.sock");
            let service = ServiceServer::bind(owner.clone(), &socket).await.unwrap();
            let (shutdown, receiver) = watch::channel(());
            let service_task = tokio::spawn(service.run(receiver));
            let listener = UnixListener::bind(&proxy_socket).unwrap();
            let rpcs = Arc::new(AtomicUsize::new(0));
            let proxy = tokio::spawn({
                let rpcs = rpcs.clone();
                relay_service(listener, socket, move |_| {
                    rpcs.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(())
                })
            });
            let client = eidetica::Instance::connect(format!("unix://{}", proxy_socket.display()))
                .await
                .unwrap();
            let remote_user = client.login_account("test", "test-password").await.unwrap();
            let mut remote = Vec::new();
            for db in &dbs {
                remote.push(remote_user.open_database(db.root_id()).await.unwrap());
            }
            for db in &remote {
                Session::active_turn_attempts(db).await.unwrap();
            }
            let before = (rpcs.load(Ordering::SeqCst), reads.activity_tables());
            let started = Instant::now();
            for _ in 0..10 {
                for (db, now) in remote.iter().zip(&observed_at) {
                    assert_eq!(
                        Session::turn_activity(db)
                            .await
                            .unwrap()
                            .active_at(*now)
                            .count(),
                        usize::from(active)
                    );
                }
            }
            eprintln!(
                "ACTIVITY baseline service sessions=16 history={history} active={active} ticks=10 authenticated_db_rpcs={} owner_activity_table_resolutions={} elapsed_us={}",
                rpcs.load(Ordering::SeqCst) - before.0,
                reads.activity_tables() - before.1,
                started.elapsed().as_micros()
            );
            assert!(
                rpcs.load(Ordering::SeqCst) > before.0,
                "positive RPC control"
            );
            let mut values = Vec::new();
            for db in &remote {
                values.push(Session::turn_activity(db).await.unwrap());
            }
            let before = (rpcs.load(Ordering::SeqCst), reads.activity_tables());
            let started = Instant::now();
            for _ in 0..10 {
                for (value, now) in values.iter().zip(&observed_at) {
                    assert_eq!(value.active_at(*now).count(), usize::from(active));
                }
            }
            eprintln!(
                "ACTIVITY candidate service sessions=16 history={history} active={active} ticks=10 authenticated_db_rpcs={} owner_activity_table_resolutions={} elapsed_us={}",
                rpcs.load(Ordering::SeqCst) - before.0,
                reads.activity_tables() - before.1,
                started.elapsed().as_micros()
            );
            assert_eq!(
                (rpcs.load(Ordering::SeqCst), reads.activity_tables()),
                before
            );
            proxy.abort();
            let _ = proxy.await;
            drop(shutdown);
            service_task.await.unwrap().unwrap();
        }
    }
}

const CONTRACT_STORE: &str = "conversation_contract_v1";

fn is_contract_probe(op: &DatabaseOp) -> bool {
    matches!(op, DatabaseOp::GetStoreTipsUpToEntries { store, .. } if store == CONTRACT_STORE)
}

async fn record_same_join_with_service_drift(history: usize, partial_v1: bool) -> (usize, usize) {
    let (owner, _user, db) = test_helpers::test_session_db().await;
    let room = "!room";
    let join = "$same";
    matrix_join::record(&db, room, "$previous").await.unwrap();
    matrix_join::record(&db, room, join).await.unwrap();
    // Separate commits grow the main DAG without adding any v1 store tips.
    for n in 0..history {
        let txn = db.new_transaction().await.unwrap();
        txn.get_store::<DocStore>(META_STORE)
            .await
            .unwrap()
            .set_string("fixture-history", n.to_string())
            .await
            .unwrap();
        txn.commit().await.unwrap();
    }
    let concurrent = db.new_transaction().await.unwrap();
    let store = if partial_v1 {
        CONTRACT_STORE
    } else {
        META_STORE
    };
    concurrent
        .get_store::<DocStore>(store)
        .await
        .unwrap()
        .set_string("fixture-drift", "not a descriptor")
        .await
        .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("owner.sock");
    let proxy_socket = dir.path().join("proxy.sock");
    let service = ServiceServer::bind(owner, &socket).await.unwrap();
    let (shutdown, receiver) = watch::channel(());
    let service_task = tokio::spawn(service.run(receiver));
    let listener = UnixListener::bind(&proxy_socket).unwrap();
    let (observations, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let (arm, mut armed) = tokio::sync::oneshot::channel::<eidetica::Transaction>();
    let proxy = tokio::spawn(relay_service(listener, socket, move |op| {
        // new_transaction_at validates the selected snapshot's tip before
        // transaction_context takes a second snapshot for the store probes.
        let inject = if matches!(op, DatabaseOp::GetEntry { .. }) {
            armed.try_recv().ok()
        } else {
            None
        };
        let observations = observations.clone();
        async move {
            // The caller already selected its frontier. Advance it locally
            // before the service can answer the first named probe.
            let injected = match inject {
                Some(txn) => Some(txn.commit().await.unwrap()),
                None => None,
            };
            observations.send((op, injected)).unwrap();
        }
    }));
    let client = eidetica::Instance::connect(format!("unix://{}", proxy_socket.display()))
        .await
        .unwrap();
    let remote_user = client.login_account("test", "test-password").await.unwrap();
    let remote = remote_user.open_database(db.root_id()).await.unwrap();
    while seen.try_recv().is_ok() {} // Exclude connection setup from the budget.

    assert!(arm.send(concurrent).is_ok());
    let result = matrix_join::record(&remote, room, join).await;
    let (mut requests, mut gets, mut probes) = (0, 0, 0);
    let mut injected_tip = None;
    while let Ok((op, injected)) = seen.try_recv() {
        requests += 1;
        gets += usize::from(matches!(op, DatabaseOp::GetEntry { .. }));
        probes += usize::from(is_contract_probe(&op));
        assert!(!matches!(op, DatabaseOp::SubmitSignedEntry { .. }));
        if let Some(id) = injected {
            assert_eq!(probes, 0, "injection must precede the first probe");
            assert!(injected_tip.replace(id).is_none());
        }
    }
    if partial_v1 {
        assert!(result.unwrap_err().to_string().contains("read-only"));
    } else {
        result.unwrap();
        assert_eq!(probes, 2, "the benign drift should need one retry");
    }
    assert!(
        requests <= 64 && gets <= 16,
        "{history} commits: {requests} RPCs, {gets} GetEntry calls"
    );
    assert_eq!(
        db.snapshot().await.unwrap().tips(),
        &[injected_tip.expect("did not reach the injected drift")],
        "only the injected transaction may commit"
    );
    let checkpoint = matrix_join::Checkpoint::read(&db, room).await.unwrap();
    assert_eq!(checkpoint.previous_before(join), Some("$previous"));
    assert_eq!(checkpoint.previous_before("$future"), Some(join));

    proxy.abort();
    let _ = proxy.await;
    drop(shutdown);
    service_task.await.unwrap().unwrap();
    (requests, gets)
}

#[tokio::test]
async fn matrix_join_service_frontier_drift_is_bounded_and_refuses_partial_v1() {
    let (small_rpcs, small_gets) = record_same_join_with_service_drift(2, false).await;
    let (long_rpcs, long_gets) = record_same_join_with_service_drift(96, false).await;
    assert!(
        long_rpcs <= small_rpcs + 4 && long_gets <= small_gets + 2,
        "same-join request growth: RPCs {small_rpcs} -> {long_rpcs}, GetEntry {small_gets} -> {long_gets}"
    );
    record_same_join_with_service_drift(96, true).await;
}

#[tokio::test]
async fn activity_subscription_initial_read_and_remote_completion_use_native_visibility() {
    use tokio::sync::mpsc;
    for service_mode in [false, true] {
        let (owner, mut user, _) = counting_eidetica().await;
        // Not the account's default identity: all reads/subscriptions must use
        // the database handle's member key, including through the service.
        let key = user.add_private_key(Some("activity-member")).await.unwrap();
        let db = user
            .create_database(eidetica::crdt::Doc::new(), &key)
            .await
            .unwrap();
        let mut session = Session::new(ConversationId(db.root_id().to_string()), db.clone()).await;
        let old = session
            .start_turn_attempt(TurnRequestId::parse("before-subscribe"))
            .await
            .unwrap();
        session.complete_turn_attempt(&old, None).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("service.sock");
        let (shutdown, receiver) = watch::channel(());
        let service_task = if service_mode {
            let service = ServiceServer::bind(owner.clone(), &socket).await.unwrap();
            Some(tokio::spawn(service.run(receiver)))
        } else {
            None
        };
        let remote = if service_mode {
            Some(
                eidetica::Instance::connect(format!("unix://{}", socket.display()))
                    .await
                    .unwrap(),
            )
        } else {
            None
        };
        let observed = if let Some(remote) = &remote {
            let remote_user = remote.login_account("test", "test-password").await.unwrap();
            let key = remote_user.find_keys_by_display_name("activity-member")[0].clone();
            remote_user
                .open_database_with_key(db.root_id(), &key)
                .await
                .unwrap()
        } else {
            db.clone()
        };
        let (events, mut received) = mpsc::unbounded_channel();
        let subscription = observed
            .on_write(move |latest, _| {
                let _ = events.send(latest.clone());
                std::future::ready(Ok(()))
            })
            .await
            .unwrap();
        let next = async |received: &mut mpsc::UnboundedReceiver<eidetica::Snapshot>| {
            tokio::time::timeout(std::time::Duration::from_secs(2), received.recv()).await
        };
        assert_eq!(
            next(&mut received).await.unwrap().unwrap(),
            db.snapshot().await.unwrap()
        );
        // The initial view includes the completed turn without a later write.
        assert_eq!(
            Session::turn_activity(&observed)
                .await
                .unwrap()
                .active_at(Utc::now())
                .count(),
            0
        );
        let attempt = session
            .start_turn_attempt(TurnRequestId::parse("during-read"))
            .await
            .unwrap();
        assert_eq!(
            next(&mut received).await.unwrap().unwrap(),
            db.snapshot().await.unwrap()
        );
        let captured = Session::turn_activity(&observed).await.unwrap();
        assert_eq!(captured.active_at(Utc::now()).count(), 1);
        Session::renew_turn_activity(&observed, &attempt.attempt_id)
            .await
            .unwrap();
        assert_eq!(
            next(&mut received).await.unwrap().unwrap(),
            db.snapshot().await.unwrap()
        );
        assert_eq!(
            Session::turn_activity(&observed)
                .await
                .unwrap()
                .active_at(Utc::now())
                .count(),
            1
        );
        // Both transactions branch from the same native view. Commit the
        // completion first, then the competing heartbeat, as late sync can.
        let completion = db.new_transaction().await.unwrap();
        let heartbeat = db.new_transaction().await.unwrap();
        completion
            .get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
            .await
            .unwrap()
            .set(
                &attempt.attempt_id,
                TurnAttempt {
                    status: TurnAttemptStatus::Completed,
                    completed_at: Some(Utc::now()),
                    ..attempt.clone()
                },
            )
            .await
            .unwrap();
        heartbeat
            .get_store::<Table<DateTime<Utc>>>(TURN_ACTIVITY_STORE)
            .await
            .unwrap()
            .set(&attempt.attempt_id, Utc::now())
            .await
            .unwrap();
        completion.commit().await.unwrap();
        heartbeat.commit().await.unwrap();
        let latest = db.snapshot().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if received.recv().await.unwrap() == latest {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(
            Session::turn_activity(&observed)
                .await
                .unwrap()
                .active_at(Utc::now())
                .count(),
            0
        );
        assert_eq!(
            captured.active_at(Utc::now()).count(),
            1,
            "captured evidence is immutable"
        );
        drop(subscription);
        while received.try_recv().is_ok() {}
        Session::renew_turn_activity(&db, "after-teardown")
            .await
            .unwrap();
        assert!(
            received.recv().await.is_none(),
            "dropped observer retained its callback sender"
        );
        drop(remote);
        drop(shutdown);
        if let Some(task) = service_task {
            task.await.unwrap().unwrap();
        }
    }
}

#[tokio::test(start_paused = true)]
async fn activity_exact_boundary_and_future_heartbeat_are_not_discarded_at_load() {
    let now = Utc::now();
    let attempt = TurnAttempt {
        attempt_id: "clock".into(),
        request_id: TurnRequestId::parse("clock"),
        started_at: now,
        generation: 1,
        status: TurnAttemptStatus::Started,
        completed_at: None,
    };
    let value = TurnActivity::from_rows(vec![attempt.clone()], &HashMap::new());
    assert_eq!(value.active_at(now).count(), 1);
    assert_eq!(
        value
            .active_at(now + TURN_ACTIVITY_TIMEOUT - chrono::Duration::nanoseconds(1))
            .count(),
        1
    );
    assert_eq!(value.active_at(now + TURN_ACTIVITY_TIMEOUT).count(), 0);
    let future = now + chrono::Duration::seconds(3);
    let heartbeat = HashMap::from([(attempt.attempt_id.clone(), future)]);
    let value = TurnActivity::from_rows(vec![attempt.clone()], &heartbeat);
    assert_eq!(value.active_at(now).count(), 0);
    tokio::time::advance(std::time::Duration::from_secs(3)).await;
    assert_eq!(value.active_at(future).count(), 1);
    let terminal = TurnAttempt {
        status: TurnAttemptStatus::Completed,
        ..attempt.clone()
    };
    assert_eq!(
        TurnActivity::from_rows(vec![attempt, terminal], &heartbeat)
            .active_at(future)
            .count(),
        0
    );
}
