#![cfg(unix)]

//! Named print against a disposable shared owner and gated loopback model.
use chaz_core::{
    agent::AgentRegistry,
    agent_db::{AgentDbConfig, AgentMeta, create_agent_db},
    hosted_index::DbEntry,
    session::{EntryType, Session, SessionEntry, SessionRegistry, TurnRequestId, TurnRequestState},
    types::ConversationId,
};
use eidetica::{
    Database, Instance, NewAccount, backend::database::InMemory, service::ServiceServer,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    process::{Output, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    sync::{Semaphore, watch},
    task::{JoinHandle, JoinSet},
    time::{sleep, timeout},
};

const NAME: &str = "named-session";
const AGENT: &str = "fixture-agent";
const WAIT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
enum Reply {
    Text,
    Failure,
}
type Plan = Arc<BTreeMap<&'static str, (Reply, Semaphore)>>;
type Calls = Arc<Mutex<Vec<String>>>;

async fn request(
    stream: TcpStream,
    plan: Plan,
    calls: Calls,
    gate_by_order: bool,
) -> anyhow::Result<()> {
    let mut stream = BufReader::new(stream);
    let mut first = String::new();
    stream.read_line(&mut first).await?;
    let mut length = 0;
    loop {
        let mut line = String::new();
        let n = stream.read_line(&mut line).await?;
        anyhow::ensure!(n != 0, "unexpected HTTP header EOF");
        if line == "\r\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            length = v.trim().parse()?;
        }
    }
    anyhow::ensure!(length <= 1024 * 1024, "unexpected HTTP body size");
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await?;
    let (status, body) = if first.starts_with("GET /v1/models ") {
        (
            "200 OK",
            json!({"object":"list","data":[{"id":"probe-model","object":"model","created":0,"owned_by":"fixture"}]}),
        )
    } else if first.starts_with("POST /v1/chat/completions ") {
        let request: Value = serde_json::from_slice(&body)?;
        anyhow::ensure!(request["model"] == "probe-model", "wrong model: {request}");
        let last_user = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m["role"] == "user")
            .unwrap();
        let last_user = last_user["content"].as_str().unwrap();
        let (marker, count) = {
            let mut seen = calls.lock().unwrap();
            // In single-executor mode A can see B in context. Its identity
            // is checked against the sole durable Started attempt while the
            // first request is held, not inferred from latest prompt text.
            let marker = if gate_by_order && seen.is_empty() {
                "A"
            } else {
                last_user
            };
            seen.push(marker.to_string());
            (marker, seen.iter().filter(|x| *x == marker).count())
        };
        let Some((reply, gate)) = plan.get(marker) else {
            anyhow::bail!("unexpected marker {marker:?} in {request}")
        };
        anyhow::ensure!(count == 1, "duplicate model call for {marker}");
        timeout(WAIT * 2, gate.acquire()).await??.forget();
        match reply {
            Reply::Text => (
                "200 OK",
                json!({"id":format!("stub-{marker}"),"object":"chat.completion","model":"probe-model","choices":[{"message":{"role":"assistant","content":format!("reply-{marker}")},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":3,"total_tokens":13}}),
            ),
            Reply::Failure => (
                "400 Bad Request",
                json!({"error":{"message":format!("permanent-{marker}"),"type":"invalid_request_error"}}),
            ),
        }
    } else {
        anyhow::bail!("unexpected HTTP request {first:?}");
    };
    let body = serde_json::to_vec(&body)?;
    let stream = stream.get_mut();
    stream.write_all(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes()).await?;
    stream.write_all(&body).await?;
    stream.shutdown().await?;
    Ok(())
}

struct Stub {
    base: String,
    calls: Calls,
    plan: Plan,
    task: JoinHandle<()>,
}
impl Stub {
    async fn new(replies: &[(&'static str, Reply)], gate_by_order: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let plan: Plan = Arc::new(
            replies
                .iter()
                .map(|(marker, reply)| (*marker, (*reply, Semaphore::new(0))))
                .collect(),
        );
        let calls = Calls::default();
        let (p, c) = (plan.clone(), calls.clone());
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    a = listener.accept() => {
                        let (stream, peer) = a.unwrap();
                        assert!(peer.ip().is_loopback());
                        connections.spawn(timeout(WAIT * 3, request(stream, p.clone(), c.clone(), gate_by_order)));
                    },
                    Some(r) = connections.join_next() => {
                        if let Err(e) = r.unwrap().unwrap() {
                            eprintln!("stub_connection_error: {e:#}");
                        }
                    }
                }
            }
        });
        Self {
            base,
            calls,
            plan,
            task,
        }
    }
    fn release(&self, marker: &str) {
        self.plan[marker].1.add_permits(1);
    }
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    async fn seen(&self, marker: &str) {
        timeout(WAIT, async {
            while !self.calls.lock().unwrap().iter().any(|x| x == marker) {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no call for {marker}; saw {:?}", self.calls()));
    }
}
impl Drop for Stub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Fixture {
    root: tempfile::TempDir,
    db: Database,
    service: JoinHandle<eidetica::Result<()>>,
    stop: watch::Sender<()>,
    stub: Stub,
}

impl Fixture {
    async fn new(replies: &[(&'static str, Reply)], gate_by_order: bool) -> Self {
        // Keep the Unix socket path short, including under a Nix build TMPDIR.
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let (owner, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("fixture", "test-password"),
        )
        .await
        .unwrap();
        let (agent, pubkey) = create_agent_db(
            &mut user,
            AGENT,
            &AgentDbConfig {
                model: Some("probe-model".into()),
                system_prompt: "Gated model fixture".into(),
                ..Default::default()
            },
            &AgentMeta {
                display_name: Some(AGENT.into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let registry =
            SessionRegistry::new(owner.clone(), user, Arc::new(AgentRegistry::default()))
                .await
                .unwrap();
        let (_, db) = registry
            .create_session(Some("named fixture"))
            .await
            .unwrap();
        let sid = db.root_id().to_string();
        registry.set_session_name(&sid, NAME.into()).await.unwrap();
        registry
            .attach_agent_to_session(
                &sid,
                &DbEntry {
                    db_id: agent.id(),
                    display_name: AGENT.into(),
                    pubkey,
                },
            )
            .await
            .unwrap();
        let service = ServiceServer::bind(owner, &root.path().join("e.sock"))
            .await
            .unwrap();
        let (stop, receiver) = watch::channel(());
        let service = tokio::spawn(service.run(receiver));
        let stub = Stub::new(replies, gate_by_order).await;
        Self {
            root,
            db,
            service,
            stop,
            stub,
        }
    }

    fn config(&self, role: &str, label: &str, refuse: bool) -> PathBuf {
        let root = self.root.path();
        let path = root.join(format!("{label}.yaml"));
        let mut config = json!({
            "state_dir": root.join(format!("{label}-state")),
            "agent_config_dir": root.join(format!("{label}-agents")),
            "execution": role,
            "eidetica": {"connection": format!("unix://{}", root.join("e.sock").display()), "login": {"username":"fixture", "password":"test-password"}},
            "backends": [{"name":"fixture", "type":"openaicompatible", "api_base": self.stub.base, "api_key":"not-a-real-key", "models":[{"name":"probe-model", "context_window":32768}]}],
            "default_agents": [AGENT], "cli": {"auto_approved_tools": []}
        });
        if refuse {
            config["context_strategy"] = json!({"extension":"intentionally-unavailable"});
        }
        std::fs::write(&path, serde_yaml::to_string(&config).unwrap()).unwrap();
        path
    }

    fn command(&self, role: &str, label: &str, refuse: bool) -> Command {
        let root = self.root.path();
        let binary = std::env::var_os("NEXTEST_BIN_EXE_chaz")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_chaz").into());
        let mut cmd = Command::new(binary);
        cmd.env_clear()
            .env("HOME", root)
            .env("XDG_CONFIG_HOME", root.join("xdg"))
            .env("PATH", root.join("empty-path"))
            .env("RUST_MIN_STACK", "16777216")
            .envs(std::env::var_os("SSL_CERT_FILE").map(|v| ("SSL_CERT_FILE", v)))
            .envs(std::env::var_os("LD_LIBRARY_PATH").map(|v| ("LD_LIBRARY_PATH", v)))
            .current_dir(root)
            .arg("--config")
            .arg(self.config(role, label, refuse))
            .stdin(Stdio::null())
            .kill_on_drop(true);
        cmd
    }

    fn print(&self, role: &str, named: bool, prompt: &str, refuse: bool) -> Child {
        let mut cmd = self.command(role, "cli", refuse);
        if named {
            cmd.args(["--session", NAME]);
        }
        cmd.args(["--print", prompt])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn executor(&self) -> Child {
        self.command("executor", "executor", false)
            .arg("daemon")
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    }

    async fn session(&self) -> Session {
        Session::new(
            ConversationId(self.db.root_id().to_string()),
            self.db.clone(),
        )
        .await
    }

    async fn await_state(
        &self,
        marker: &str,
        test: impl Fn(&TurnRequestState) -> bool,
    ) -> (TurnRequestId, TurnRequestState) {
        let session = self.session().await;
        timeout(WAIT, async {
            loop {
                let at = self.db.snapshot().await.unwrap();
                let requests = session
                    .turn_requests_at(at, |n| n == AGENT, &HashSet::new())
                    .await
                    .unwrap();
                if let Some(row) = requests
                    .into_iter()
                    .find(|r| r.entry.content == marker && test(&r.state))
                {
                    return (row.id, row.state);
                }
                sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no matching persisted state for {marker}"))
    }

    async fn stop(self) {
        drop(self.stop);
        timeout(WAIT, self.service).await.unwrap().unwrap().unwrap();
    }
}

fn message(sender: &str, body: &str) -> SessionEntry {
    SessionEntry {
        sender: sender.into(),
        content: body.into(),
        timestamp: chrono::Utc::now(),
        entry_type: EntryType::Message,
        metadata: None,
        routing: None,
    }
}

fn is_done(state: &TurnRequestState) -> bool {
    matches!(state, TurnRequestState::Completed { .. })
}

async fn output(child: Child) -> Output {
    timeout(WAIT, child.wait_with_output())
        .await
        .expect("print did not exit")
        .unwrap()
}

async fn assert_pending(child: &mut Child, why: &str) {
    let exit = timeout(Duration::from_millis(600), child.wait()).await;
    assert!(exit.is_err(), "print exited while {why}: {exit:?}");
}

fn assert_reply(result: &Output, reply: Reply, marker: &str) {
    let err = String::from_utf8_lossy(&result.stderr);
    match reply {
        Reply::Text => {
            assert!(result.status.success(), "{err}");
            assert_eq!(result.stdout, format!("reply-{marker}\n").as_bytes());
        }
        Reply::Failure => {
            assert_eq!(result.status.code(), Some(1), "{err}");
            assert!(result.stdout.is_empty(), "{result:?}");
            assert!(err.contains(&format!("permanent-{marker}")), "{err}");
        }
    }
}

async fn named(a: Reply, b: Reply, split: bool) {
    let f = Fixture::new(&[("A", a), ("B", b)], !split).await;
    let a_id = f
        .session()
        .await
        .add_entry(message("user", "A"))
        .await
        .unwrap();
    let mut daemon = split.then(|| f.executor());
    if split {
        f.stub.seen("A").await;
    }
    let mut child = f.print(if split { "client" } else { "executor" }, true, "B", false);
    f.stub.seen("A").await;
    let (_, a_start) = f
        .await_state("A", |s| matches!(s, TurnRequestState::Interrupted { .. }))
        .await;
    let (b_id, _) = f.await_state("B", |s| *s == TurnRequestState::Queued).await;
    assert_eq!(f.stub.calls(), ["A"]);
    f.stub.release("A");
    let (a_done, done) = f.await_state("A", is_done).await;
    assert_eq!(a_done, a_id);
    assert!(matches!((a_start, done), (
        TurnRequestState::Interrupted { attempt_id: started },
        TurnRequestState::Completed { attempt_id: settled }
    ) if started == settled));
    let at = f.db.snapshot().await.unwrap();
    let rows = Session::entries_with_ids_at_snapshot(&f.db, &at)
        .await
        .unwrap();
    assert!(rows.iter().any(|(_, row)| row.sender == AGENT
        && match a {
            Reply::Text => row.entry_type == EntryType::Message && row.content == "reply-A",
            Reply::Failure =>
                row.entry_type == EntryType::Error && row.content.contains("permanent-A"),
        }));
    assert_pending(&mut child, "A settled and B's reply is gated").await;
    f.stub.seen("B").await;
    let (b_running, _) = f
        .await_state("B", |s| matches!(s, TurnRequestState::Interrupted { .. }))
        .await;
    assert_eq!(b_running, b_id);
    f.stub.release("B");
    assert_reply(&output(child).await, b, "B");
    assert_eq!(f.await_state("B", is_done).await.0, b_id);
    if let Some(daemon) = &mut daemon {
        timeout(WAIT, daemon.kill()).await.unwrap().unwrap();
    }
    assert_eq!(f.stub.calls(), ["A", "B"]);
    f.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn named_print_one_shot_ignores_the_prior_turn() {
    timeout(WAIT * 6, async {
        named(Reply::Text, Reply::Failure, false).await;
        named(Reply::Failure, Reply::Text, false).await;
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn named_print_split_ignores_the_prior_turn() {
    timeout(WAIT * 6, async {
        named(Reply::Text, Reply::Failure, true).await;
        named(Reply::Failure, Reply::Text, true).await;
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn named_print_waits_through_legacy_rows_then_reports_missing_result() {
    timeout(WAIT * 4, async {
        let f = Fixture::new(&[], false).await;
        let mut child = f.print("client", true, "B", false);
        let (id, _) = f.await_state("B", |s| *s == TurnRequestState::Queued).await;
        let mut session = f.session().await;
        session
            .add_entry(message(AGENT, "unrelated legacy reply"))
            .await
            .unwrap();
        assert_pending(&mut child, "only a standalone legacy row exists").await;
        let attempt = session.start_turn_attempt(id.clone()).await.unwrap();
        session.complete_turn_attempt(&attempt, None).await.unwrap();
        let result = output(child).await;
        let err = String::from_utf8_lossy(&result.stderr);
        assert_eq!(result.status.code(), Some(1), "{err}");
        assert!(result.stdout.is_empty(), "{result:?}");
        assert!(
            err.contains(&format!(
                "Request {id} completed without an attributable reply"
            )),
            "{err}"
        );
        assert!(f.stub.calls().is_empty());
        f.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn named_print_preserves_metadata_less_refusal() {
    timeout(WAIT * 4, async {
        let f = Fixture::new(&[], false).await;
        let result = output(f.print("executor", true, "REFUSED", true)).await;
        let err = String::from_utf8_lossy(&result.stderr);
        assert_eq!(result.status.code(), Some(1), "{err}");
        assert!(result.stdout.is_empty());
        assert!(
            err.contains(
                "required context strategy 'intentionally-unavailable' is unavailable or inactive"
            ),
            "{err}"
        );
        assert!(f.stub.calls().is_empty());
        let at = f.db.snapshot().await.unwrap();
        let rows = Session::entries_with_ids_at_snapshot(&f.db, &at)
            .await
            .unwrap();
        assert!(
            rows.iter()
                .any(|(_, row)| row.entry_type == EntryType::Error && row.metadata.is_none())
        );
        f.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fresh_print_preserves_success_and_error() {
    timeout(WAIT * 6, async {
        for reply in [Reply::Text, Reply::Failure] {
            let f = Fixture::new(&[("FRESH", reply)], false).await;
            let child = f.print("executor", false, "FRESH", false);
            f.stub.seen("FRESH").await;
            f.stub.release("FRESH");
            assert_reply(&output(child).await, reply, "FRESH");
            assert_eq!(f.stub.calls(), ["FRESH"]);
            f.stop().await;
        }
    })
    .await
    .unwrap();
}
