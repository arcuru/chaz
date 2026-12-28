use std::path::Path;
use std::process::{Command, Output};
use std::sync::Arc;
use std::time::Duration;

use chaz_core::agent::AgentRegistry;
use chaz_core::agent_db::{AgentDbConfig, AgentMeta, create_agent_db};
use chaz_core::hosted_index::DbEntry;
use chaz_core::session::{Session, SessionRegistry, try_read_meta_from_db};
use eidetica::backend::database::InMemory;
use eidetica::crdt::doc::Value;
use eidetica::entry::ID;
use eidetica::service::ServiceServer;
use eidetica::service::protocol::{DatabaseOp, ServiceRequest, read_frame, write_frame};
use eidetica::store::DocStore;
use eidetica::{Database, Instance, NewAccount};
use tokio::sync::watch;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_catalog_commands_do_not_create_sessions_and_agents_stay_session_scoped() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("eidetica.sock");
    let (owner, mut user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("targeted-cli", "test-password"),
    )
    .await
    .unwrap();
    let (agent_db, pubkey) = create_agent_db(
        &mut user,
        "selected",
        &AgentDbConfig::default(),
        &AgentMeta {
            display_name: Some("selected".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    create_agent_db(
        &mut user,
        "overridden",
        &AgentDbConfig::default(),
        &AgentMeta {
            display_name: Some("overridden".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    for n in 0..24 {
        create_agent_db(
            &mut user,
            &format!("unrelated-{n}"),
            &AgentDbConfig::default(),
            &AgentMeta {
                display_name: Some(format!("unrelated-{n}")),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let registry = Arc::new(
        SessionRegistry::new(owner.clone(), user, Arc::new(AgentRegistry::default()))
            .await
            .unwrap(),
    );
    let (_, selected) = registry.create_session(Some("fixture")).await.unwrap();
    let selected_id = selected.root_id().to_string();
    registry
        .set_session_name(&selected_id, "selected-session".into())
        .await
        .unwrap();
    registry
        .attach_agent_to_session(
            &selected_id,
            &DbEntry {
                db_id: agent_db.id(),
                display_name: "selected".into(),
                pubkey,
            },
        )
        .await
        .unwrap();
    registry
        .save_peer_default_agents(&["overridden".into()])
        .await
        .unwrap();
    for n in 0..24 {
        registry
            .create_session(Some(&format!("history-{n}")))
            .await
            .unwrap();
    }
    let initial_count = registry.list_sessions().await.unwrap().len();

    let service = ServiceServer::bind(owner, &socket).await.unwrap();
    let (shutdown, receiver) = watch::channel(());
    let service_task = tokio::spawn(service.run(receiver));

    let state_dir = dir.path().join("state");
    let agent_config_dir = dir.path().join("agents");
    // Catch any fallback to the user config directory without touching it.
    let xdg_config_home = dir.path().join("xdg-config");
    std::fs::create_dir(&xdg_config_home).unwrap();
    let config_path = dir.path().join("config.yaml");
    std::fs::write(
        &config_path,
        format!(
            "state_dir: {}\nagent_config_dir: {}\nexecution: client\neidetica:\n  connection: unix://{}\n  login:\n    username: targeted-cli\n    password: test-password\ndefault_agents: [selected, overridden]\n",
            state_dir.display(),
            agent_config_dir.display(),
            socket.display()
        ),
    )
    .unwrap();

    // Nextest archives relocate the binary away from Cargo's compiled-in path.
    let chaz_binary = std::env::var_os("NEXTEST_BIN_EXE_chaz")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_chaz").into());
    let run = |args: &[&str]| {
        let started = std::time::Instant::now();
        Command::new(&chaz_binary)
            .env("XDG_CONFIG_HOME", &xdg_config_home)
            .arg("--config")
            .arg(&config_path)
            .args(args)
            .output()
            .map(|output| (output, started.elapsed()))
            .unwrap()
    };
    for _ in 0..2 {
        let (output, elapsed) = run(&["cmd", "/sessions"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains(&selected_id));
        assert!(elapsed < std::time::Duration::from_secs(10));
    }
    let (output, elapsed) = run(&["cmd", "/sessions", "--session", "ignored"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(elapsed < std::time::Duration::from_secs(10));
    let listing = String::from_utf8_lossy(&output.stdout);
    assert!(listing.contains("selected-session"));
    assert!(!listing.contains(" entries"));
    assert!(!listing.contains('$'));
    let command_log = std::fs::read_dir(&state_dir)
        .unwrap()
        .filter_map(Result::ok)
        .find(|entry| entry.file_name().to_string_lossy().starts_with("chaz-cmd"))
        .map(|entry| std::fs::read_to_string(entry.path()).unwrap())
        .unwrap();
    assert!(command_log.contains("eidetica opened"));
    assert!(!command_log.contains("Server built; handing off to gateway"));
    let (output, elapsed) = run(&["cmd", "/agents", "--session", "selected-session"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("selected"));
    assert!(elapsed < std::time::Duration::from_secs(10));
    assert_eq!(registry.list_sessions().await.unwrap().len(), initial_count);

    let (output, elapsed) = run(&["cmd", "/agents", "--session", "created-session"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("overridden"));
    assert!(elapsed < std::time::Duration::from_secs(10));
    assert_eq!(
        registry.list_sessions().await.unwrap().len(),
        initial_count + 1
    );

    let (output, elapsed) = run(&["cmd", "/sessions"]);
    assert!(output.status.success());
    assert!(elapsed < std::time::Duration::from_secs(10));
    assert!(!String::from_utf8_lossy(&output.stdout).contains(" entries"));
    assert_eq!(
        registry.list_sessions().await.unwrap().len(),
        initial_count + 1
    );

    let command_log = std::fs::read_dir(&state_dir)
        .unwrap()
        .filter_map(Result::ok)
        .find(|entry| entry.file_name().to_string_lossy().starts_with("chaz-cmd"))
        .map(|entry| std::fs::read_to_string(entry.path()).unwrap())
        .unwrap();
    assert!(!command_log.contains("Built hosted indices from user.databases()"));
    assert!(command_log.contains("tracked_catalog_reads=0 agent_database_opens=1"));
    assert!(command_log.contains("tracked_catalog_reads=1 agent_database_opens=1"));

    // Each CLI invocation reconnects to the same backend. An empty stored
    // override takes the single-agent fallback; deleting it restores YAML.
    registry.save_peer_default_agents(&[]).await.unwrap();
    let (output, _) = run(&["cmd", "/agents", "--session", "empty-defaults"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let roster = String::from_utf8_lossy(&output.stdout);
    assert!(roster.contains("Agents on this session:"));
    assert_eq!(
        roster.lines().filter(|line| line.starts_with("  ")).count(),
        1
    );

    registry.clear_peer_default_agents().await.unwrap();
    let (output, _) = run(&["cmd", "/agents", "--session", "yaml-defaults"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let roster = String::from_utf8_lossy(&output.stdout);
    assert!(
        roster.contains("  selected") && roster.contains("  overridden"),
        "{roster}"
    );

    let fallback_agents = xdg_config_home.join("chaz/agents");
    assert!(
        !fallback_agents.try_exists().unwrap(),
        "CLI wrote agent projections to the XDG fallback: {}",
        fallback_agents.display()
    );

    drop(shutdown);
    service_task.await.unwrap().unwrap();
}

async fn put_alias(group: &Database, name: &str, value: Value) {
    let txn = group.new_transaction().await.unwrap();
    txn.get_store::<DocStore>("session_names")
        .await
        .unwrap()
        .set(name, value)
        .await
        .unwrap();
    txn.commit().await.unwrap();
}

enum Fault<'a> {
    Reopen(&'a ID),
    Bind(&'a str, Value),
}

const CLI_DEADLINE: Duration = Duration::from_secs(30);

// Relay one disposable CLI connection. A late name fault is published after
// create_session commits its catalog row but before the next registry operation.
async fn relay_with_fault(
    listener: &tokio::net::UnixListener,
    service: &Path,
    group: &Database,
    fault: &Fault<'_>,
) {
    let (client, _) = listener.accept().await.unwrap();
    let owner = tokio::net::UnixStream::connect(service).await.unwrap();
    let (mut requests, mut to_client) = client.into_split();
    let (mut responses, mut to_owner) = owner.into_split();
    let mut injected = false;
    let mut root_opens = 0;
    let mut catalog_submitted = false;
    let requests = async {
        while let Some(mut frame) = read_frame::<_, serde_json::Value>(&mut requests)
            .await
            .unwrap()
        {
            if let Fault::Bind(name, value) = fault
                && catalog_submitted
                && !injected
            {
                put_alias(group, name, value.clone()).await;
                injected = true;
            }
            if let Ok(ServiceRequest::AuthenticatedDb(mut req)) =
                serde_json::from_value(frame.clone())
            {
                match (fault, &mut req.op) {
                    (Fault::Reopen(root), DatabaseOp::GetEntry { id }) if id == *root => {
                        root_opens += 1;
                        if root_opens == 2 {
                            *id = ID::from_bytes(b"missing fixture entry");
                            frame =
                                serde_json::to_value(ServiceRequest::AuthenticatedDb(req)).unwrap();
                            injected = true;
                        }
                    }
                    (Fault::Bind(..), DatabaseOp::SubmitSignedEntry { entry })
                        if entry.in_tree(group.root_id())
                            && entry.data("session_catalog").is_ok() =>
                    {
                        catalog_submitted = true;
                    }
                    _ => {}
                }
            }
            write_frame(&mut to_owner, &frame).await.unwrap();
        }
    };
    tokio::select! {
        () = requests => {},
        result = tokio::io::copy(&mut responses, &mut to_client) => {
            // A failing CLI can exit while the service is still sending frames.
            if let Err(error) = result {
                assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe, "{error}");
            }
        }
    }
    assert!(
        injected,
        "the CLI never reached the fault injection point (root opens: {root_opens}, catalog submitted: {catalog_submitted})"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn named_cli_submits_only_after_resolving_and_binding_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let service_path = dir.path().join("owner.sock");
    let proxy_path = dir.path().join("proxy.sock");
    let proxy = tokio::net::UnixListener::bind(&proxy_path).unwrap();
    let stub = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::path("/v1/chat/completions"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": "fixture reply"}, "finish_reason": "stop"}]
        })))
        .mount(&stub)
        .await;
    let (owner, mut user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("named-cli", "test-password"),
    )
    .await
    .unwrap();
    create_agent_db(
        &mut user,
        "selected",
        &AgentDbConfig::default(),
        &AgentMeta {
            display_name: Some("selected".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let registry = SessionRegistry::new(owner.clone(), user, Arc::new(AgentRegistry::default()))
        .await
        .unwrap();
    let (_, other) = registry.create_session(Some("fixture")).await.unwrap();
    let other_id = other.root_id().to_string();
    let service = ServiceServer::bind(owner, &service_path).await.unwrap();
    let (shutdown, receiver) = watch::channel(());
    let service_task = tokio::spawn(service.run(receiver));

    let binary = std::env::var_os("NEXTEST_BIN_EXE_chaz")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_chaz").into());
    let run = |args: &[&str], socket: &Path| {
        let config = dir.path().join("named.yaml");
        let execution = if args[0] == "--print" {
            "executor"
        } else {
            "client"
        };
        let settings = serde_json::json!({
            "state_dir": dir.path().join("state"), "agent_config_dir": dir.path().join("agents"),
            "execution": execution, "default_agents": ["selected"], "mcp_servers": [],
            "eidetica": {"connection": format!("unix://{}", socket.display()),
                         "login": {"username": "named-cli", "password": "test-password"}},
            "backends": [{"name": "stub", "type": "openaicompatible", "api_key": "fixture-key",
                          "api_base": format!("{}/v1", stub.uri()),
                          "models": [{"name": "fixture-model", "context_window": 32768}]}]
        });
        std::fs::write(&config, serde_yaml::to_string(&settings).unwrap()).unwrap();
        let child = tokio::process::Command::new(&binary)
            .env_clear()
            .envs(std::env::var_os("LD_LIBRARY_PATH").map(|v| ("LD_LIBRARY_PATH", v)))
            .envs(std::env::var_os("SSL_CERT_FILE").map(|v| ("SSL_CERT_FILE", v)))
            .env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path().join("xdg"))
            .args(["--config", config.to_str().unwrap()])
            .args(args)
            .kill_on_drop(true)
            .output();
        async move {
            tokio::time::timeout(CLI_DEADLINE, child)
                .await
                .expect("CLI did not exit")
                .unwrap()
        }
    };
    let ok = |out: Output| {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let name = "first-use";
    ok(run(
        &["cmd", "/description first", "--session", name],
        &service_path,
    )
    .await);
    let bound_id = registry.find_by_name(name).await.unwrap().unwrap();
    let (bound_conv, bound) = registry.open_local_client_session(&bound_id).await.unwrap();
    assert_eq!(registry.list_sessions().await.unwrap().len(), 2);
    assert_eq!(
        try_read_meta_from_db(&bound)
            .await
            .unwrap()
            .description
            .as_deref(),
        Some("first")
    );

    // An alias equal to another real database ID still wins at startup and dispatch.
    registry
        .set_session_name(&bound_id, other_id.clone())
        .await
        .unwrap();
    ok(run(
        &["cmd", "/description reused", "--session", &other_id],
        &service_path,
    )
    .await);
    assert_eq!(registry.list_sessions().await.unwrap().len(), 2);
    assert_eq!(
        try_read_meta_from_db(&bound)
            .await
            .unwrap()
            .description
            .as_deref(),
        Some("reused")
    );
    assert!(
        try_read_meta_from_db(&other)
            .await
            .unwrap()
            .description
            .is_none()
    );
    assert_eq!(
        ok(run(
            &["--print", "--session", &other_id, "fixture prompt"],
            &service_path
        )
        .await)
        .trim(),
        "fixture reply"
    );
    let requests_before_faults = stub.received_requests().await.unwrap();
    assert_eq!(requests_before_faults.len(), 1);
    assert_eq!(requests_before_faults[0].url.path(), "/v1/chat/completions");
    let session = Session::try_new(bound_conv, bound.clone()).await.unwrap();
    assert!(
        session
            .entries()
            .iter()
            .any(|entry| entry.content == "fixture prompt")
    );
    let bound_before = bound.snapshot().await.unwrap();
    let other_before = other.snapshot().await.unwrap();

    let group = registry.chaz_group();
    put_alias(group, "malformed", Value::Int(42)).await;
    put_alias(
        group,
        "dangling",
        Value::Text(ID::from_bytes(b"absent database").to_string()),
    )
    .await;
    // Catalog-only and server-only commands retain their previous behavior.
    ok(run(
        &["cmd", "/sessions", "--session", "malformed"],
        &service_path,
    )
    .await);
    ok(run(
        &["cmd", "/agent hosted", "--session", "malformed"],
        &service_path,
    )
    .await);

    let mut expected_count = 2;
    for (name, fault, message) in [
        ("malformed", None, "not a string"),
        ("dangling", None, "no session signing key"),
        (
            &other_id,
            Some(Fault::Reopen(bound.root_id())),
            "Failed to open named session",
        ),
        (
            "collision",
            Some(Fault::Bind("collision", Value::Text(other_id.clone()))),
            "already used",
        ),
        (
            "bad-bind",
            Some(Fault::Bind("bad-bind", Value::Int(42))),
            "not a string",
        ),
    ] {
        let command = ["cmd", "/description must-not-dispatch", "--session", name];
        let prompt = ["--print", "--session", name, "must-not-submit"];
        for args in [&command, &prompt] {
            let output = if let Some(ref fault) = fault {
                let (output, relay) = tokio::join!(
                    run(args, &proxy_path),
                    tokio::time::timeout(
                        CLI_DEADLINE,
                        relay_with_fault(&proxy, &service_path, group, fault)
                    )
                );
                relay.expect("CLI fault relay did not finish");
                output
            } else {
                run(args, &service_path).await
            };
            assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
            assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
            assert!(
                String::from_utf8_lossy(&output.stderr).contains(message),
                "{args:?}: {output:?}"
            );
            expected_count += usize::from(matches!(fault, Some(Fault::Bind(..))));
            let rows = registry.list_sessions().await.unwrap();
            assert_eq!(
                rows.len(),
                expected_count,
                "unexpected catalog change for {name}"
            );
            assert_eq!(bound.snapshot().await.unwrap(), bound_before);
            assert_eq!(other.snapshot().await.unwrap(), other_before);
            if let Some(Fault::Bind(_, ref value)) = fault {
                let txn = group.new_transaction().await.unwrap();
                let aliases = txn.get_store::<DocStore>("session_names").await.unwrap();
                assert_eq!(aliases.try_get(name).await.unwrap().as_ref(), Some(value));
                // Keep the already-published catalog row; reset only the injected alias
                // so the next invocation can reach its own independent binding fault.
                put_alias(group, name, Value::Deleted).await;
            }
        }
    }
    for row in registry.list_sessions().await.unwrap() {
        if row.session_db_id != bound_id && row.session_db_id != other_id {
            let (id, db) = registry
                .open_local_client_session(&row.session_db_id)
                .await
                .unwrap();
            let meta = try_read_meta_from_db(&db).await.unwrap();
            assert!(meta.name.is_none() && meta.description.is_none() && meta.agents.is_empty());
            assert!(Session::try_new(id, db).await.unwrap().entries().is_empty());
        }
    }
    assert_eq!(
        stub.received_requests().await.unwrap().len(),
        requests_before_faults.len()
    );
    drop(shutdown);
    service_task.await.unwrap().unwrap();
}
