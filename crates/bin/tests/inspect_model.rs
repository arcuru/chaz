//! Run the actual one-shot CLI against disposable local state, never a provider.
#[path = "../../lib/tests/support/session_descriptor.rs"]
mod wire;

use chaz_core::{
    agent::AgentRegistry,
    agent_db::{AgentDb, AgentDbConfig, AgentMeta},
    hosted_index::DbEntry,
    session::{EntryType, Session, SessionEntry, SessionRegistry, update_meta_on_db},
};
use eidetica::{
    Database, Instance, NewAccount,
    auth::{AuthKey, SigKey, types::Permission},
    backend::database::Sqlite,
    entry::ID,
    service::ServiceServer,
};
use serde_json::json;
use std::{path::Path, process::Output, sync::Arc, time::Duration};

const AUDIT_SENTINEL: &str = "not-part-of-model-inspection";

wire::wire_store!(DescriptorStore, "chaz/conversation-contract:v1");

async fn run(config: &Path, args: &[&str]) -> Output {
    let binary = std::env::var_os("NEXTEST_BIN_EXE_chaz")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_chaz").into());
    let home = config.parent().unwrap();
    let mut child = tokio::process::Command::new(binary);
    child
        .env_clear()
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env(
            "LD_LIBRARY_PATH",
            std::env::var_os("LD_LIBRARY_PATH").unwrap_or_default(),
        )
        .arg("--config")
        .arg(config)
        .args(args)
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(30), child.output())
        .await
        .expect("CLI deadline")
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    println!("{stdout}{stderr}");
    assert!(!stdout.contains(AUDIT_SENTINEL) && !stderr.contains(AUDIT_SENTINEL));
    output
}

async fn report(config: &Path, agent: &str, session: &str) -> Output {
    run(
        config,
        &[
            "inspect-model",
            "--agent-db",
            agent,
            "--session-db",
            session,
        ],
    )
    .await
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn failure(output: Output, reason: &str) {
    assert!(
        !output.status.success() && output.stdout.is_empty(),
        "{output:?}"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(reason),
        "{output:?}"
    );
}

async fn frontier(databases: &[&Database]) -> Vec<eidetica::Snapshot> {
    let mut snapshots = Vec::new();
    for db in databases {
        snapshots.push(db.snapshot().await.unwrap());
    }
    snapshots
}

async fn assert_refuses_nonlegacy(config: &Path, agent: &AgentDb, session: &Database) {
    let databases = [agent.database(), session];
    let aid = agent.id().to_string();
    let sid = session.root_id().to_string();
    let legacy = agent.read_config().await.unwrap();
    agent
        .write_config(&AgentDbConfig {
            inference: Some(
                serde_json::from_value(json!({
                    "version": 2,
                    "default_alias": "main",
                    "aliases": [{
                        "id": "main", "display_name": "Main",
                        "candidates": ["route"], "default_reasoning": "provider_default"
                    }],
                    "candidates": [{
                        "id": "route", "backend_id": "stub", "wire_model": "profile-model",
                        "api": "chat-completions", "reasoning_dialect": "unsupported",
                        "supported_efforts": []
                    }]
                }))
                .unwrap(),
            ),
            ..legacy.clone()
        })
        .await
        .unwrap();
    let before = frontier(&databases).await;
    failure(
        report(config, &aid, &sid).await,
        "Agent has an inference profile",
    );
    assert_eq!(frontier(&databases).await, before);

    // A signed descriptor without an activation pin is not a legacy Session.
    let (key, body) = wire::pinned_descriptor(session.root_id(), true);
    let txn = session.new_transaction().await.unwrap();
    txn.get_store::<DescriptorStore>("conversation_contract_v1")
        .await
        .unwrap()
        .0
        .set(&key, body)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let before = frontier(&databases).await;
    failure(
        report(config, &aid, &sid).await,
        "requires legacy session history",
    );
    assert_eq!(frontier(&databases).await, before);

    // Replacing the Agent profile cannot turn nonlegacy Session history into legacy.
    agent.write_config(&legacy).await.unwrap();
    let before = frontier(&databases).await;
    failure(
        report(config, &aid, &sid).await,
        "requires legacy session history",
    );
    assert_eq!(frontier(&databases).await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inspect_model_reports_saved_pair_without_writes_or_access_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let connection = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("eidetica.db").display()
    );
    let (owner, user) = Instance::create_backend(
        Box::new(Sqlite::connect(&connection).await.unwrap()),
        NewAccount::with_password("fixture", "disposable-password"),
    )
    .await
    .unwrap();
    user.admin()
        .await
        .unwrap()
        .create_account(NewAccount::with_password("reader", "disposable-password"))
        .await
        .unwrap();
    let mut reader = owner
        .login_account("reader", "disposable-password")
        .await
        .unwrap();
    let key = reader.get_default_key().unwrap();
    let registry = SessionRegistry::new(owner.clone(), user, Arc::new(AgentRegistry::default()))
        .await
        .unwrap();
    let agent_config = AgentDbConfig {
        model: Some("agent-default".into()),
        system_prompt: AUDIT_SENTINEL.into(),
        ..AgentDbConfig::default()
    };
    let (agent, pubkey) = registry
        .create_new_agent_db("scout", &agent_config, &AgentMeta::default())
        .await
        .unwrap();
    let (conv, session) = registry.create_session(Some("cli")).await.unwrap();
    let sid = session.root_id().to_string();
    let aid = agent.id().to_string();
    let member = DbEntry {
        db_id: agent.id(),
        display_name: "scout".into(),
        pubkey,
    };
    registry
        .attach_agent_to_session(&sid, &member)
        .await
        .unwrap();
    registry
        .set_session_name(&sid, "planning".into())
        .await
        .unwrap();
    Session::try_new(conv, session.clone())
        .await
        .unwrap()
        .add_entry(SessionEntry {
            sender: "fixture".into(),
            content: AUDIT_SENTINEL.into(),
            timestamp: chrono::Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    update_meta_on_db(&session, |meta| {
        meta.model = Some("other:session-pin".into());
        meta.agent_models
            .insert("scout".into(), "override-model".into());
        meta.agent_models
            .insert("another-agent".into(), AUDIT_SENTINEL.into());
        meta.description = Some(AUDIT_SENTINEL.into());
        meta.role_prompt = Some(AUDIT_SENTINEL.into());
    })
    .await
    .unwrap();
    for db in [agent.database(), &session] {
        let txn = db.new_transaction().await.unwrap();
        txn.get_settings()
            .unwrap()
            .set_auth_key(
                &key,
                AuthKey::active(Some("fixture-reader"), Permission::Read),
            )
            .await
            .unwrap();
        txn.commit().await.unwrap();
        reader
            .map_key(&key, db.root_id(), SigKey::from_pubkey(&key))
            .await
            .unwrap();
    }
    let backend = wiremock::MockServer::start().await;
    let config = |user: &str, connection: &str| {
        let path = dir.path().join(format!("{user}.yaml"));
        let url = format!("{}/v1", backend.uri());
        let doc = json!({
            "state_dir": dir.path().join(user), "execution": "executor",
            "eidetica": {"connection": connection, "login": {"username": user, "password": "disposable-password"}},
            "backends": [
                {"name": "stub", "type": "openaicompatible", "api_base": url, "api_key": AUDIT_SENTINEL, "models": [{"name": "base"}]},
                {"name": "other", "type": "openaicompatible", "api_base": url, "api_key": AUDIT_SENTINEL}
            ]
        });
        std::fs::write(&path, serde_yaml::to_string(&doc).unwrap()).unwrap();
        path
    };
    // The SQLite fixture has exactly one owner. Issue the CLI commands via
    // its Unix service while the fixture still needs its embedded handles.
    let socket = dir.path().join("eidetica.sock");
    let service = ServiceServer::bind(owner.clone(), &socket).await.unwrap();
    let (shutdown, receiver) = tokio::sync::watch::channel(());
    let task = tokio::spawn(service.run(receiver));
    let service_connection = format!("unix://{}", socket.display());
    let local = config("fixture", &service_connection);
    let readonly = config("reader", &service_connection);
    assert!(success(run(&local, &["cmd", "/agent hosted"]).await).contains(&aid));
    assert!(
        success(run(&local, &["cmd", "/sessions"]).await).contains(&format!("{sid}\tplanning\t"))
    );

    let databases = [
        registry.chaz_group(),
        registry.chaz_peer(),
        agent.database(),
        &session,
    ];
    let before = frontier(&databases).await;
    let out = success(report(&readonly, &aid, &sid).await);
    for line in [
        format!("Agent DB: {aid} (scout)"),
        format!("Session DB: {sid}"),
        "Agent default model: stub:agent-default (Agent DB)".into(),
        "Effective session model: stub:override-model (per-agent session override)".into(),
    ] {
        assert!(out.lines().any(|row| row == line), "{out}");
    }
    assert!(out.contains("/jobs"));
    let missing = ID::from_bytes(b"not an existing session").to_string();
    failure(
        report(&readonly, &aid, &missing).await,
        "Session unavailable to this login",
    );
    assert_eq!(frontier(&databases).await, before);
    assert!(
        !dir.path().join("reader").exists(),
        "inspection initialized a state/log directory"
    );

    update_meta_on_db(&session, |meta| {
        meta.agent_models.remove("scout");
    })
    .await
    .unwrap();
    assert!(
        success(report(&local, &aid, &sid).await)
            .contains("Effective session model: other:session-pin (session pin)")
    );
    update_meta_on_db(&session, |meta| {
        meta.model = None;
    })
    .await
    .unwrap();
    assert!(
        success(report(&local, &aid, &sid).await)
            .contains("Effective session model: stub:agent-default (Agent DB)")
    );
    agent
        .write_config(&AgentDbConfig {
            model: None,
            ..agent_config
        })
        .await
        .unwrap();
    assert!(
        success(report(&local, &aid, &sid).await)
            .contains("Effective session model: stub:base (backend default)")
    );

    // Retain the login's mapping: this is a real revoked read, not a missing
    // selector. The same Read-only account succeeded above on the same pair.
    let txn = session.new_transaction().await.unwrap();
    txn.get_settings()
        .unwrap()
        .revoke_auth_key(&key)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let before = frontier(&databases).await;
    failure(report(&readonly, &aid, &sid).await, "Session read denied");
    assert_eq!(frontier(&databases).await, before);

    let (_, nonlegacy) = registry.create_session(Some("cli")).await.unwrap();
    registry
        .attach_agent_to_session(&nonlegacy.root_id().to_string(), &member)
        .await
        .unwrap();
    assert_refuses_nonlegacy(&local, &agent, &nonlegacy).await;

    drop(shutdown);
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    drop((registry, agent, session, nonlegacy, reader, owner));
    // Embedded reads have a separate permission check; run the actual CLI
    // again after releasing the owning service and all setup handles.
    assert!(
        success(report(&config("fixture", &connection), &aid, &sid).await)
            .contains("Effective session model: stub:base (backend default)")
    );
    failure(
        report(&config("reader", &connection), &aid, &sid).await,
        "Session read denied",
    );
    assert!(
        backend.received_requests().await.unwrap().is_empty(),
        "inspection contacted a backend"
    );
}
