use super::*;
use crate::{
    agent::{Agent, AgentRegistry},
    agent_db::AgentDbConfig,
    bridge::ApprovalRequestPayload,
    runtime::ToolCallRequest,
    session::{
        TurnCallIdentity, TurnTranscriptMessage, TurnTranscriptRecord,
        worker_links::{self, WorkerCallSite},
    },
};
use eidetica::{
    Instance, NewAccount,
    auth::types::AuthKey,
    backend::{BackendError, database::Sqlite},
};
use std::{
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};

fn row(sender: &str, kind: EntryType, text: impl Into<String>) -> SessionEntry {
    SessionEntry {
        sender: sender.into(),
        entry_type: kind,
        content: text.into(),
        timestamp: chrono::Utc::now(),
        metadata: None,
        routing: None,
    }
}

fn runtime_agents() -> Arc<AgentRegistry> {
    let runtime = Arc::new(AgentRegistry::default());
    runtime
        .register(Agent::from_db_config("alpha", &AgentDbConfig::default()))
        .unwrap();
    runtime
}

async fn open_disposable(
    path: &Path,
    fresh: bool,
) -> anyhow::Result<(SessionRegistry, HostedIndex)> {
    let url = format!("sqlite://{}?mode=rwc", path.display());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let backend = loop {
        match Sqlite::connect(&url).await {
            Ok(backend) => break Box::new(backend),
            // Reopening a disposable peer can briefly race the previous
            // owner's SQLite lease release, even after dropping its registry.
            Err(eidetica::Error::Backend(error))
                if !fresh
                    && matches!(error.as_ref(), BackendError::StorageAlreadyOwned { .. })
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(error) => return Err(error.into()),
        }
    };
    let (instance, user) = if fresh {
        Instance::create_backend(backend, NewAccount::with_password("fork", "fixture-only")).await?
    } else {
        let instance = Instance::open_backend(backend).await?;
        let user = instance.login_account("fork", "fixture-only").await?;
        (instance, user)
    };
    let registry = SessionRegistry::new(instance, user, runtime_agents()).await?;
    let index = HostedIndex::empty("agent");
    if fresh {
        index.register(crate::session::test_helpers::make_agent_entry(&registry, "alpha").await);
    } else {
        let user = registry.user.lock().await;
        let (db, pubkey) = crate::agent_db::find_agent_db(&user, "alpha")
            .await
            .context("fixture Agent missing")?;
        index.register(DbEntry {
            db_id: db.id(),
            pubkey,
            display_name: "alpha".into(),
        });
    }
    Ok((registry, index))
}

async fn parent_with_reply(
    registry: &SessionRegistry,
    index: &HostedIndex,
) -> anyhow::Result<(Session, String)> {
    let (id, db) = registry.create_session(Some("tui")).await?;
    registry
        .attach_agent_to_session(&id.0, &index.find_by_name("alpha").unwrap())
        .await?;
    let mut parent = Session::try_new(id, db).await?;
    let request = parent
        .add_entry(row("user", EntryType::Message, "An earlier question"))
        .await?;
    let attempt = parent.start_turn_attempt(request).await?;
    parent
        .complete_turn_attempt(
            &attempt,
            Some(row("alpha", EntryType::Message, "An earlier answer")),
        )
        .await?;
    let reply = parent
        .entries_with_ids()
        .last()
        .unwrap()
        .0
        .as_str()
        .to_owned();
    Ok((parent, reply))
}

async fn inert_seed(db: &Database) -> anyhow::Result<(Origin, String)> {
    let history = Session::history(db).await?;
    let origin = read_origin(db, history.snapshot())
        .await?
        .context("missing origin")?;
    let rows = history.entries().await?;
    let [(key, seed)] = rows.as_slice() else {
        anyhow::bail!("fork must have exactly one row")
    };
    assert_eq!(key.as_str(), origin.seed);
    assert_eq!(seed.entry_type, EntryType::Summary);
    assert!(seed.metadata.is_none() && seed.routing.is_none());
    assert_eq!(seed.sender, SEED_SENDER);
    let child = Session::try_new(ConversationId(db.root_id().to_string()), db.clone()).await?;
    assert!(
        child
            .turn_requests(|s| s == "alpha", &HashSet::new())
            .await?
            .is_empty()
    );
    assert!(child.read_turn_attempts().await?.is_empty());
    assert!(worker_links::worker_spawns(db).await?.is_empty());
    assert!(worker_links::worker_origin(db).await?.is_none());
    let graph = native_prefix(db, history.snapshot().tips(), None).await?;
    let seed_commits = graph
        .values()
        .filter(|entry| entry.data(ORIGIN_STORE).is_ok())
        .collect::<Vec<_>>();
    assert_eq!(seed_commits.len(), 1);
    assert!(rows_for_seed(seed_commits[0], &origin.seed)?);
    Ok((origin, seed.content.clone()))
}

fn rows_for_seed(entry: &Entry, seed: &str) -> anyhow::Result<bool> {
    Ok(rows::<SessionEntry>(entry, "entries")?
        .iter()
        .any(|(key, row)| key == seed && row.entry_type == EntryType::Summary))
}

#[tokio::test]
async fn fork_excludes_later_unsettled_approval_and_worker_after_reopen() -> anyhow::Result<()> {
    let storage = tempfile::tempdir()?;
    let path = storage.path().join("peer.db");
    let (registry, index) = open_disposable(&path, true).await?;
    let (mut parent, reply) = parent_with_reply(&registry, &index).await?;
    let db = parent.database().clone();
    let id = db.root_id().to_string();
    let request = parent
        .add_entry(row("user", EntryType::Message, "Later approval request"))
        .await?;
    let attempt = parent.start_turn_attempt(request.clone()).await?;
    let approval = ApprovalRequestPayload {
        request_id: "approval-1".into(),
        tool_name: "calculate".into(),
        risk_level: "Low".into(),
        arguments_display: "synthetic".into(),
        timeout_secs: 60,
    };
    parent
        .add_entry(row(
            "alpha",
            EntryType::ApprovalRequest,
            serde_json::to_string(&approval)?,
        ))
        .await?;
    let child_worker = registry.prepare_worker_session(&db, "spawn:proof").await?;
    let dir = Session::prepare_worker_directive(
        &child_worker,
        &db,
        "spawn-1",
        row("alpha", EntryType::Directive, "fixture worker"),
        true,
    )
    .await?;
    parent
        .append_turn_transcript(
            TurnTranscriptRecord {
                request_id: request.clone(),
                attempt_id: attempt.attempt_id.clone(),
                sequence: 0,
                timestamp: chrono::Utc::now(),
                identity: Some(TurnCallIdentity {
                    agent: "alpha".into(),
                    requested_model: "stub".into(),
                    execution_id: None,
                }),
                message: TurnTranscriptMessage::ModelResponse {
                    model_sequence: 0,
                    content: None,
                    tool_calls: vec![ToolCallRequest {
                        id: "call-1".into(),
                        name: "spawn_worker".into(),
                        arguments: "{}".into(),
                    }],
                    provider_extra: Default::default(),
                    metadata: None,
                    terminal: false,
                },
            },
            vec![],
        )
        .await?;
    worker_links::publish_spawn(
        &db,
        &child_worker,
        "spawn-1",
        dir.clone(),
        WorkerCallSite {
            request_id: request.clone(),
            attempt_id: attempt.attempt_id.clone(),
            execution_id: None,
            agent: "alpha".into(),
            model_sequence: 0,
            call_index: 0,
            call_id: "call-1".into(),
        },
    )
    .await?;
    let worker = Session::try_new(
        ConversationId(child_worker.root_id().to_string()),
        child_worker,
    )
    .await?;
    let started = worker.start_turn_attempt(dir).await?;
    Session::renew_turn_activity(worker.database(), &started.attempt_id).await?;
    let frontier = accepted_frontier(&db).await?;
    assert!(
        registry
            .preview_chat_fork(&id, request.as_str(), &index)
            .await
            .unwrap_err()
            .to_string()
            .contains(NO_REPLY)
    );
    let plan = registry.preview_chat_fork(&id, &reply, &index).await?;
    let (fork_id, fork) = registry.create_chat_fork(plan, &index).await?;
    assert_eq!(
        inert_seed(&fork).await?.1,
        "[\"user\",\"An earlier question\"]\n[\"assistant\",\"An earlier answer\"]"
    );
    assert_eq!(accepted_frontier(&db).await?, frontier);
    // Withhold authorization for the same displayed reply and ensure a
    // confirmation rechecks it, not just the first preview.
    let stale = registry.preview_chat_fork(&id, &reply, &index).await?;
    let txn = db.new_transaction().await?;
    txn.get_settings()?
        .set_global_auth_key(AuthKey::active(None, Permission::Read))
        .await?;
    txn.commit().await?;
    assert!(
        registry
            .preview_chat_fork(&id, &reply, &index)
            .await
            .unwrap_err()
            .to_string()
            .contains("shared")
    );
    assert!(registry.create_chat_fork(stale, &index).await.is_err());
    assert_eq!(registry.list_sessions().await?.len(), 2);
    let (mut ambiguous, _) = parent_with_reply(&registry, &index).await?;
    let req = ambiguous
        .add_entry(row("user", EntryType::Message, "Ambiguous request"))
        .await?;
    let attempt = ambiguous.start_turn_attempt(req).await?;
    let txn = ambiguous.database().new_transaction().await?;
    let entries = txn.get_store::<Table<SessionEntry>>("entries").await?;
    let first = entries
        .insert(row("alpha", EntryType::Message, "First final"))
        .await?;
    entries
        .insert(row("alpha", EntryType::Message, "Other final"))
        .await?;
    txn.get_store::<Table<TurnAttempt>>(TURN_ATTEMPTS_STORE)
        .await?
        .set(
            &attempt.attempt_id,
            TurnAttempt {
                status: TurnAttemptStatus::Completed,
                completed_at: Some(chrono::Utc::now()),
                ..attempt.clone()
            },
        )
        .await?;
    txn.commit().await?;
    let ambiguous_id = ambiguous.database().root_id().to_string();
    assert!(
        registry
            .preview_chat_fork(&ambiguous_id, &first, &index)
            .await
            .unwrap_err()
            .to_string()
            .contains(NO_REPLY)
    );
    assert_eq!(registry.list_sessions().await?.len(), 3);
    // Restart the execution-side registry/account while retaining the one
    // embedded storage owner. The process-crash case tests reopening storage.
    let instance = registry.instance().clone();
    drop((registry, db, parent, fork, worker));
    let user = instance.login_account("fork", "fixture-only").await?;
    let registry = SessionRegistry::new(instance, user, runtime_agents()).await?;
    let (_, fork) = registry.open_session(&fork_id.0).await?;
    inert_seed(&fork).await?;
    let (_, parent) = registry.open_session(&id).await?;
    assert_eq!(worker_links::worker_spawns(&parent).await?.len(), 1);
    let rows = Session::history(&parent).await?.entries().await?;
    assert_eq!(
        rows.iter()
            .filter(|(_, row)| row.entry_type == EntryType::ApprovalRequest)
            .count(),
        1
    );
    assert!(
        !rows
            .iter()
            .any(|(_, row)| row.entry_type == EntryType::ApprovalDecision)
    );
    Ok(())
}

#[tokio::test]
async fn fork_creator_fixture() -> anyhow::Result<()> {
    let Some(dir) = std::env::var_os("CHAZ_FORK_CRASH_FIXTURE") else {
        return Ok(());
    };
    let dir = std::path::PathBuf::from(dir);
    let (registry, index) = open_disposable(&dir.join("peer.db"), false).await?;
    let (parent, reply, publish): (String, String, bool) =
        serde_json::from_slice(&std::fs::read(dir.join("coordinates"))?)?;
    let mut plan = registry.preview_chat_fork(&parent, &reply, &index).await?;
    let child = {
        let mut user = registry.user.lock().await;
        user.create_database(eidetica::crdt::Doc::new(), &plan.source.operator)
            .await?
    };
    seed_child(&child, &mut plan).await?;
    if publish {
        registry.publish_chat_fork(&child, &plan, &index).await?;
    }
    let tmp = dir.join("committed.tmp");
    std::fs::write(&tmp, child.root_id().to_string())?;
    std::fs::rename(tmp, dir.join("committed"))?;
    // The parent kills this process at the selected durable boundary; this
    // fixture never sends a successful return/acknowledgement to its caller.
    std::thread::park_timeout(Duration::from_secs(20));
    anyhow::bail!("fixture should have been killed")
}

#[tokio::test]
async fn fork_creator_crash_before_and_after_publication() -> anyhow::Result<()> {
    use std::os::unix::process::ExitStatusExt;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("peer.db");
    let (registry, index) = open_disposable(&path, true).await?;
    let (parent, reply) = parent_with_reply(&registry, &index).await?;
    let parent_id = parent.database().root_id().to_string();
    drop((parent, registry));
    for publish in [false, true] {
        std::fs::write(
            dir.path().join("coordinates"),
            serde_json::to_vec(&(&parent_id, &reply, publish))?,
        )?;
        let mut process = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "session::forks::tests::fork_creator_fixture",
                "--nocapture",
            ])
            .env("CHAZ_FORK_CRASH_FIXTURE", dir.path())
            .stdin(Stdio::null())
            .spawn()?;
        let committed = dir.path().join("committed");
        let deadline = std::time::Instant::now() + Duration::from_secs(12);
        let result = loop {
            if let Ok(id) = std::fs::read_to_string(&committed) {
                break Ok(id);
            }
            if let Some(status) = process.try_wait()? {
                anyhow::bail!("Creator exited before durable boundary: {status}");
            }
            if std::time::Instant::now() > deadline {
                break Err(anyhow::anyhow!("Creator did not reach durable boundary"));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        process.kill()?;
        assert_eq!(process.wait()?.signal(), Some(9));
        let child_id = result?;
        std::fs::remove_file(committed)?;
        let (registry, index) = open_disposable(&path, false).await?;
        let rows = registry.list_sessions().await?;
        assert_eq!(rows.len(), usize::from(publish) + 1);
        assert_eq!(
            rows.iter()
                .filter(|entry| entry.session_db_id == child_id)
                .count(),
            usize::from(publish)
        );
        let agent = index.find_by_name("alpha").unwrap();
        let agent_db = registry
            .open_agent_db(&agent.db_id, Some(&agent.pubkey))
            .await?
            .unwrap();
        assert_eq!(
            agent_db.find_session_ref(&child_id).await?.is_some(),
            publish
        );
        let (_, child) = registry.open_session(&child_id).await?;
        let (origin, _) = inert_seed(&child).await?;
        assert_eq!(origin.reply, reply);
        registry
            .set_session_name(&parent_id, "renamed".into())
            .await?;
        let parent = registry.open_chat_fork_parent(&origin).await?;
        assert_eq!(parent.root_id().to_string(), parent_id);
        if publish {
            let operator = registry.user.lock().await.get_default_key()?;
            let txn = parent.new_transaction().await?;
            txn.get_settings()?.revoke_auth_key(&operator).await?;
            txn.commit().await?;
            assert!(registry.open_chat_fork_parent(&origin).await.is_err());
            inert_seed(&child).await?;
        }
    }
    Ok(())
}
