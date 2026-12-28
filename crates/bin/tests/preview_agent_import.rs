//! Exercise the offline command through the installed CLI shape, not a runtime fixture.

use std::{fs, path::Path, process::Output, time::Duration};

use anyhow::Result;
use chaz_core::{
    agent_db::{AgentDbConfig, AgentMeta, create_agent_db},
    db_kind::{KIND_SESSION, write_marker},
};
use eidetica::{
    Database, Instance, NewAccount, PrivateKey, Snapshot, auth::SigKey, backend::database::Sqlite,
    crdt::Doc, entry::ID,
};
use serde_json::{Value, json};

const LOGIN: &str = "login-sentinel";
const PASSWORD: &str = "login-password-sentinel";
const BACKEND: &str = r#"  - type: openaicompatible
    name: chosen
    api_base: https://user:provider-password-sentinel@host-sentinel.invalid/?token=query-sentinel
    api_key: key-sentinel
    api: responses
    max_tokens: 1024
    models:
      - name: example/model:v1
        api: chat-completions
        reasoning: { format: openai, effort: none }
"#;

fn yaml(dir: &Path, connection: &str) -> String {
    format!(
        "execution: executor\neidetica:\n  connection: '{connection}'\n  login: {{username: {LOGIN}, password: {PASSWORD}}}\n  sync: {{http_listen: '127.0.0.1:0'}}\nstate_dir: {}\nagent_config_dir: {}\nbackends:\n{BACKEND}  - type: openaicompatible\n    name: unrelated\n    models: [{{name: unselected-model-sentinel}}]\n",
        dir.join("state-sentinel").display(),
        dir.join("agents-sentinel").display(),
    )
}

async fn run(dir: &Path, config: bool, root: &str, source: &str) -> Output {
    let binary = std::env::var_os("NEXTEST_BIN_EXE_chaz")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_chaz").into());
    let mut child = tokio::process::Command::new(binary);
    child
        .env_clear()
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir)
        .env("XDG_STATE_HOME", dir)
        .env("TMPDIR", dir)
        .env("RUST_LOG", "trace")
        .env(
            "LD_LIBRARY_PATH",
            std::env::var_os("LD_LIBRARY_PATH").unwrap_or_default(),
        )
        .current_dir(dir)
        .kill_on_drop(true);
    if config {
        child.arg("--config").arg(dir.join("config-sentinel.yaml"));
    }
    child.args([
        "preview-agent-import",
        "--agent-db",
        root,
        "--source-peer",
        source,
        "--legacy-backend",
        "chosen",
        "--wire-model",
        "example/model:v1",
        "--backend-id",
        "portable-backend",
        "--alias-id",
        "primary",
        "--alias-label",
        "Primary Model",
        "--candidate-id",
        "primary-route",
    ]);
    tokio::time::timeout(Duration::from_secs(30), child.output())
        .await
        .expect("CLI deadline")
        .unwrap()
}

fn clean(output: &Output) {
    for bytes in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(bytes);
        assert!(
            !text.contains("sentinel") && !text.contains("https://"),
            "CLI disclosed private data"
        );
    }
}

fn refusal(output: Output, reason: &str) {
    clean(&output);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).trim_end(),
        format!("Error: {reason}")
    );
}

async fn cuts(db: &Database) -> Result<(Snapshot, Snapshot)> {
    let backend = db.backend()?;
    let engine = backend.local_engine().unwrap();
    Ok((
        engine.snapshot(db.root_id()).await?,
        engine.verified_snapshot(db.root_id()).await?,
    ))
}

#[tokio::test]
async fn preview_agent_import_reads_verified_agent_without_mutating_sqlite_source() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let store = home.join("db-sentinel.db");
    let connection = format!("sqlite://{}?mode=rwc", store.display());
    let fixture_path = home.join("fixture.db");
    let fixture_url = format!("sqlite://{}?mode=rwc", fixture_path.display());
    let (instance, mut account) = Instance::create_backend(
        Box::new(Sqlite::connect(&fixture_url).await?),
        NewAccount::with_password(LOGIN, PASSWORD),
    )
    .await?;
    let cfg = AgentDbConfig {
        model: Some("chosen:example/model:v1".into()),
        system_prompt: "prompt-sentinel".into(),
        ..Default::default()
    };
    let profile = json!({
        "version": 2,
        "default_alias": "primary",
        "aliases": [{"id": "primary", "display_name": "Primary Model", "default_reasoning": {"effort": "none"}, "candidates": ["primary-route"]}],
        "candidates": [{
            "id": "primary-route", "backend_id": "portable-backend", "wire_model": "example/model:v1", "api": "chat-completions",
            "reasoning_dialect": "top_level", "supported_efforts": ["none"], "context_window": null, "max_output": null, "modalities": null, "tools": null
        }],
    });
    let profiled = AgentDbConfig {
        inference: Some(serde_json::from_value(profile.clone())?),
        ..cfg.clone()
    };
    let (stripped, _) = create_agent_db(
        &mut account,
        "stripped-agent-sentinel",
        &profiled,
        &AgentMeta::default(),
    )
    .await?;
    stripped
        .write_config(&AgentDbConfig {
            system_prompt: "updated-prompt-sentinel".into(),
            ..cfg.clone()
        })
        .await?;
    let stripped_id = stripped.id();
    let stripped_before = cuts(stripped.database()).await?;
    let (agent, key) = create_agent_db(
        &mut account,
        "agent-name-sentinel",
        &cfg,
        &AgentMeta::default(),
    )
    .await?;
    let root = agent.id();
    let session = account.create_database(Doc::new(), &key).await?;
    write_marker(&session, KIND_SESSION, "session-name-sentinel").await?;
    let session_id = session.root_id().clone();
    let unmapped = Database::create(&instance, PrivateKey::generate(), Doc::new()).await?;
    let denied = Database::create(&instance, PrivateKey::generate(), Doc::new()).await?;
    // A local mapping alone is not a Read grant.
    account
        .map_key(&key, denied.root_id(), SigKey::from_pubkey(&key))
        .await?;

    // Deliberately retain a valid conflicting revision as pending; an ordinary
    // latest snapshot/current_permission read would promote it and refuse.
    let (_, verified_before) = cuts(agent.database()).await?;
    agent
        .write_config(&AgentDbConfig {
            model: Some("other:model".into()),
            ..cfg
        })
        .await?;
    let (_, newer) = cuts(agent.database()).await?;
    instance
        .demote_to_unverified(&root, &newer.tips()[0])
        .await?;
    let agent_before = cuts(agent.database()).await?;
    let session_before = cuts(&session).await?;
    assert_eq!(agent_before, (newer, verified_before));
    assert_ne!(agent_before.0, agent_before.1);

    let (denied_id, unmapped_id) = (denied.root_id().clone(), unmapped.root_id().clone());
    drop((
        denied, unmapped, session, agent, stripped, account, instance,
    ));
    // SQLx can retain idle WAL connections during teardown. Checkpoint under
    // exclusive Eidetica ownership before making the closed source backup.
    let mut fixture = Sqlite::connect(&fixture_url).await?;
    assert!(fixture.maintain_sqlite_offline(false).await?.truncated);
    fs::copy(&fixture_path, &store)?;
    drop(fixture);
    let source_bytes = fs::read(&store)?;
    let permissions = fs::metadata(&store)?.permissions();
    let mut read_only = permissions.clone();
    read_only.set_readonly(true);
    fs::set_permissions(&store, read_only)?;
    let root_arg = root.to_string();
    let config = home.join("config-sentinel.yaml");
    let valid = yaml(home, &connection.replace("mode=rwc", "mode=ro"));
    fs::write(&config, &valid)?;
    let output = run(home, true, &root_arg, "retained-peer").await;
    clean(&output);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let report: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        report,
        json!({
            "version": 1,
            "source_peer": "retained-peer",
            "agent_root": root_arg,
            "legacy_backend": "chosen",
            "profile": profile,
            "review": ["confirm_configured_effort_support"],
            "unknown": ["other_supported_efforts", "modalities", "tools", "context_window", "max_output"],
            "requires_local_endpoint_and_secret_confirmation": true,
        })
    );

    for (selected, source, reason) in [
        (
            stripped_id.to_string(),
            "retained-peer",
            r#"Agent import preview refused: "agent_needs_reconciliation""#,
        ),
        (
            session_id.to_string(),
            "retained-peer",
            r#"Agent import preview refused: "not_agent_database""#,
        ),
        (
            denied_id.to_string(),
            "retained-peer",
            r#"Agent import preview refused: "agent_snapshot_unavailable""#,
        ),
        (
            unmapped_id.to_string(),
            "retained-peer",
            "Agent unavailable to the configured Eidetica login",
        ),
        (
            "malformed-id-sentinel".into(),
            "retained-peer",
            "Invalid Agent DB ID: use a full database ID",
        ),
        (
            root_arg.clone(),
            "https://label-sentinel.invalid",
            r#"Agent import preview refused: "invalid_public_identity""#,
        ),
    ] {
        refusal(run(home, true, &selected, source).await, reason);
    }
    fs::write(&config, format!("{valid}{BACKEND}"))?;
    refusal(
        run(home, true, &root_arg, "retained-peer").await,
        r#"Agent import preview refused: "ambiguous_backend""#,
    );
    fs::write(&config, valid.replace(PASSWORD, "wrong-password-sentinel"))?;
    refusal(
        run(home, true, &root_arg, "retained-peer").await,
        "Could not open the configured Eidetica login",
    );
    assert_eq!(
        fs::read(&store)?,
        source_bytes,
        "the CLI opened the source for writes"
    );
    assert!(!home.join("db-sentinel.db-wal").exists());
    assert!(!home.join("db-sentinel.db-shm").exists());
    assert!(!home.join("agents-sentinel").exists() && !home.join("state-sentinel").exists());
    assert!(!home.read_dir()?.any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("chaz-preview-")
    }));

    fs::set_permissions(&store, permissions)?;
    let reopened = Instance::open_backend(Box::new(Sqlite::connect(&connection).await?)).await?;
    assert_eq!(
        cuts(&Database::open(&reopened, &root).await?).await?,
        agent_before
    );
    assert_eq!(
        cuts(&Database::open(&reopened, &stripped_id).await?).await?,
        stripped_before
    );
    assert_eq!(
        cuts(&Database::open(&reopened, &session_id).await?).await?,
        session_before
    );
    Ok(())
}

#[tokio::test]
async fn preview_agent_import_refuses_implicit_or_unsupported_sources_before_opening() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let root = ID::from_bytes(b"unused-root").to_string();
    let config = home.join("config-sentinel.yaml");
    let default = home.join("chaz");
    fs::create_dir(&default)?;
    fs::write(default.join("config.yaml"), "secret-sentinel: [")?;
    refusal(
        run(home, false, &root, "source").await,
        "Agent import preview requires an explicit --config",
    );
    refusal(
        run(home, true, &root, "source").await,
        "Could not read preview configuration",
    );
    fs::write(&config, "secret-sentinel: [")?;
    refusal(
        run(home, true, &root, "source").await,
        "Invalid preview configuration",
    );
    for connection in [
        "unix:///socket-sentinel",
        "postgres://user:secret-sentinel@host.invalid/db",
        "memory://",
        "sqlite::memory:",
        "sqlite://file-sentinel?mode=memory",
        "sqlite://path%20sentinel?mode=rw",
        "sqlite://file-sentinel?vfs=external",
    ] {
        fs::write(&config, yaml(home, connection))?;
        refusal(
            run(home, true, &root, "source").await,
            "Agent import preview requires a direct SQLite file connection",
        );
    }
    fs::write(&config, yaml(home, "sqlite://missing-sentinel.db?mode=rwc"))?;
    refusal(
        run(home, true, &root, "source").await,
        "Preview requires an existing, readable SQLite backup file",
    );
    assert!(!home.join("missing-sentinel.db").exists());
    fs::write(&config, yaml(home, "sqlite:uncheckpointed-sentinel.db"))?;
    fs::write(home.join("uncheckpointed-sentinel.db"), "unchanged")?;
    fs::write(home.join("uncheckpointed-sentinel.db-wal"), "unchecked")?;
    refusal(
        run(home, true, &root, "source").await,
        "Preview requires a closed, checkpointed SQLite backup without journal sidecars",
    );
    assert_eq!(
        fs::read_to_string(home.join("uncheckpointed-sentinel.db"))?,
        "unchanged"
    );
    assert_eq!(
        fs::read_to_string(home.join("uncheckpointed-sentinel.db-wal"))?,
        "unchecked"
    );
    assert!(!home.join("state-sentinel").exists());
    Ok(())
}
