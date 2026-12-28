//! Real --print submission with an empty sender roster on a disposable service.
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use chaz_core::agent::AgentRegistry;
use chaz_core::session::{EntryType, Session, SessionRegistry};
use eidetica::auth::types::{AuthKey, Permission, SigKey};
use eidetica::{Instance, NewAccount, backend::database::InMemory, service::ServiceServer};
use serde_json::json;
use tokio::process::Command;
use tokio::time::{sleep, timeout};

const PASSWORD: &str = "test-password";
const NAME: &str = "agentless-session";
const PROMPT: &str = "fixture prompt";
const WARNING: &str = "Warning: Prompt saved, but this invocation cannot match a reply. Check the session before resubmitting.";
const DEADLINE: Duration = Duration::from_secs(20);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn print_warns_only_after_saving_with_an_empty_roster() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("eidetica.sock");
    let (owner, user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("fixture", PASSWORD),
    )
    .await
    .unwrap();
    user.admin()
        .await
        .unwrap()
        .create_account(NewAccount::with_password("reader", PASSWORD))
        .await
        .unwrap();
    let registry = SessionRegistry::new(owner.clone(), user, Arc::new(AgentRegistry::default()))
        .await
        .unwrap();
    let (id, db) = registry.create_session(Some("cli")).await.unwrap();
    registry.set_session_name(&id.0, NAME.into()).await.unwrap();

    // Let the second account bind the name in its own index, then make its
    // existing binding read-only so it reaches the actual prompt append.
    let mut reader = owner.login_account("reader", PASSWORD).await.unwrap();
    let key = reader.get_default_key().unwrap();
    let grant = async |permission| {
        let txn = db.new_transaction().await.unwrap();
        txn.get_settings()
            .unwrap()
            .set_auth_key(&key, AuthKey::active(Some("reader"), permission))
            .await
            .unwrap();
        txn.commit().await.unwrap();
    };
    grant(Permission::Write(0)).await;
    reader
        .map_key(&key, db.root_id(), SigKey::from_pubkey(&key))
        .await
        .unwrap();
    let reader = SessionRegistry::new(owner.clone(), reader, Arc::new(AgentRegistry::default()))
        .await
        .unwrap();
    reader.set_session_name(&id.0, NAME.into()).await.unwrap();
    grant(Permission::Read).await;

    let service = ServiceServer::bind(owner, &socket).await.unwrap();
    let (shutdown, receiver) = tokio::sync::watch::channel(());
    let service_task = tokio::spawn(service.run(receiver));
    let stub = wiremock::MockServer::start().await;
    let command = |user: &str| {
        let config_path = dir.path().join(format!("{user}.yaml"));
        let config = json!({
            "state_dir": dir.path().join(user), "execution": "client",
            "eidetica": {"connection": format!("unix://{}", socket.display()),
                         "login": {"username": user, "password": PASSWORD}},
            "backends": [{"name":"stub", "type":"openaicompatible", "api_base":format!("{}/v1",stub.uri()), "api_key":"not-a-real-key", "models":[{"name":"stub"}]}],
            "default_agents": [],
        });
        std::fs::write(&config_path, serde_yaml::to_string(&config).unwrap()).unwrap();
        let binary = std::env::var_os("NEXTEST_BIN_EXE_chaz")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_chaz").into());
        let mut command = Command::new(binary);
        command
            .env_clear()
            .env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path())
            .envs(std::env::var_os("LD_LIBRARY_PATH").map(|v| ("LD_LIBRARY_PATH", v)))
            .envs(std::env::var_os("SSL_CERT_FILE").map(|v| ("SSL_CERT_FILE", v)))
            .arg("--config")
            .arg(config_path)
            .kill_on_drop(true);
        command
    };

    let rejected = timeout(
        DEADLINE,
        command("reader")
            .args(["--session", NAME, "--print", PROMPT])
            .output(),
    )
    .await
    .expect("read-only print did not exit")
    .unwrap();
    let stderr = String::from_utf8_lossy(&rejected.stderr);
    assert!(!rejected.status.success(), "{stderr}");
    assert!(stderr.contains("failed to commit to eidetica"), "{stderr}");
    assert!(!stderr.contains("Prompt saved"), "{stderr}");
    assert!(rejected.stdout.is_empty());
    assert!(
        Session::try_new(id.clone(), db.clone())
            .await
            .unwrap()
            .entries()
            .is_empty()
    );

    let cmd = timeout(
        DEADLINE,
        command("fixture")
            .args(["cmd", "/agents", "--session", NAME])
            .output(),
    )
    .await
    .expect("cmd did not exit")
    .unwrap();
    assert!(
        cmd.status.success(),
        "{}",
        String::from_utf8_lossy(&cmd.stderr)
    );
    assert!(String::from_utf8_lossy(&cmd.stdout).contains("No Living Agents attached"));
    assert!(!String::from_utf8_lossy(&cmd.stderr).contains("Prompt saved"));

    let stdout = dir.path().join("print.stdout");
    let stderr = dir.path().join("print.stderr");
    let mut print = command("fixture")
        .args(["--session", NAME, "--print", PROMPT])
        .stdout(Stdio::from(std::fs::File::create(&stdout).unwrap()))
        .stderr(Stdio::from(std::fs::File::create(&stderr).unwrap()))
        .spawn()
        .unwrap();
    let session = timeout(DEADLINE, async {
        loop {
            let session = Session::try_new(id.clone(), db.clone()).await.unwrap();
            if !session.entries().is_empty() {
                break session;
            }
            assert!(
                print.try_wait().unwrap().is_none(),
                "print exited before saving: {}",
                std::fs::read_to_string(&stderr).unwrap()
            );
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("print did not save the prompt");
    let [entry] = session.entries() else {
        panic!("expected exactly one stored prompt");
    };
    assert_eq!(entry.entry_type, EntryType::Message);
    assert_eq!(entry.sender, "user");
    assert_eq!(entry.content, PROMPT);

    let read_stderr = || std::fs::read_to_string(&stderr).unwrap();
    timeout(Duration::from_secs(3), async {
        while !read_stderr().lines().any(|line| line == WARNING) {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "prompt was stored but no warning appeared: {:?}",
            read_stderr()
        )
    });
    assert!(
        timeout(Duration::from_millis(200), print.wait())
            .await
            .is_err(),
        "warning must not end the wait"
    );
    timeout(DEADLINE, print.kill()).await.unwrap().unwrap();
    assert_eq!(read_stderr().matches("Prompt saved").count(), 1);
    assert!(std::fs::read(stdout).unwrap().is_empty());
    assert!(stub.received_requests().await.unwrap().is_empty());

    drop(shutdown);
    timeout(DEADLINE, service_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
