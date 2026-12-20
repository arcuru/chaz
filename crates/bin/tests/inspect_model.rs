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

fn safe_terminal(output: &Output, private: &[&str]) {
    for stream in [&output.stdout, &output.stderr] {
        let text = std::str::from_utf8(stream).unwrap();
        assert!(!text.chars().any(|c| c.is_control() && c != '\n'));
        for marker in private {
            assert!(
                !text.contains(marker),
                "inspection exposed a private marker"
            );
        }
    }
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

#[tokio::test]
async fn inspect_agent_help_and_required_selector() {
    let help = success(run(Path::new("./unused.yaml"), &["inspect-agent", "--help"]).await);
    assert!(help.contains("Usage: chaz inspect-agent [OPTIONS] --agent-db <ID>"));
    assert!(help.contains("--compare-agent-db <ID>"));
    assert!(help.contains("--session-db <ID>"));
    failure(
        run(Path::new("./unused.yaml"), &["inspect-agent"]).await,
        "--agent-db <ID>",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inspect_agent_walkthrough() {
    use chaz_core::{
        agent_db::{BankPermission, MemoryBankRef, SKILLS_STORE, Skill, create_agent_db},
        role_db::RoleDb,
        server::{self, BuildOptions, McpReadiness},
    };
    use eidetica::store::Table;

    const PASSWORD: &str = "fixture-passphrase-not-for-output";
    const R1: &str = "first-common-prompt-private";
    const R2: &str = "second-common-prompt-private";
    const B_ADDENDUM: &str = "beta-addendum-private";
    const DRAFT: &str = "unaccepted-draft-private";
    const TASK: &str = "assignment-directive-private";
    const SKILL: &str = "skill-body-private";
    const ROLE_NAME: &str = "review-role-private\u{1b}[2J";
    let dir = tempfile::tempdir().unwrap();
    let connection = format!("sqlite://{}?mode=rwc", dir.path().join("store").display());
    let (instance, mut user) = Instance::create_backend(
        Box::new(Sqlite::connect(&connection).await.unwrap()),
        NewAccount::with_password("operator", PASSWORD),
    )
    .await
    .unwrap();
    user.admin()
        .await
        .unwrap()
        .create_account(NewAccount::with_password("observer", PASSWORD))
        .await
        .unwrap();
    let mut observer = instance.login_account("observer", PASSWORD).await.unwrap();
    let observer_key = observer.get_default_key().unwrap();
    let (role, role_key) = RoleDb::create(&mut user, ROLE_NAME, R1).await.unwrap();
    let role_db = user
        .open_database_with_key(role.id(), &role_key)
        .await
        .unwrap();
    let role_id = role.id().to_string();
    let r1 = role.read(None).await.unwrap().revision;
    let (alpha, alpha_key) = create_agent_db(
        &mut user,
        "alpha-reviewer",
        &AgentDbConfig {
            model: Some("private-alpha-model".into()),
            system_prompt: AUDIT_SENTINEL.into(),
            prompt_sources: Some(PromptSources {
                version: VERSION,
                ..Default::default()
            }),
            tools: Some(vec![]),
            ..Default::default()
        },
        &AgentMeta::default(),
    )
    .await
    .unwrap();
    let (beta, _) = create_agent_db(
        &mut user,
        "beta-reviewer",
        &AgentDbConfig {
            system_prompt: B_ADDENDUM.into(),
            prompt_sources: Some(PromptSources {
                version: VERSION,
                ..Default::default()
            }),
            ..Default::default()
        },
        &AgentMeta::default(),
    )
    .await
    .unwrap();
    let (a, b) = (alpha.id().to_string(), beta.id().to_string());
    let missing_bank = ID::from_bytes(b"unavailable-bank").to_string();
    alpha
        .attach_memory_bank(MemoryBankRef {
            name: AUDIT_SENTINEL.into(),
            db_id: missing_bank.clone(),
            permission: BankPermission::Read,
        })
        .await
        .unwrap();
    let txn = alpha.database().new_transaction().await.unwrap();
    txn.get_store::<Table<Skill>>(SKILLS_STORE)
        .await
        .unwrap()
        .insert(Skill {
            name: AUDIT_SENTINEL.into(),
            body: SKILL.into(),
            description: String::new(),
            timestamp: chrono::Utc::now(),
            tags: vec![],
        })
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let backend = wiremock::MockServer::start().await;
    let mut config = json!({
        "state_dir": dir.path().join("must-not-create"),
        "execution": "executor",
        "role_routes": {(&role_id): [&a, &b]},
        "eidetica": {"connection": connection, "login": {"username": "operator", "password": PASSWORD}},
        "backends": [{"name": "loopback", "type": "openaicompatible", "api_base": format!("{}/v1", backend.uri()), "api_key": AUDIT_SENTINEL, "models": [{"name": "stub"}]}]
    });
    let local = dir.path().join("operator.yaml");
    let built = Box::pin(server::build(
        &mut serde_yaml::from_value(serde_yaml::to_value(&config).unwrap()).unwrap(),
        instance.clone(),
        user,
        BuildOptions {
            config_path: local.clone(),
            run_agent_loop: false,
            run_routine_engine: false,
            extra_auto_approved_tools: vec![],
            mcp_readiness: McpReadiness::Deferred,
            targeted_session: None,
        },
    ))
    .await
    .unwrap();
    let server = &built.server;
    for agent in [alpha.id(), beta.id()] {
        server
            .bind_role(&agent, role.id(), &r1, &role_key)
            .await
            .unwrap();
        server.set_role_routing(&agent, true).await.unwrap();
    }
    let registry = &built.registry;
    let (parent, parent_db) = registry.create_session(Some("cli")).await.unwrap();
    registry
        .attach_agent_to_session(
            &parent.0,
            &DbEntry {
                db_id: alpha.id(),
                display_name: "alpha-reviewer".into(),
                pubkey: alpha_key,
            },
        )
        .await
        .unwrap();
    let direct = Box::pin(server.submit_agent_job(&parent.0, &b, TASK))
        .await
        .unwrap();
    let routed = Box::pin(server.submit_role_job(&parent.0, &role_id, TASK))
        .await
        .unwrap();
    let r2 = role.publish(&r1, R2).await.unwrap();
    server
        .bind_role(&alpha.id(), role.id(), &r2, &role_key)
        .await
        .unwrap();
    let (_, direct_db) = registry.open_session(&direct).await.unwrap();
    let (_, routed_db) = registry.open_session(&routed).await.unwrap();
    built.try_shutdown().await.unwrap();

    // The second login may read Alpha and the job DB, but job observation
    // requires Write. Revoke its mapped key on Beta to exercise native denial.
    for db in [alpha.database(), beta.database(), &routed_db] {
        let txn = db.new_transaction().await.unwrap();
        txn.get_settings()
            .unwrap()
            .set_auth_key(&observer_key, AuthKey::active(None, Permission::Read))
            .await
            .unwrap();
        txn.commit().await.unwrap();
        observer
            .map_key(
                &observer_key,
                db.root_id(),
                SigKey::from_pubkey(&observer_key),
            )
            .await
            .unwrap();
    }
    let txn = beta.database().new_transaction().await.unwrap();
    txn.get_settings()
        .unwrap()
        .revoke_auth_key(&observer_key)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let folders = AgentFolders::new(dir.path().join("managed"));
    for (agent, name, id) in [(&alpha, "alpha-reviewer", &a), (&beta, "beta-reviewer", &b)] {
        let accepted = agent.read_config().await.unwrap();
        let _lock = folders.lock(id).unwrap();
        folders.project_locked(name, id, &accepted, false).unwrap();
    }
    let draft = folders.folder("alpha-reviewer", &a).join("agent.yaml");
    std::fs::write(&draft, DRAFT).unwrap();
    let socket = dir.path().join("eidetica.sock");
    let service = ServiceServer::bind(instance, &socket).await.unwrap();
    let (shutdown, receiver) = tokio::sync::watch::channel(());
    let service_task = tokio::spawn(service.run(receiver));
    config["agent_config_dir"] = json!(folders.root());
    config["eidetica"]["connection"] = json!(format!("unix://{}", socket.display()));
    std::fs::write(&local, serde_yaml::to_string(&config).unwrap()).unwrap();
    config["eidetica"]["login"]["username"] = json!("observer");
    let readonly = dir.path().join("observer.yaml");
    std::fs::write(&readonly, serde_yaml::to_string(&config).unwrap()).unwrap();

    let dbs = [
        registry.chaz_group(),
        registry.chaz_peer(),
        alpha.database(),
        beta.database(),
        &role_db,
        &parent_db,
        &direct_db,
        &routed_db,
    ];
    let before = frontier(&dbs).await;
    let tracked = registry.user_lock().await.databases().await.unwrap().len();
    let observer_tracked = observer.databases().await.unwrap().len();
    let private = [
        PASSWORD,
        R1,
        R2,
        B_ADDENDUM,
        DRAFT,
        TASK,
        SKILL,
        "review-role-private",
        "alpha-reviewer",
        "beta-reviewer",
        "private-alpha-model",
        &missing_bank,
        &parent.0,
        dir.path().to_str().unwrap(),
    ];

    let output = run(
        &local,
        &[
            "inspect-agent",
            "--agent-db",
            &a,
            "--compare-agent-db",
            &b,
            "--session-db",
            &routed,
        ],
    )
    .await;
    safe_terminal(&output, &private);
    let out = success(output);
    let (primary, rest) = out.split_once("\nComparison Agent\n").unwrap();
    let (comparison, differences) = rest.split_once("\nDifferences (").unwrap();
    for (section, id, adopted) in [(primary, &a, &r2), (comparison, &b, &r1)] {
        for line in [
            format!("  Agent DB: {id}"),
            format!("    Adopted revision: {adopted}"),
            format!("    Current revision: {r2}"),
            format!("    Role DB: {role_id}"),
            format!("      Member Agent DB: {a}"),
            format!("      Member Agent DB: {b}"),
        ] {
            assert!(
                section.lines().any(|row| row == line),
                "missing {line:?}: {section}"
            );
        }
        assert!(section.contains("Locally visible members: 2"));
    }
    for line in [
        format!("  Session DB: {routed}"),
        "    Recorded target: Role-selected Agent".into(),
        format!("    Job-pinned revision: {r1}"),
        "    Acceptance: no record found".into(),
        "  Managed draft: changed (not accepted)".into(),
    ] {
        assert!(
            primary.lines().any(|row| row == line),
            "missing {line:?}: {primary}"
        );
    }
    assert!(primary.contains("0 denied, 1 unavailable, 0 invalid"));
    assert!(!comparison.contains("Session DB:"));
    assert!(comparison.contains("Managed draft: matches accepted projection"));
    assert!(differences.contains("- Role binding, adoption or routing opt-in"));
    assert!(differences.contains("- default model source or local resolution status"));
    assert!(out.contains("recorded, not proven live") && out.contains("/jobs (Ctrl+G)"));

    let output = run(
        &local,
        &["inspect-agent", "--agent-db", &b, "--session-db", &direct],
    )
    .await;
    safe_terminal(&output, &private);
    let out = success(output);
    assert!(out.lines().any(|line| line == format!("  Agent DB: {b}")));
    assert!(
        out.lines()
            .any(|line| line == format!("  Session DB: {direct}"))
    );
    assert!(out.contains("Recorded target: direct Agent"));
    assert!(out.contains(&format!("Job-pinned revision: {r1}")));
    assert!(!out.contains("Comparison Agent"));

    let output = run(
        &readonly,
        &[
            "inspect-agent",
            "--agent-db",
            &a,
            "--compare-agent-db",
            &b,
            "--session-db",
            &routed,
        ],
    )
    .await;
    safe_terminal(&output, &private);
    safe_terminal(&output, &[&b, &routed, &role_id, &r1, &r2]);
    let out = success(output);
    assert!(out.contains("Session: Denied"));
    assert!(out.contains("Comparison Agent\n  Agent: Denied"));
    assert!(out.contains("Unavailable: both Agents must be readable."));
    assert!(!out.contains("/jobs"));

    let output = run(
        &local,
        &["inspect-agent", "--agent-db", &a, "--session-db", &direct],
    )
    .await;
    safe_terminal(&output, &private);
    safe_terminal(&output, &[&direct]);
    let out = success(output);
    assert!(out.contains("Session: Stale (record does not match the primary Agent)"));
    assert!(!out.contains("/jobs"));

    let output = run(
        &local,
        &[
            "inspect-agent",
            "--agent-db",
            "\u{1b}[2Jmalformed-selector-private\n",
            "--session-db",
            &routed,
        ],
    )
    .await;
    safe_terminal(&output, &["malformed-selector-private", &routed]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Agent: Invalid ID or metadata"));

    assert_eq!(frontier(&dbs).await, before);
    assert_eq!(
        registry.user_lock().await.databases().await.unwrap().len(),
        tracked
    );
    assert_eq!(observer.databases().await.unwrap().len(), observer_tracked);
    assert_eq!(std::fs::read_to_string(&draft).unwrap(), DRAFT);
    assert!(!dir.path().join("must-not-create").exists());
    assert!(backend.received_requests().await.unwrap().is_empty());
    println!("Inspection left the store, sessions, and draft unchanged; backend requests: 0.");
    drop(shutdown);
    tokio::time::timeout(Duration::from_secs(10), service_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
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
    let output = run(
        &readonly,
        &["inspect-agent", "--agent-db", &aid, "--session-db", &sid],
    )
    .await;
    safe_terminal(
        &output,
        &["scout", "planning", "override-model", "agent-default"],
    );
    let out = success(output);
    assert!(out.contains(&format!("Session DB: {sid}")));
    assert!(out.contains("Session model source: per-agent session override (resolved locally)"));
    assert!(out.contains("Model route differs from Agent default: yes"));
    assert!(out.contains("Recorded assignment: not a job session"));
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
