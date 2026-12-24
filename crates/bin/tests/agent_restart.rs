//! Exercise Chaz client/executor restarts against a SQLite-backed service.
use std::{process::Stdio, time::Duration};

use chaz_core::session::roots::{self, RootSetup};
use eidetica::{Instance, NewAccount, backend::database::Sqlite};
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::time::{Instant, timeout, timeout_at};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    http::Method,
    matchers::{method, path},
};

#[path = "agent_restart/deadline.rs"]
mod restart_deadline;
use restart_deadline::{JoinObservations, StubRequest, deadline_report, stock_cli_snapshot};

const FIXTURE_REPLY: &str = "fixture reply";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_model_survives_unchanged_config_process_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let connection = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("eidetica.db").display()
    );
    let (owner, mut user) = Instance::create_backend(
        Box::new(Sqlite::connect(&connection).await.unwrap()),
        NewAccount::with_password("fixture", "test-password"),
    )
    .await
    .unwrap();
    // The fixture's first Chaz process is a client; initialize as the owner before serving it.
    roots::open(&mut user, RootSetup::Initialize).await.unwrap();
    drop(user);
    let socket = dir.path().join("eidetica.sock");
    let service = eidetica::service::ServiceServer::bind(owner, &socket)
        .await
        .unwrap();
    let (shutdown, receiver) = tokio::sync::watch::channel(());
    let service_task = tokio::spawn(service.run(receiver));
    let connection = format!("unix://{}", socket.display());
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"choices":[{
            "message":{"role":"assistant","content":FIXTURE_REPLY}, "finish_reason":"stop"
        }]})))
        .mount(&model)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"object":"list", "data":[]})))
        .mount(&model)
        .await;
    let prompt_path = dir.path().join("prompt.md");
    std::fs::write(&prompt_path, "fixture prompt").unwrap();
    let state_dir = dir.path().join("state");
    let config = json!({
        "state_dir":state_dir, "execution":"executor",
        "eidetica":{"connection":connection, "login":{"username":"fixture", "password":"test-password"}},
        "backends":[{"name":"stub", "type":"openaicompatible", "api_base":format!("{}/v1",model.uri()), "api_key":"fixture", "models":[{"name":"baseline"},{"name":"live"}]}],
        "default_agents":["chaz"]
    });
    let config_path = dir.path().join("config.yaml");
    std::fs::write(&config_path, serde_yaml::to_string(&config).unwrap()).unwrap();
    let client_path = dir.path().join("client.yaml");
    let mut client_config = config.clone();
    client_config["execution"] = json!("client");
    std::fs::write(&client_path, serde_yaml::to_string(&client_config).unwrap()).unwrap();
    let binary = std::env::var_os("NEXTEST_BIN_EXE_chaz")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_chaz").into());
    let mut launches = 0;
    let mut run = |args: &[&str]| {
        launches += 1;
        let ordinal = launches;
        let is_print = args[0] == "--print";
        let launch = format!("child #{ordinal} {args:?}");
        let mut child = tokio::process::Command::new(&binary);
        child
            .env_clear()
            .env(
                "LD_LIBRARY_PATH",
                std::env::var_os("LD_LIBRARY_PATH").unwrap_or_default(),
            )
            .envs(std::env::var_os("SSL_CERT_FILE").map(|v| ("SSL_CERT_FILE", v)))
            .env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path())
            .arg("--config")
            .arg(if args[0] == "cmd" {
                &client_path
            } else {
                &config_path
            })
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let model = &model;
        let state_dir = &state_dir;
        async move {
            let before = stub_requests(model).await;
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut child = child
                .spawn()
                .unwrap_or_else(|err| panic!("{launch}: {err}"));
            let pid = child.id().unwrap();
            let mut stdout = child.stdout.take().unwrap();
            let mut stderr = child.stderr.take().unwrap();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut status = None;
            let (mut stdout_eof, mut stderr_eof) = (false, false);
            // Keep bytes already read and keep the child alive for the deadline snapshot.
            let result = timeout_at(deadline, async {
                tokio::try_join!(
                    async {
                        status = Some(child.wait().await?);
                        Ok::<_, std::io::Error>(())
                    },
                    async {
                        stdout.read_to_end(&mut out).await?;
                        stdout_eof = true;
                        Ok(())
                    },
                    async {
                        stderr.read_to_end(&mut err).await?;
                        stderr_eof = true;
                        Ok(())
                    },
                )
            })
            .await;
            match result {
                Ok(result) => result.unwrap_or_else(|err| panic!("{launch} (pid {pid}): {err}")),
                Err(_) => {
                    let join =
                        JoinObservations::new(status.is_some(), stdout_eof, stderr_eof, &out);
                    let stock = stock_cli_snapshot(ordinal, is_print, state_dir);
                    let after = stub_requests(model).await;
                    panic!(
                        "{}",
                        deadline_report(ordinal, join, stock, before.as_deref(), after.as_deref())
                    );
                }
            };
            assert!(
                status.unwrap().success(),
                "{launch} (pid {pid})\n{}\n{}",
                String::from_utf8_lossy(&out),
                String::from_utf8_lossy(&err)
            );
            let stdout = String::from_utf8(out).unwrap();
            println!("{stdout}");
            stdout
        }
    };
    // Root config defines no agents: create the hosted Agent DB first.
    let created = run(&[
        "cmd",
        &format!(
            "/agent new chaz system_prompt_files={}",
            prompt_path.display()
        ),
    ])
    .await;
    assert!(created.contains("chaz"), "{created}");
    run(&["--print", "first session"]).await;
    let confirmation = run(&["cmd", "/agent set chaz model live"]).await;
    assert!(confirmation.contains("Set model=live on agent 'chaz'"));
    let displayed = run(&["cmd", "/model"]).await;
    for _ in 0..2 {
        run(&["--print", "new session"]).await;
    }
    // Editing the prompt file after creation must not clear the accepted
    // live model on restart or import an unaccepted prompt.
    std::fs::write(&prompt_path, "updated fixture prompt").unwrap();
    run(&["--print", "session after prompt file edit"]).await;
    let after_prompt_edit = run(&["cmd", "/model"]).await;
    let requests = model.received_requests().await.unwrap();
    let completions: Vec<_> = requests
        .iter()
        .filter(|r| r.url.path() == "/v1/chat/completions")
        .collect();
    let models: Vec<_> = completions
        .iter()
        .map(|r| {
            r.body_json::<serde_json::Value>().unwrap()["model"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    drop(shutdown);
    timeout(Duration::from_secs(10), service_task)
        .await
        .expect("service shutdown deadline")
        .unwrap()
        .unwrap();
    // Check transport before presentation so a stale display cannot hide
    // whether the restarted executor actually lost the live model.
    println!("outgoing models: {models:?}");
    assert_eq!(models, ["baseline", "live", "live", "live"]);
    for request in completions {
        let body = request.body_json::<serde_json::Value>().unwrap();
        let system = body["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("fixture prompt"), "{body}");
        assert!(!system.contains("updated fixture prompt"), "{body}");
    }
    assert!(
        displayed.contains("Current Model: live (agent default)"),
        "{displayed}"
    );
    assert!(
        after_prompt_edit.contains("Current Model: live (agent default)"),
        "{after_prompt_edit}"
    );
}

async fn stub_requests(model: &MockServer) -> Option<Vec<StubRequest>> {
    // Diagnostics must not wait indefinitely on the stub.
    timeout(Duration::from_millis(100), model.received_requests())
        .await
        .ok()?
        .and_then(|requests| {
            requests
                .iter()
                .map(|request| match (&request.method, request.url.path()) {
                    (&Method::GET, "/v1/models") => Some(StubRequest::GetModels),
                    (&Method::POST, "/v1/chat/completions") => Some(StubRequest::PostCompletion),
                    _ => None,
                })
                .collect()
        })
}
