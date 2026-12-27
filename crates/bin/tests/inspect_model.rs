//! Run the actual one-shot CLI against disposable local state, never a provider.
use chaz_core::{
    agent::AgentRegistry,
    agent_bundle::{PromptSources, VERSION},
    agent_db::{AgentDbConfig, AgentMeta},
    agent_folder::{AgentFolders, DraftStatus},
    hosted_index::DbEntry,
    inspection::{ModelSource, ReadFailure, inspect_agents},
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
        prompt_sources: Some(PromptSources {
            version: VERSION,
            ..Default::default()
        }),
        ..AgentDbConfig::default()
    };
    let (agent, pubkey) = registry
        .create_new_agent_db("scout", &agent_config, &AgentMeta::default())
        .await
        .unwrap();
    let (conv, session) = registry.create_session(Some("cli")).await.unwrap();
    let sid = session.root_id().to_string();
    let aid = agent.id().to_string();
    registry
        .attach_agent_to_session(
            &sid,
            &DbEntry {
                db_id: agent.id(),
                display_name: "scout".into(),
                pubkey,
            },
        )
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

    // The metadata report must not need startup, a catalog repair, or a
    // projection. Use a mapped but revoked comparison DB, not a bad ID.
    let (other, _) = registry
        .create_new_agent_db(AUDIT_SENTINEL, &agent_config, &AgentMeta::default())
        .await
        .unwrap();
    let other_id = other.id().to_string();
    let txn = other.database().new_transaction().await.unwrap();
    txn.get_settings()
        .unwrap()
        .set_auth_key(&key, AuthKey::active(None, Permission::Read))
        .await
        .unwrap();
    txn.commit().await.unwrap();
    reader
        .map_key(&key, &other.id(), SigKey::from_pubkey(&key))
        .await
        .unwrap();
    let txn = other.database().new_transaction().await.unwrap();
    txn.get_settings()
        .unwrap()
        .revoke_auth_key(&key)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let folders = AgentFolders::new(dir.path().join("drafts"));
    {
        let _lock = folders.lock(&aid).unwrap();
        folders
            .project_locked("scout", &aid, &agent_config, false)
            .unwrap();
    }
    let draft = folders.folder("scout", &aid).join("agent.yaml");
    std::fs::write(&draft, AUDIT_SENTINEL).unwrap();
    let settings = serde_yaml::from_slice(&std::fs::read(&readonly).unwrap()).unwrap();
    let databases = [
        other.database(),
        registry.chaz_group(),
        registry.chaz_peer(),
        agent.database(),
        &session,
    ];
    let before = frontier(&databases).await;
    let count = reader.databases().await.unwrap().len();
    let result = Box::pin(inspect_agents(
        &reader,
        &settings,
        Some(&folders),
        &aid,
        Some(&other_id),
        Some(&sid),
    ))
    .await;
    let rendered = format!("{result:?}");
    for private in [
        AUDIT_SENTINEL,
        &other_id,
        "override-model",
        "session-pin",
        "agent-default",
        "scout",
        "agent.yaml",
    ] {
        assert!(!rendered.contains(private));
    }
    assert!(matches!(result.comparison, Some(Err(ReadFailure::Denied))));
    let selected = result.primary.unwrap();
    assert_eq!(selected.draft, DraftStatus::Changed);
    assert_eq!(selected.default_model.source, ModelSource::AgentDb);
    let saved = selected.session.unwrap().unwrap();
    assert!(saved.assignment.is_none());
    let effective = saved.settings.unwrap();
    assert_eq!(effective.model.source, ModelSource::PerAgentOverride);
    assert_eq!(effective.differs_from_default, Some(true));
    assert_eq!(std::fs::read_to_string(&draft).unwrap(), AUDIT_SENTINEL);
    assert_eq!(reader.databases().await.unwrap().len(), count);
    assert_eq!(frontier(&databases).await, before);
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

    update_meta_on_db(&session, |meta| meta.agents[0].db_id = other_id.clone())
        .await
        .unwrap();
    let stale = Box::pin(inspect_agents(
        &reader,
        &settings,
        None,
        &aid,
        None,
        Some(&sid),
    ))
    .await;
    assert!(matches!(
        stale.primary.unwrap().session,
        Some(Err(ReadFailure::Stale))
    ));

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

    drop(shutdown);
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    update_meta_on_db(&session, |meta| meta.agents[0].db_id = aid.clone())
        .await
        .unwrap();
    drop((registry, agent, other, session, reader, owner));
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
