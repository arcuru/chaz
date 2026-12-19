//! A real `chaz daemon` against a disposable Eidetica service and model stub:
//! repeated Eidetica service restarts and an ordinary executor restart each still
//! produce exactly one actual reply per accepted message, with no replay.
//! A wedged service during cold or replacement startup must fault without
//! publishing a runtime and still honor a single shutdown signal.
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chaz_core::agent::AgentRegistry;
use chaz_core::agent_db::{AgentDbConfig, AgentMeta, create_agent_db};
use chaz_core::config::{EideticaConfig, EideticaLoginConfig, ExecutionRole};
use chaz_core::hosted_index::DbEntry;
use chaz_core::instance::SERVICE_READ_DEADLINE;
use chaz_core::session::{EntryType, Session, SessionEntry, SessionRegistry};
use chaz_core::types::ConversationId;
use eidetica::backend::database::InMemory;
use eidetica::service::ServiceServer;
use eidetica::service::protocol::{
    Handshake, HandshakeAck, ServerFrame, ServiceRequest, ServiceResponse, read_frame, write_frame,
};
use eidetica::{Instance, NewAccount};
use serde_json::json;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::timeout;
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

fn terminate_daemon(child: &tokio::process::Child) {
    let pid = child.id().unwrap().to_string();
    assert!(
        std::process::Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
}

async fn stop_daemon(mut child: tokio::process::Child) -> std::process::ExitStatus {
    terminate_daemon(&child);
    timeout(Duration::from_secs(20), child.wait())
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

fn chat_requests(requests: &[wiremock::Request]) -> impl Iterator<Item = &wiremock::Request> {
    requests
        .iter()
        .filter(|request| request.url.path() == "/v1/chat/completions")
}

fn latest_user_input(request: &wiremock::Request) -> String {
    let body: serde_json::Value = request.body_json().expect("chat request JSON");
    body["messages"]
        .as_array()
        .expect("chat messages array")
        .iter()
        .rev()
        .find(|message| message["role"] == "user")
        .and_then(|message| message["content"].as_str())
        .expect("latest user message text")
        .to_owned()
}

async fn provision() -> (Instance, DbEntry) {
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

    (owner, agent)
}

async fn configure(dir: &Path, socket: &Path) -> (MockServer, PathBuf) {
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(|request: &wiremock::Request| {
            let reply = format!("stub reply to {}", latest_user_input(request));
            ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"role": "assistant", "content": reply}, "finish_reason": "stop"}]
            }))
        })
        .mount(&model)
        .await;
    Mock::given(method("GET")).and(path("/v1/models")).respond_with(ResponseTemplate::new(200).set_body_json(json!({"object":"list", "data":[{"id":"stub", "object":"model", "created":0, "owned_by":"fixture"}]}))).mount(&model).await;
    let config = json!({
        "state_dir": dir.join("state"), "execution": "executor",
        "eidetica": {"connection": format!("unix://{}", socket.display()), "login": {"username": USER, "password": PASSWORD}},
        "backends": [{"name": "stub", "type": "openaicompatible", "api_base": format!("{}/v1", model.uri()), "api_key": "not-a-real-key", "models": [{"name": "stub"}]}],
        "default_agents": ["chaz"],
    });
    let config_path = dir.join("config.yaml");
    std::fs::write(&config_path, serde_yaml::to_string(&config).unwrap()).unwrap();
    (model, config_path)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn service_and_executor_restarts_each_still_reply_exactly_once() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("eidetica.sock");
    let (owner, agent) = provision().await;
    let (model, config_path) = configure(dir.path(), &socket).await;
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
    assert_eq!(
        replies,
        ["first", "second", "third", "fourth"].map(|input| format!("stub reply to {input}")),
        "one ordered reply per message\n{logs}"
    );
    assert_eq!(
        chat_requests(&requests).count(),
        4,
        "one model call per message\n{logs}"
    );
    assert_eq!(
        chat_requests(&requests)
            .map(latest_user_input)
            .collect::<Vec<_>>(),
        ["first", "second", "third", "fourth"],
        "model requests must follow the accepted inputs in order\n{logs}"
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

const READY: &str = "chaz daemon ready; waiting for shutdown signal";
const PEER_DEFAULTS: &str = "Startup: peer defaults loaded";
const HOSTED_INDICES: &str = "Startup: hosted indices loaded";
const FAULT: &str = "generation faulted";

#[derive(Clone, Copy, Debug)]
enum StallPhase {
    InstanceMetadata,
    Login,
    HostedIndex,
}

async fn wait_for_log(stdout: &Path, text: &str, within: Duration) -> bool {
    timeout(within, async {
        while !std::fs::read_to_string(stdout).unwrap().contains(text) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .is_ok()
}

/// Forward the handshake, then withhold the selected startup reply and all
/// subsequent replies while keeping the socket open. For the pre-login stall,
/// accept only the one read-only metadata request before client EOF.
async fn stall_startup(
    client: UnixStream,
    server: UnixStream,
    stdout: PathBuf,
    completed_builds: usize,
    phase: StallPhase,
    stalled: oneshot::Sender<Instant>,
) -> anyhow::Result<()> {
    let (mut client_read, mut client_write) = client.into_split();
    let (mut server_read, mut server_write) = server.into_split();
    let responses = async {
        let ack = read_frame::<_, HandshakeAck>(&mut server_read)
            .await?
            .ok_or_else(|| anyhow::anyhow!("upstream closed before handshake acknowledgment"))?;
        write_frame(&mut client_write, &ack).await?;
        let mut login_forwarded = false;
        let mut stalled = Some(stalled);
        while let Some(frame) = read_frame::<_, ServerFrame>(&mut server_read).await? {
            if stalled.is_none() {
                continue;
            }
            if let ServerFrame::Response(reply) = &frame {
                let withhold = match phase {
                    StallPhase::InstanceMetadata => {
                        matches!(**reply, ServiceResponse::InstanceMetadata(Some(_)))
                    }
                    StallPhase::Login | StallPhase::HostedIndex => {
                        login_forwarded
                            && matches!(**reply, ServiceResponse::LocalAccountState(Some(_)))
                            && (matches!(phase, StallPhase::Login)
                                || std::fs::read_to_string(&stdout)?
                                    .matches(PEER_DEFAULTS)
                                    .count()
                                    > completed_builds)
                    }
                };
                if withhold {
                    let _ = stalled.take().unwrap().send(Instant::now());
                    continue;
                }
                login_forwarded |= matches!(**reply, ServiceResponse::TrustedLoginOk);
            }
            write_frame(&mut client_write, &frame).await?;
        }
        anyhow::bail!("upstream closed the startup proxy")
    };
    let requests = async {
        if matches!(phase, StallPhase::InstanceMetadata) {
            let handshake = read_frame::<_, Handshake>(&mut client_read)
                .await?
                .ok_or_else(|| anyhow::anyhow!("client closed before handshake"))?;
            write_frame(&mut server_write, &handshake).await?;
            let request = read_frame::<_, ServiceRequest>(&mut client_read).await?;
            anyhow::ensure!(
                matches!(request, Some(ServiceRequest::GetInstanceMetadata)),
                "expected a pre-login metadata read, got {request:?}"
            );
            write_frame(&mut server_write, &ServiceRequest::GetInstanceMetadata).await?;
            anyhow::ensure!(
                read_frame::<_, ServiceRequest>(&mut client_read)
                    .await?
                    .is_none(),
                "expected peer EOF without any further requests"
            );
        } else {
            tokio::io::copy(&mut client_read, &mut server_write).await?;
        }
        Ok(())
    };
    tokio::select! {
        biased;
        result = requests => result,
        result = responses => result,
    }
}

async fn assert_startup_stall(replacement: bool, phase: StallPhase, stop_while_pending: bool) {
    let scenario = if replacement { "replacement" } else { "cold" };
    let startup_bound = Duration::from_secs(30);
    let exit_bound = Duration::from_secs(20);
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("eidetica.sock");
    let proxy_socket = dir.path().join("proxy.sock");
    let (owner, _) = provision().await;
    let service = start_service(&owner, &socket).await;
    let listener = UnixListener::bind(&proxy_socket).unwrap();
    let (model, config) = configure(dir.path(), &proxy_socket).await;
    let mut daemon = spawn_daemon(dir.path(), &config, 1);
    let stdout = dir.path().join("daemon-1.stdout");
    let mut relay = JoinSet::new();
    let accept = || async {
        let (client, _) = timeout(startup_bound, listener.accept())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "{scenario}: no proxy connection\n{}",
                    diagnostics(dir.path())
                )
            })
            .unwrap();
        (client, UnixStream::connect(&socket).await.unwrap())
    };

    if replacement {
        let (mut client, mut server) = accept().await;
        let original = relay.spawn(async move {
            tokio::io::copy_bidirectional(&mut client, &mut server).await?;
            Ok(())
        });
        assert!(
            wait_for_log(&stdout, READY, startup_bound).await,
            "{}",
            diagnostics(dir.path())
        );
        // Disconnect only the daemon's original socket; the real service stays
        // healthy for the replacement connection.
        original.abort();
        assert!(relay.join_next().await.unwrap().unwrap_err().is_cancelled());
    }

    let completed_builds = usize::from(replacement);
    let (client, server) = accept().await;
    let (stall_tx, stall_rx) = oneshot::channel();
    relay.spawn(stall_startup(
        client,
        server,
        stdout.clone(),
        completed_builds,
        phase,
        stall_tx,
    ));
    let stalled_at = match timeout(startup_bound, stall_rx).await {
        Ok(Ok(at)) => at,
        Ok(Err(_)) => panic!(
            "{scenario}: proxy ended before {phase:?} stall: {:?}\n{}",
            relay.join_next().await,
            diagnostics(dir.path())
        ),
        Err(_) => panic!(
            "{scenario}: never withheld a {phase:?} reply\n{}",
            diagnostics(dir.path())
        ),
    };
    let at_stall = diagnostics(dir.path());
    let expected_peer_defaults =
        completed_builds + usize::from(matches!(phase, StallPhase::HostedIndex));
    assert_eq!(
        at_stall.matches(PEER_DEFAULTS).count(),
        expected_peer_defaults,
        "{at_stall}"
    );
    assert_eq!(
        at_stall.matches(READY).count(),
        completed_builds,
        "{at_stall}"
    );
    assert_eq!(
        at_stall.matches(HOSTED_INDICES).count(),
        completed_builds,
        "{at_stall}"
    );
    assert_eq!(
        at_stall.matches("Eidetica service disconnected").count(),
        completed_builds,
        "{at_stall}"
    );
    eprintln!("{scenario}: withheld reply during {phase:?}");

    let mut retired = false;
    let mut faulted = false;
    if !stop_while_pending {
        let fault_bound = SERVICE_READ_DEADLINE + Duration::from_secs(15);
        faulted = wait_for_log(
            &stdout,
            FAULT,
            fault_bound.saturating_sub(stalled_at.elapsed()),
        )
        .await;
        let fault_elapsed = stalled_at.elapsed();
        let relay_end = if faulted {
            timeout(exit_bound, relay.join_next()).await.ok().flatten()
        } else {
            relay.try_join_next()
        };
        retired = matches!(relay_end, Some(Ok(Ok(()))));
        eprintln!(
            "{scenario}: fault_logged={faulted} after {fault_elapsed:.2?} (bound {fault_bound:?}); socket_retired={retired}; relay_end={relay_end:?}"
        );
    }

    // Collect shutdown evidence even when the fault assertion is red. Do not
    // release the withheld replies to help either phase complete.
    assert!(
        daemon.try_wait().unwrap().is_none(),
        "{scenario}: exited before SIGTERM\n{}",
        diagnostics(dir.path())
    );
    terminate_daemon(&daemon);
    let status = timeout(exit_bound, daemon.wait())
        .await
        .ok()
        .map(Result::unwrap);
    let logs = diagnostics(dir.path());
    let accepted = logs.matches("Service shutdown signal accepted").count();
    eprintln!(
        "{scenario}: sent one SIGTERM; exit within {exit_bound:?}: {status:?}; shutdown_acceptances={accepted}"
    );
    if status.is_none() {
        daemon.start_kill().unwrap();
        timeout(exit_bound, daemon.wait()).await.unwrap().unwrap();
    }
    if stop_while_pending {
        let relay_end = timeout(exit_bound, relay.join_next()).await.ok().flatten();
        retired = matches!(relay_end, Some(Ok(Ok(()))));
        eprintln!("{scenario}: socket_retired={retired}; relay_end={relay_end:?}");
    }
    // A reconnect anywhere during the fault/shutdown would be queued here.
    let retried = timeout(Duration::from_millis(100), listener.accept())
        .await
        .is_ok();
    relay.shutdown().await;
    timeout(exit_bound, service.stop()).await.unwrap();
    let chats = chat_requests(&model.received_requests().await.unwrap()).count();
    assert!(
        !retried,
        "{scenario}: unexpected connection after the stall\n{logs}"
    );
    assert_eq!(chats, 0, "{scenario}: unexpected model chat\n{logs}");

    let expected_fault = !stop_while_pending;
    assert!(
        faulted == expected_fault
            && logs.matches(FAULT).count() == usize::from(expected_fault)
            && (!expected_fault || logs.contains("unresponsive"))
            && (!expected_fault
                || !matches!(phase, StallPhase::InstanceMetadata)
                || logs.contains("service open (handshake and instance metadata)"))
            && retired
            && logs.matches(READY).count() == completed_builds
            && logs.matches(PEER_DEFAULTS).count() == expected_peer_defaults
            && logs.matches(HOSTED_INDICES).count() == completed_builds
            && !logs.contains("Eidetica service recovery confirmed")
            && status.and_then(|status| status.code()).is_some()
            && accepted == 1,
        "{scenario}: expected fault={expected_fault} at {phase:?}, socket EOF without retry or \
         readiness, and normal process exit after one accepted SIGTERM\n{logs}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cold_daemon_faults_when_service_withholds_catalog_reply() {
    assert_startup_stall(false, StallPhase::HostedIndex, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_daemon_faults_when_service_withholds_catalog_reply() {
    assert_startup_stall(true, StallPhase::HostedIndex, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cold_daemon_faults_when_service_withholds_login_reply() {
    assert_startup_stall(false, StallPhase::Login, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_daemon_faults_when_service_withholds_login_reply() {
    assert_startup_stall(true, StallPhase::Login, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cold_daemon_faults_when_service_withholds_instance_metadata() {
    assert_startup_stall(false, StallPhase::InstanceMetadata, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_daemon_faults_when_service_withholds_instance_metadata() {
    assert_startup_stall(true, StallPhase::InstanceMetadata, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replacement_daemon_stops_during_pending_instance_metadata() {
    assert_startup_stall(true, StallPhase::InstanceMetadata, true).await;
}
