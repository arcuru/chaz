//! A real `chaz daemon` against a disposable Eidetica service and model stub:
//! repeated Eidetica service restarts and an ordinary executor restart each still
//! produce exactly one actual reply per accepted message, with no replay.
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chaz_core::agent::AgentRegistry;
use chaz_core::agent_db::{AgentDbConfig, AgentMeta, create_agent_db};
use chaz_core::config::{EideticaConfig, EideticaLoginConfig, ExecutionRole};
use chaz_core::hosted_index::DbEntry;
use chaz_core::session::{EntryType, Session, SessionEntry, SessionRegistry};
use chaz_core::types::ConversationId;
use eidetica::backend::database::InMemory;
use eidetica::service::ServiceServer;
use eidetica::{Instance, NewAccount};
use serde_json::json;
use tokio::sync::watch;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const USER: &str = "reconnect";
const PASSWORD: &str = "test-password";

struct Service {
    shutdown: watch::Sender<()>,
    task: tokio::task::JoinHandle<eidetica::Result<()>>,
}

async fn start_service(owner: &Instance, socket: &Path) -> Service {
    let _ = std::fs::remove_file(socket);
    let server = ServiceServer::bind(owner.clone(), socket).await.unwrap();
    let (shutdown, receiver) = watch::channel(());
    Service {
        shutdown,
        task: tokio::spawn(server.run(receiver)),
    }
}

impl Service {
    async fn stop(self) {
        drop(self.shutdown);
        self.task.await.unwrap().unwrap();
    }
}

fn spawn_daemon(dir: &Path, config: &Path, run: usize) -> tokio::process::Child {
    let binary = std::env::var_os("NEXTEST_BIN_EXE_chaz")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_chaz").into());
    tokio::process::Command::new(binary)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env(
            "LD_LIBRARY_PATH",
            std::env::var_os("LD_LIBRARY_PATH").unwrap_or_default(),
        )
        .envs(std::env::var_os("SSL_CERT_FILE").map(|v| ("SSL_CERT_FILE", v)))
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir)
        .arg("--config")
        .arg(config)
        .arg("daemon")
        .kill_on_drop(true)
        // Daemon mode logs to stdout.
        .stdout(std::fs::File::create(dir.join(format!("daemon-{run}.stdout"))).unwrap())
        .stderr(std::fs::File::create(dir.join(format!("daemon-{run}.stderr"))).unwrap())
        .spawn()
        .unwrap()
}

async fn stop_daemon(mut child: tokio::process::Child) -> std::process::ExitStatus {
    let pid = child.id().unwrap().to_string();
    assert!(
        std::process::Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    tokio::time::timeout(Duration::from_secs(20), child.wait())
        .await
        .expect("daemon must stop on SIGTERM")
        .unwrap()
}

fn diagnostics(dir: &Path) -> String {
    let mut out = String::new();
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("daemon-")
            && let Ok(text) = std::fs::read_to_string(entry.path())
        {
            out.push_str(&format!(
                "==> {name}
{text}
"
            ));
        }
    }
    out
}

async fn client(socket: &Path) -> (Arc<SessionRegistry>, eidetica::Instance) {
    let settings = EideticaConfig {
        connection: format!("unix://{}", socket.display()),
        login: EideticaLoginConfig {
            username: USER.into(),
            password: Some(PASSWORD.into()),
        },
        sync: None,
    };
    let connected = chaz_core::instance::connect_with(&settings, ExecutionRole::Client)
        .await
        .unwrap();
    let instance = connected.instance.clone();
    let registry = SessionRegistry::new(
        connected.instance,
        connected.user,
        Arc::new(AgentRegistry::default()),
    )
    .await
    .unwrap();
    (Arc::new(registry), instance)
}

async fn write_user_message(registry: &SessionRegistry, sid: &str, content: &str) {
    let (_, db) = registry.open_session(sid).await.unwrap();
    let mut session = Session::try_new(ConversationId(sid.into()), db)
        .await
        .unwrap();
    session
        .add_entry(SessionEntry {
            sender: "user".into(),
            content: content.into(),
            timestamp: chrono::Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
}

async fn agent_replies(registry: &SessionRegistry, sid: &str) -> Vec<String> {
    let (_, db) = registry.open_session(sid).await.unwrap();
    let session = Session::try_new(ConversationId(sid.into()), db)
        .await
        .unwrap();
    session
        .entries()
        .iter()
        .filter(|entry| entry.sender == "chaz" && entry.entry_type == EntryType::Message)
        .map(|entry| entry.content.clone())
        .collect()
}

async fn await_replies(registry: &SessionRegistry, sid: &str, expected: usize, dir: &Path) {
    let waited = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if agent_replies(registry, sid).await.len() >= expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    if waited.is_err() {
        panic!(
            "no reply #{expected}: {:?}\n{}",
            agent_replies(registry, sid).await,
            diagnostics(dir)
        );
    }
}

fn chat_requests(requests: &[wiremock::Request]) -> usize {
    requests
        .iter()
        .filter(|request| request.url.path() == "/v1/chat/completions")
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn service_and_executor_restarts_each_still_reply_exactly_once() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket: PathBuf = dir.path().join("eidetica.sock");
    let (owner, mut owner_user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password(USER, PASSWORD),
    )
    .await
    .unwrap();
    // Provision the referenced roots as the owner; service clients only open them.
    chaz_core::session::roots::open(
        &mut owner_user,
        chaz_core::session::roots::RootSetup::Initialize,
    )
    .await
    .unwrap();
    let (agent_db, pubkey) = create_agent_db(
        &mut owner_user,
        "chaz",
        &AgentDbConfig {
            system_prompt: "fixture".into(),
            model: Some("stub".into()),
            ..Default::default()
        },
        &AgentMeta {
            display_name: Some("chaz".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let agent = DbEntry {
        db_id: agent_db.id(),
        display_name: "chaz".into(),
        pubkey,
    };

    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"choices":[{"message":{"role":"assistant","content":"stub reply"}, "finish_reason":"stop"}]})))
        .mount(&model)
        .await;
    Mock::given(method("GET")).and(path("/v1/models")).respond_with(ResponseTemplate::new(200).set_body_json(json!({"object":"list", "data":[{"id":"stub", "object":"model", "created":0, "owned_by":"fixture"}]}))).mount(&model).await;
    let config = json!({
        "state_dir": dir.path().join("state"), "execution": "executor",
        "eidetica": {"connection": format!("unix://{}", socket.display()), "login": {"username": USER, "password": PASSWORD}},
        "backends": [{"name": "stub", "type": "openaicompatible", "api_base": format!("{}/v1", model.uri()), "api_key": "not-a-real-key", "models": [{"name": "stub"}]}],
        "default_agents": ["chaz"],
    });
    let config_path = dir.path().join("config.yaml");
    std::fs::write(&config_path, serde_yaml::to_string(&config).unwrap()).unwrap();

    let service = start_service(&owner, &socket).await;
    let (registry, _client_instance) = client(&socket).await;
    let (_conv, db) = registry.create_session(Some("reconnect")).await.unwrap();
    let sid = db.root_id().to_string();
    registry
        .attach_agent_to_session(&sid, &agent)
        .await
        .unwrap();
    drop(db);

    let daemon = spawn_daemon(dir.path(), &config_path, 1);
    write_user_message(&registry, &sid, "first").await;
    await_replies(&registry, &sid, 1, dir.path()).await;

    // Eidetica service restart under a running daemon: supervision must
    // tear down, reconnect and reconcile, then answer the next message.
    drop(registry);
    service.stop().await;
    let service = start_service(&owner, &socket).await;
    let (registry, _client_instance) = client(&socket).await;
    write_user_message(&registry, &sid, "second").await;
    await_replies(&registry, &sid, 2, dir.path()).await;

    // A reply does not confirm recovery. Wait for the supervisor to re-arm
    // after a successful probe started after startup reconciliation.
    let stdout = dir.path().join("daemon-1.stdout");
    let confirmation = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if std::fs::read_to_string(&stdout)
                .unwrap()
                .contains("Eidetica service recovery confirmed; reconnect re-armed")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    assert!(
        confirmation.is_ok(),
        "no recovery confirmation before the second service restart\n{}",
        diagnostics(dir.path())
    );
    drop(registry);
    service.stop().await;
    let service = start_service(&owner, &socket).await;
    let (registry, _client_instance) = client(&socket).await;
    write_user_message(&registry, &sid, "third").await;
    await_replies(&registry, &sid, 3, dir.path()).await;

    // Ordinary executor restart; the message is accepted while it is down.
    let status = stop_daemon(daemon).await;
    assert!(status.success(), "{status}\n{}", diagnostics(dir.path()));
    write_user_message(&registry, &sid, "fourth").await;
    let daemon = spawn_daemon(dir.path(), &config_path, 2);
    await_replies(&registry, &sid, 4, dir.path()).await;

    // Settle: nothing is answered twice or replayed after either restart.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let replies = agent_replies(&registry, &sid).await;
    let requests = model.received_requests().await.unwrap();
    let status = stop_daemon(daemon).await;
    let logs = diagnostics(dir.path());
    assert!(status.success(), "{status}\n{logs}");
    assert_eq!(replies, ["stub reply"; 4], "{logs}");
    assert_eq!(
        chat_requests(&requests),
        4,
        "one model call per message\n{logs}"
    );
    assert_eq!(
        logs.matches("Eidetica service reconnected").count(),
        2,
        "{logs}"
    );
    assert!(!logs.contains("generation faulted"), "{logs}");
    drop(registry);
    service.stop().await;
}
