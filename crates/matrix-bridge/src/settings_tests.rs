use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use chaz_core::config::{EideticaConfig, EideticaLoginConfig, ExecutionRole};
use chaz_core::session::roots::REFERENCE_NAMESPACE;
use eidetica::backend::database::InMemory;
use eidetica::service::ServiceServer;
use eidetica::{Instance, NewAccount};
use tokio::sync::watch;

use super::*;

fn runtime_config(connection: String) -> Config {
    Config {
        eidetica: Some(EideticaConfig {
            connection,
            login: EideticaLoginConfig {
                username: "chaz".into(),
                password: Some("test-account".into()),
            },
            sync: None,
        }),
        execution: Some(ExecutionRole::Client),
        ..Config::default()
    }
}

fn bridge_config() -> MatrixBridgeConfig {
    serde_yaml::from_str(
        r#"
label: matrix
unlock_password: test-unlock
logins:
  - agent: example
    type: matrix
    homeserver_url: https://example.invalid
    username: "@chaz:example"
    password: test-login
"#,
    )
    .unwrap()
}

#[tokio::test]
async fn settings_commands_refuse_direct_before_the_connector_checks_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("bridge-state");
    let store = base.join("absent.db");
    let config = runtime_config(format!("sqlite://{}", store.display()));
    let bridge_cfg = bridge_config();
    for command in [
        SettingsCommand::Init,
        SettingsCommand::Repair {
            full_id: ID::from_dagcbor_bytes(b"unused-root").to_string(),
        },
    ] {
        // If the connector runs first, it reports the missing SQLite store
        // rather than refusing the direct connection.
        let err = run_settings(&config, &bridge_cfg, &base, command)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "`settings` requires an Eidetica service connection"
        );
        assert!(!base.exists());
    }
}

#[tokio::test]
async fn unix_service_settings_init_reconnect_and_repair_keep_the_original_root() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = dir.path().join("service.sock");
        let base = dir.path().join("bridge-state");
        let config = runtime_config(format!("unix://{}", socket.display()));
        let bridge_cfg = bridge_config();
        let (owner, _) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("chaz", "test-account"),
        )
        .await
        .unwrap();
        let service = ServiceServer::bind(owner.clone(), &socket).await.unwrap();
        let (shutdown, receiver) = watch::channel(());
        let task = tokio::spawn(service.run(receiver));

        run_settings(&config, &bridge_cfg, &base, SettingsCommand::Init)
            .await
            .unwrap();
        let connected = instance::connect(&config).await.unwrap();
        let initial = service_settings::load(&connected.user, &bridge_cfg)
            .await
            .unwrap();
        assert_eq!(
            initial.2,
            vec![bridge_cfg.logins[0].to_credentials().unwrap().1]
        );
        let root = initial.0.to_string();
        let room_mode = r#"["room_mode","@chaz:example","!room:example"]"#;
        let db = open_generation_settings(&connected.user, &root)
            .await
            .unwrap();
        db.set_setting(room_mode, "threaded-sessions")
            .await
            .unwrap();
        let tips = db.database().snapshot().await.unwrap().tips().to_vec();
        let key_count = connected.user.list_keys().unwrap().len();
        let db_count = connected.user.databases().await.unwrap().len();
        // Unlink the reference for label `matrix` (encoded as UTF-8 hex).
        assert!(
            connected
                .user
                .remove_reference(REFERENCE_NAMESPACE, "matrix-settings-6d6174726978")
                .await
                .unwrap()
        );
        drop(db);
        drop(connected);
        drop(shutdown);
        task.await.unwrap().unwrap();

        // Restart only the disposable socket server, retaining its backend.
        let service = ServiceServer::bind(owner, &socket).await.unwrap();
        let (shutdown, receiver) = watch::channel(());
        let task = tokio::spawn(service.run(receiver));
        let connected = instance::connect(&config).await.unwrap();
        let err = service_settings::load(&connected.user, &bridge_cfg)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not initialized"), "{err:#}");
        // The generation reopen uses the pinned root, not the now-missing reference.
        let db = open_generation_settings(&connected.user, &root)
            .await
            .unwrap();
        assert_eq!(
            db.get_setting(room_mode).await.unwrap().as_deref(),
            Some("threaded-sessions")
        );
        drop(db);
        drop(connected);

        run_settings(
            &config,
            &bridge_cfg,
            &base,
            SettingsCommand::Repair {
                full_id: root.clone(),
            },
        )
        .await
        .unwrap();
        let connected = instance::connect(&config).await.unwrap();
        assert_eq!(
            service_settings::load(&connected.user, &bridge_cfg)
                .await
                .unwrap(),
            initial
        );
        let db = open_generation_settings(&connected.user, &root)
            .await
            .unwrap();
        assert_eq!(
            db.database().snapshot().await.unwrap().tips(),
            tips.as_slice()
        );
        assert_eq!(connected.user.list_keys().unwrap().len(), key_count);
        assert_eq!(connected.user.databases().await.unwrap().len(), db_count);
        assert!(!base.exists());
        drop(db);
        drop(connected);
        drop(shutdown);
        task.await.unwrap().unwrap();
    })
    .await
    .expect("disposable Unix service settings regression timed out");
}
