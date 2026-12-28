//! Exercise the actual legacy server doors with disposable paired Sessions.

use super::*;
use crate::agent_db::{AgentDb, ScheduleTarget};
use crate::session::{AmbientParticipation, ambient_participation_receipt, bind_transport};
use crate::test_support::{MockBackend, MockHost, context_hub, empty_secrets};
use eidetica::{Database, backend::database::Sqlite, crdt::Doc};
use std::collections::HashSet;

const FORMAT_REFUSAL: &str =
    "v1 conversation is read-only; this path requires legacy session history";

struct Fixture {
    server: Arc<Server>,
    registry: Arc<crate::session::SessionRegistry>,
    backend: BackendManager,
    model: Arc<MockBackend>,
    host: Arc<MockHost>,
    agent: DbEntry,
    adb: AgentDb,
    _disk: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let disk = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}/server.db?mode=rwc", disk.path().display());
        let (instance, account) = Instance::create_backend(
            Box::new(Sqlite::connect(&url).await.unwrap()),
            NewAccount::with_password("compatibility-test", "fixture-only"),
        )
        .await
        .unwrap();
        let model = Arc::new(MockBackend::new());
        let backend = BackendManager::with_mock(model.clone(), empty_secrets().await);
        let host = Arc::new(MockHost::new());
        let (_instance, server, registry) = server_fixture_from_account(
            instance,
            account,
            host.clone(),
            Arc::new(context_hub().await),
            Some(backend.clone()),
            &[],
        )
        .await;
        let (agent, adb) = seed_agent(&server, &registry, "alpha").await;
        let mut config = adb.read_config().await.unwrap();
        config.inference = Some(crate::inference::selection_tests::profile("profile-model"));
        adb.write_config(&config).await.unwrap();
        register_alpha_agent_runtime(&server);
        Self {
            server,
            registry,
            backend,
            model,
            host,
            agent,
            adb,
            _disk: disk,
        }
    }

    async fn session(&self, paired: bool) -> (ConversationId, Database) {
        let (id, db) = if paired {
            // The fixture pair must be the first commit after the native root.
            // The normal legacy constructor writes the turn schema first.
            let db = {
                let mut user = self.registry.user_for_tests().await;
                let key = user.get_default_key().unwrap();
                user.create_database(Doc::new(), &key).await.unwrap()
            };
            Box::pin(Session::initialize_fixture_pair(&db, &self.adb))
                .await
                .unwrap();
            let id = ConversationId(db.root_id().to_string());
            self.registry
                .upsert_session_catalog(&id.0, Some("compatibility"), None)
                .await
                .unwrap();
            (id, db)
        } else {
            self.registry
                .create_session(Some("compatibility"))
                .await
                .unwrap()
        };
        self.registry
            .attach_agent_to_session(&id.0, &self.agent)
            .await
            .unwrap();
        (id, db)
    }

    async fn assert_paired_readable(&self, id: &ConversationId) {
        let (_, db) = self.registry.open_session(&id.0).await.unwrap();
        let history = Box::pin(Session::history(&db)).await.unwrap();
        let pinned = Box::pin(history.pinned_client_snapshot(&self.adb))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pinned.defaults.binding.agent, self.adb.id());
        assert!(pinned.rows.is_empty());
        assert!(pinned.published_send.is_none());
    }
}

#[tokio::test]
async fn legacy_ingress_and_processing_refuse_paired_history_but_legacy_turn_completes() {
    let fx = Box::pin(Fixture::new()).await;
    let (paired_id, paired) = Box::pin(fx.session(true)).await;
    let (legacy_id, legacy) = Box::pin(fx.session(false)).await;
    let policy = AmbientParticipation::new("@bot:example", "!room:example");
    for db in [&paired, &legacy] {
        bind_transport(db, "matrix", "@bot:example", "!room:example")
            .await
            .unwrap();
        crate::session::update_meta_on_db(db, |meta| {
            meta.ambient_participation = Some(policy.clone());
        })
        .await
        .unwrap();
    }

    let before = paired.snapshot().await.unwrap();
    let mut writer = Session::new(paired_id.clone(), paired.clone()).await;
    let entry = SessionEntry {
        sender: "user".into(),
        content: "ordinary legacy send".into(),
        timestamp: Utc::now(),
        entry_type: EntryType::Message,
        metadata: None,
        routing: None,
    };
    assert_eq!(
        writer
            .add_entry(entry.clone())
            .await
            .unwrap_err()
            .to_string(),
        FORMAT_REFUSAL
    );
    let bridge = || {
        crate::bridge::inbound_user_entry(
            "matrix",
            "@bot:example",
            "!room:example",
            "visitor",
            None,
            "bridge send",
            None,
        )
    };
    assert_eq!(
        writer
            .add_bridge_input(bridge(), true)
            .await
            .unwrap_err()
            .to_string(),
        FORMAT_REFUSAL
    );
    // Don't depend on a watcher to deliver the rejected input: call the real
    // executor door directly. A matched ambient policy makes an ungated pass
    // observable even though there's no compatible queued legacy message.
    assert_eq!(
        Box::pin(fx.server.process_session(&paired_id.0))
            .await
            .unwrap_err()
            .to_string(),
        FORMAT_REFUSAL
    );
    assert_eq!(ambient_participation_receipt(&paired).await.unwrap(), None);
    assert_eq!(paired.snapshot().await.unwrap(), before);
    assert!(fx.model.recorded_calls().is_empty());
    assert!(fx.host.recorded_calls().is_empty());
    fx.assert_paired_readable(&paired_id).await;

    Box::pin(fx.server.process_session(&legacy_id.0))
        .await
        .unwrap();
    assert_eq!(
        ambient_participation_receipt(&legacy)
            .await
            .unwrap()
            .as_deref(),
        Some(policy.generation.as_str())
    );
    fx.model.push_text("offline interactive answer");
    Box::pin(
        fx.server
            .register_session(&legacy, fx.backend.clone(), Some("alpha".into()), None),
    )
    .await
    .unwrap();
    let mut session = Session::new(legacy_id.clone(), legacy.clone()).await;
    session.add_bridge_input(bridge(), false).await.unwrap();
    let request = session.add_entry(entry).await.unwrap();
    await_call_count(&fx.model, 1).await;
    await_no_processing(&fx.server, &legacy_id.0).await;
    let session = Session::new(legacy_id, legacy).await;
    assert!(matches!(
        session
            .turn_state_for_entry(&request, &HashSet::new())
            .await
            .unwrap(),
        TurnRequestState::Completed { .. }
    ));
    assert!(
        session
            .entries()
            .iter()
            .any(|e| e.content == "offline interactive answer")
    );
    assert_eq!(fx.model.recorded_calls().len(), 1);
    fx.server.shutdown().await;
}

#[tokio::test]
async fn legacy_pinned_schedule_refuses_before_accounting_but_legacy_fire_completes() {
    let fx = Box::pin(Fixture::new()).await;
    let (paired_id, paired) = Box::pin(fx.session(true)).await;
    let (legacy_id, legacy) = Box::pin(fx.session(false)).await;
    let before = paired.snapshot().await.unwrap();
    // Registration normally activates the required context extension. The
    // converted target refuses the legacy baseline before claiming runtime;
    // a passive transport watch can still make it an open schedule target.
    assert_eq!(
        Box::pin(fx.server.register_session(
            &paired,
            fx.backend.clone(),
            Some("alpha".into()),
            None
        ))
        .await
        .unwrap_err()
        .to_string(),
        FORMAT_REFUSAL,
    );
    assert!(!fx.server.is_session_open(&paired_id.0).await);
    assert_eq!(paired.snapshot().await.unwrap(), before);
    Box::pin(
        fx.server
            .watch_session(&paired, fx.backend.clone(), Some("alpha".into()), None),
    )
    .await
    .unwrap();
    Box::pin(
        fx.server
            .register_session(&legacy, fx.backend.clone(), Some("alpha".into()), None),
    )
    .await
    .unwrap();
    for one_shot in [true, false] {
        for (paired, id) in [(true, &paired_id), (false, &legacy_id)] {
            let schedule_id = format!("compatibility-{paired}-{one_shot}");
            let trigger = if one_shot {
                Trigger::OneShot {
                    fire_at: Utc::now(),
                }
            } else {
                Trigger::Cron {
                    expr: "0 0 * * * *".into(),
                }
            };
            let mut row = Schedule::new(
                &schedule_id,
                trigger,
                "offline wake",
                ScheduleTarget::Pinned {
                    session_db_id: id.0.clone(),
                },
            );
            row.max_fires = Some(1);
            fx.adb.upsert_schedule(row.clone()).await.unwrap();
            let mut payload =
                pinned_schedule_payload(&fx.adb.id().to_string(), &schedule_id, &row.prompt, &id.0);
            payload.one_shot = one_shot;
            let agent_before = fx.adb.database().snapshot().await.unwrap();
            let session_before = legacy.snapshot().await.unwrap();
            let calls_before = fx.model.recorded_calls().len();
            let fires_before = fx.adb.list_schedule_fires().await.unwrap().len();
            if !paired {
                fx.model.push_text(&schedule_id);
            }
            let result = Box::pin(fx.server.fire_agent_schedule(payload)).await;
            let stored = fx.adb.find_schedule(&schedule_id).await.unwrap();
            let fires = fx.adb.list_schedule_fires().await.unwrap();
            if paired {
                assert_eq!(result.unwrap_err().to_string(), FORMAT_REFUSAL);
                assert_eq!(
                    stored.as_ref(),
                    Some(&row),
                    "refusal must not retire or account a fire"
                );
                assert_eq!(fx.adb.database().snapshot().await.unwrap(), agent_before);
                assert_eq!(fires.len(), fires_before);
                assert_eq!(fx.model.recorded_calls().len(), calls_before);
                assert!(fx.host.recorded_calls().is_empty());
            } else {
                result.unwrap();
                if one_shot {
                    assert!(stored.is_none());
                } else {
                    let stored = stored.unwrap();
                    assert!(!stored.enabled);
                    assert_eq!(stored.fire_count, 1);
                }
                assert_eq!(fires.len(), fires_before + 1);
                assert!(
                    fires
                        .iter()
                        .any(|fire| fire.schedule_id == schedule_id && fire.session_db_id == id.0)
                );
                assert_eq!(fx.model.recorded_calls().len(), calls_before + 1);
                let current = legacy.snapshot().await.unwrap();
                assert_ne!(current, session_before);
                assert!(
                    Session::entries_at_snapshot(&legacy, &current)
                        .await
                        .unwrap()
                        .iter()
                        .any(|e| e.content == schedule_id)
                );
            }
            assert!(!fx.server.processing.lock().await.contains(&id.0));
        }
    }
    assert_eq!(paired.snapshot().await.unwrap(), before);
    fx.assert_paired_readable(&paired_id).await;
    fx.server.shutdown().await;
}
