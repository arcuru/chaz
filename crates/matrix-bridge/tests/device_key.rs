use std::process::Command;
use std::time::Duration;

use eidetica::backend::database::InMemory;
use eidetica::crdt::Doc;
use eidetica::sync::{Address, DatabaseTicket};
use eidetica::{Instance, NewAccount};

fn matrix_cli() -> Command {
    let binary = std::env::var_os("NEXTEST_BIN_EXE_chaz-matrix")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_chaz-matrix").into());
    Command::new(binary)
}

#[test]
fn device_key_rejects_maintenance_before_reading_config() {
    let dir = tempfile::tempdir().unwrap();
    let absent_config = dir.path().join("absent.yaml");
    for command in [["settings", "init"], ["keys", "status"], ["rooms", "list"]] {
        let output = matrix_cli()
            .arg("--config")
            .arg(&absent_config)
            .arg("--print-device-key")
            .args(command)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{command:?}");
        assert!(output.stdout.is_empty(), "{command:?}");
        assert!(
            stderr.contains("`--print-device-key` cannot be combined with a maintenance command"),
            "{command:?}: {stderr}"
        );
    }
}

#[test]
fn device_key_refuses_service_before_connecting() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("bridge.yaml");
    let state = dir.path().join("state");
    std::fs::write(
        &config,
        format!(
            "\
agent_config_dir: '{0}'
state_dir: '{0}'
execution: client
unlock_password: unused
eidetica:
  connection: 'unix://{1}'
  login:
    username: chaz
    password: unused
",
            state.display(),
            dir.path().join("absent.sock").display(),
        ),
    )
    .unwrap();
    let output = matrix_cli()
        .arg("--config")
        .arg(&config)
        .arg("--print-device-key")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        stderr.contains("--print-device-key requires a direct owner with eidetica.sync"),
        "{stderr}"
    );
    assert!(!state.exists());
}

#[tokio::test]
async fn device_key_ignores_startup_tickets_and_http_peers() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("bridge.yaml");
    let connection = format!("sqlite://{}", dir.path().join("eidetica.db").display());
    let (local, account) = Instance::connect_or_create(
        format!("{connection}?mode=rwc"),
        NewAccount::with_password("chaz-matrix", "test-password"),
    )
    .await
    .unwrap();
    assert!(account.is_some());
    let expected_key = local.id();
    drop((account, local));

    let (peer, mut user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("peer", "test-password"),
    )
    .await
    .unwrap();
    let key = user.get_default_key().unwrap();
    let db = user.create_database(Doc::new(), &key).await.unwrap();
    // Reserve a loopback port without listening so the ticket cannot reach a peer.
    let offline = tokio::net::TcpSocket::new_v4().unwrap();
    offline.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let address = offline.local_addr().unwrap().to_string();
    let ticket =
        DatabaseTicket::with_addresses(db.root_id().clone(), vec![Address::http(&address)]);

    std::fs::write(
        &config,
        format!(
            "\
agent_config_dir: '{state}'
state_dir: '{state}'
execution: client
unlock_password: unused
eidetica:
  connection: '{connection}'
  login:
    username: chaz-matrix
    password: test-password
  sync:
    http_listen: '127.0.0.1:0'
    http_peers:
      - {{ device_key: '{peer_key}', database: '{tree}', address: '{address}' }}
    tickets: ['{ticket}']
",
            state = dir.path().display(),
            peer_key = peer.id(),
            tree = db.root_id(),
        ),
    )
    .unwrap();

    let output = tokio::time::timeout(
        Duration::from_secs(30),
        tokio::process::Command::from(matrix_cli())
            .arg("--config")
            .arg(&config)
            .arg("--print-device-key")
            .env("NO_PROXY", "127.0.0.1")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("device key lookup should not wait for sync")
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, format!("{expected_key}\n").as_bytes());

    let reopened = Instance::connect(&connection).await.unwrap();
    reopened.enable_sync().await.unwrap();
    let sync = reopened.sync().unwrap();
    assert!(sync.list_peers().await.unwrap().is_empty());
    assert!(sync.get_tree_peers(db.root_id()).await.unwrap().is_empty());
}
