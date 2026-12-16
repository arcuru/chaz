use super::*;
use crate::extension::{Extension, ExtensionEvent, HookKind, ScopeCtx, append_event};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

struct Counter {
    installed: Arc<AtomicUsize>,
    collision: bool,
}

impl Extension for Counter {
    fn name(&self) -> &'static str {
        if self.collision {
            "other-counter"
        } else {
            "counter"
        }
    }
    fn supported_hooks(&self) -> &[HookKind] {
        &[]
    }
    fn instantiate<'a>(
        &'a self,
        _: ScopeCtx<'a>,
    ) -> crate::extension::instance::InstantiateFuture<'a> {
        self.installed.fetch_add(1, Ordering::Relaxed);
        let manifest = self.manifest();
        Box::pin(async move {
            Ok(Arc::new(crate::extension::instance::LegacyInstance::new(manifest)) as _)
        })
    }
    fn composer_ui(&self) -> Option<&'static ComposerUi> {
        const INCREMENT: ComposerShortcut = ComposerShortcut {
            function_key: 4,
            reduce: |state| Ok(json!(state.as_u64().unwrap() + 1)),
        };
        static COUNTER: ComposerUi = ComposerUi {
            state_version: 1,
            initial_state: || json!(0),
            validate_state: |value| value.as_u64().is_some(),
            project: |value| {
                Ok(ComposerText {
                    above: Some(format!("Count: {value}")),
                    below: Some("F4: increment".into()),
                })
            },
            shortcuts: &[INCREMENT],
        };
        static OTHER: ComposerUi = ComposerUi {
            project: |_| Ok(ComposerText::default()),
            shortcuts: &[
                INCREMENT,
                ComposerShortcut {
                    function_key: 2,
                    ..INCREMENT
                },
                ComposerShortcut {
                    function_key: 5,
                    ..INCREMENT
                },
            ],
            ..COUNTER
        };
        Some(if self.collision { &OTHER } else { &COUNTER })
    }
}

async fn toggle(db: &Database, name: &str, enabled: bool) {
    let timestamp = chrono::Utc::now();
    append_event(
        db,
        if enabled {
            ExtensionEvent::Activated {
                name: name.into(),
                extension_ref: ExtensionRef::builtin(name),
                timestamp,
            }
        } else {
            ExtensionEvent::Deactivated {
                name: name.into(),
                timestamp,
            }
        },
    )
    .await
    .unwrap();
}

async fn counter_server(
    registry: Arc<SessionRegistry>,
    agent: &crate::agent_db::BootstrappedAgent,
    client: bool,
) -> Arc<Server> {
    let peer = crate::extension::test_doubles::test_peer_handles(registry.clone());
    peer.agent_index.register(crate::hosted_index::DbEntry {
        db_id: agent.db.id(),
        display_name: "default".into(),
        pubkey: agent.pubkey.clone(),
    });
    let mut hub = ExtensionHub::new();
    hub.set_peer_handles(peer.clone());
    let installed = Arc::new(AtomicUsize::new(0));
    let providers: Vec<Arc<dyn Extension>> = [false, true]
        .into_iter()
        .map(|collision| {
            Arc::new(Counter {
                installed: installed.clone(),
                collision,
            }) as Arc<dyn Extension>
        })
        .collect();
    if client {
        hub.install_commands(providers).await
    } else {
        hub.install_all(providers).await
    }
    .unwrap();
    assert_eq!(
        installed.load(Ordering::Relaxed),
        if client { 0 } else { 2 }
    );
    Server::new(
        registry.clone(),
        registry.agents.clone(),
        peer.agent_index.clone(),
        peer.memory_bank_index.clone(),
        peer.skill_bank_index.clone(),
        peer.tool_registry.clone(),
        Arc::new(crate::tool::ToolPolicyRegistry::empty()),
        crate::test_support::permissive_security(),
        Default::default(),
        Default::default(),
        Arc::new(crate::tool_host::NativeToolHost::new()),
        Arc::new(hub),
        crate::backends::BackendManager::new(&None, crate::test_support::empty_secrets().await),
        peer.mcp_registry.clone(),
        None,
    )
}

fn count(snapshot: ComposerView) -> String {
    snapshot.rows["counter"].above.clone().unwrap()
}

#[tokio::test]
async fn composer_counter_works_on_both_install_paths() {
    for client in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let lock_dir = || {
            let path = directory.path().join("locks");
            move || Ok(path)
        };
        let (_instance, registry) = crate::test_support::fresh_session_registry().await;
        let agent =
            crate::agent_db::ensure_agent_db(&mut *registry.user_for_tests().await, "default")
                .await
                .unwrap();
        let server = counter_server(registry.clone(), &agent, client).await;
        let agent_db = agent.db.database();
        let (id, first) = registry.create_session(None).await.unwrap();
        let (_, second) = registry.create_session(None).await.unwrap();
        for db in [&first, &second] {
            toggle(db, "counter", true).await;
        }
        let view = |db| server.composer_view(db, "default");
        let key =
            |db| server.apply_composer_key_in(db, "default", "counter", 4, || true, lock_dir());
        let initial = view(&first).await.unwrap();
        assert_eq!(
            initial.rows["counter"].below.as_deref(),
            Some("F4: increment")
        );
        assert_eq!(count(initial), "Count: 0");
        let tips = first.snapshot().await.unwrap();
        key(&first).await.unwrap();
        key(&first).await.unwrap();
        assert_eq!(
            first.snapshot().await.unwrap(),
            tips,
            "shortcut never writes the session log"
        );
        assert_eq!(count(view(&second).await.unwrap()), "Count: 0");
        let reopened = registry.bind_session_for_observation(&id.0).await.unwrap();
        assert_eq!(count(view(&reopened).await.unwrap()), "Count: 2");

        let checks = AtomicUsize::new(0);
        server
            .apply_composer_key_in(
                &first,
                "default",
                "counter",
                4,
                || checks.fetch_add(1, Ordering::Relaxed) < 3,
                lock_dir(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            checks.load(Ordering::Relaxed),
            4,
            "retired immediately before commit"
        );
        assert_eq!(count(view(&first).await.unwrap()), "Count: 2");

        for scope in [&first, agent_db] {
            toggle(scope, "counter", false).await;
            assert!(view(&first).await.unwrap().rows.is_empty());
            key(&first).await.unwrap_err();
            toggle(scope, "counter", true).await;
            assert_eq!(count(view(&first).await.unwrap()), "Count: 2");
        }

        toggle(&first, "other-counter", true).await;
        let collision = view(&first).await.unwrap();
        assert_eq!(collision.shortcuts, BTreeMap::from([(5, "other-counter")]));
        assert_eq!(collision.rows["other-counter"], ComposerText::default());
        assert!(collision.diagnostics.iter().any(|line| line.contains("F2")));
        assert!(
            collision
                .diagnostics
                .iter()
                .any(|line| line == "F4: conflicting composer shortcuts (counter, other-counter)")
        );
        key(&first).await.unwrap_err();

        // A corrupt value fails closed per owner; neither reset it nor pin a
        // failure to the session frontier. The other provider can still act.
        let peer_db = registry.chaz_peer();
        let root = id.0.as_str();
        let txn = peer_db.new_transaction().await.unwrap();
        let store = txn
            .get_store::<DocStore>(&store_name("counter"))
            .await
            .unwrap();
        let saved = store.get_string(root).await.unwrap();
        store
            .set_string(root, r#"{"version":9,"value":99}"#)
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let tips = first.snapshot().await.unwrap();
        let view_while_corrupt = view(&first).await.unwrap();
        assert!(!view_while_corrupt.rows.contains_key("counter"));
        assert!(view_while_corrupt.rows.contains_key("other-counter"));
        server
            .apply_composer_key_in(&first, "default", "other-counter", 5, || true, lock_dir())
            .await
            .unwrap();
        let txn = peer_db.new_transaction().await.unwrap();
        let store = txn
            .get_store::<DocStore>(&store_name("counter"))
            .await
            .unwrap();
        assert_eq!(
            store.get_string(root).await.unwrap(),
            r#"{"version":9,"value":99}"#
        );
        store.set_string(root, saved).await.unwrap();
        txn.commit().await.unwrap();
        assert_eq!(first.snapshot().await.unwrap(), tips);
        assert_eq!(count(view(&first).await.unwrap()), "Count: 2");

        let pubkey = registry.user_for_tests().await.get_default_key().unwrap();
        let txn = first.new_transaction().await.unwrap();
        txn.get_settings()
            .unwrap()
            .set_auth_key(
                &pubkey,
                eidetica::auth::types::AuthKey::active(None, eidetica::auth::Permission::Read),
            )
            .await
            .unwrap();
        txn.commit().await.unwrap();
        assert!(view(&first).await.is_err());
        server
            .apply_composer_key_in(&first, "default", "other-counter", 5, || true, lock_dir())
            .await
            .unwrap_err();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn composer_unix_clients_reject_overlapping_write_and_reopen() {
    use std::{sync::Mutex, time::Duration};
    use tokio::sync::{oneshot, watch};

    tokio::time::timeout(
        Duration::from_secs(30),
        Box::pin(async {
            let dir = tempfile::tempdir().unwrap();
            let lock_dir = dir.path().join("locks");
            let socket = dir.path().join("composer.sock");
            let (owner, registry) = crate::test_support::fresh_session_registry().await;
            let agent =
                crate::agent_db::ensure_agent_db(&mut *registry.user_for_tests().await, "default")
                    .await
                    .unwrap();
            let (id, local) = registry.create_session(None).await.unwrap();
            toggle(&local, "counter", true).await;
            let tips = local.snapshot().await.unwrap();
            let service = eidetica::service::ServiceServer::bind(owner, &socket)
                .await
                .unwrap();
            let (shutdown, rx) = watch::channel(());
            let service = tokio::spawn(service.run(rx));
            let connect = || async {
                let instance = eidetica::Instance::connect(format!("unix://{}", socket.display()))
                    .await
                    .unwrap();
                let user = instance
                    .login_account("test", "test-password")
                    .await
                    .unwrap();
                let client = Arc::new(
                    SessionRegistry::new(instance, user, registry.agents.clone())
                        .await
                        .unwrap(),
                );
                assert_eq!(client.chaz_peer().root_id(), registry.chaz_peer().root_id());
                let db = client.bind_session_for_observation(&id.0).await.unwrap();
                (counter_server(client, &agent, true).await, db)
            };
            let (a, first) = connect().await;
            let (b, second) = connect().await;
            let retry_lock = || {
                let path = lock_dir.clone();
                move || Ok(path)
            };
            assert_eq!(
                count(b.composer_view(&second, "default").await.unwrap()),
                "Count: 0"
            );

            let bad_path = lock_dir.join("missing-parent").join("locks");
            let err = b
                .apply_composer_key_in(
                    &second,
                    "default",
                    "counter",
                    4,
                    || true,
                    move || Ok(bad_path),
                )
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), "composer write lock unavailable");
            assert_eq!(
                count(b.composer_view(&second, "default").await.unwrap()),
                "Count: 0"
            );

            let (staged, staged_rx) = oneshot::channel();
            let staged = Mutex::new(Some(staged));
            let (release, release_rx) = std::sync::mpsc::channel();
            let release_rx = Mutex::new(release_rx);
            let checks = AtomicUsize::new(0);
            let write_lock = retry_lock();
            let first_write = tokio::spawn(async move {
                a.apply_composer_key_in(
                    &first,
                    "default",
                    "counter",
                    4,
                    || {
                        // Pause immediately before commit, after reading and staging
                        // state, so the overlap detects a missing or short-lived lock.
                        if checks.fetch_add(1, Ordering::Relaxed) == 3 {
                            staged.lock().unwrap().take().unwrap().send(()).unwrap();
                            release_rx
                                .lock()
                                .unwrap()
                                .recv_timeout(Duration::from_secs(10))
                                .unwrap();
                        }
                        true
                    },
                    write_lock,
                )
                .await
                .unwrap();
            });
            staged_rx.await.unwrap();
            let overlap = b
                .apply_composer_key_in(&second, "default", "counter", 4, || true, retry_lock())
                .await;
            release.send(()).unwrap();
            first_write.await.unwrap();
            assert_eq!(
                overlap.unwrap_err().to_string(),
                "composer write busy; retry shortcut"
            );

            // B is still the same client that read 0: its retry must see A's
            // committed 1 rather than using its cached initial observation.
            b.apply_composer_key_in(&second, "default", "counter", 4, || true, retry_lock())
                .await
                .unwrap();
            drop((b, second));
            let (restarted, db) = connect().await;
            assert_eq!(
                count(restarted.composer_view(&db, "default").await.unwrap()),
                "Count: 2"
            );
            assert_eq!(db.snapshot().await.unwrap(), tips);
            drop((restarted, db));
            drop(shutdown);
            service.await.unwrap().unwrap();
        }),
    )
    .await
    .expect("composer Unix fixture timed out");
}
