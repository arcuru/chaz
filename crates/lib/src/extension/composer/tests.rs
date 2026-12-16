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

#[tokio::test]
async fn composer_counter_works_on_both_install_paths() {
    for client in [false, true] {
        let (_instance, registry) = crate::test_support::fresh_session_registry().await;
        let peer = crate::extension::test_doubles::test_peer_handles(registry.clone());
        let agent =
            crate::agent_db::ensure_agent_db(&mut *registry.user_for_tests().await, "default")
                .await
                .unwrap();
        let agent_db = agent.db.database();
        peer.agent_index.register(crate::hosted_index::DbEntry {
            db_id: agent.db.id(),
            display_name: "default".into(),
            pubkey: agent.pubkey,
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
        let server = Server::new(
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
        );
        let (id, first) = registry.create_session(None).await.unwrap();
        let (_, second) = registry.create_session(None).await.unwrap();
        for db in [&first, &second] {
            toggle(db, "counter", true).await;
        }
        let view = |db| server.composer_view(db, "default");
        let key = |db| server.apply_composer_key(db, "default", "counter", 4, || true);
        let count = |snapshot: ComposerView| snapshot.rows["counter"].above.clone().unwrap();
        assert_eq!(count(view(&first).await.unwrap()), "Count: 0");
        let tips = first.snapshot().await.unwrap();
        let (a, b) = tokio::join!(key(&first), key(&first));
        a.unwrap();
        b.unwrap();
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
            .apply_composer_key(&first, "default", "counter", 4, || {
                checks.fetch_add(1, Ordering::Relaxed) < 3
            })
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
        assert!(collision.diagnostics.iter().any(|line| line.contains("F4")));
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
            .apply_composer_key(&first, "default", "other-counter", 5, || true)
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
            .apply_composer_key(&first, "default", "other-counter", 5, || true)
            .await
            .unwrap_err();
    }
}
