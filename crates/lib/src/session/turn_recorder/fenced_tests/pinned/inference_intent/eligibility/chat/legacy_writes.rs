//! Admission for the fresh, offline paired fixture only. This is not an old
//! writer barrier: it checks the accepted history the fixture can see.
use super::*;
use crate::{
    agent_db::CONFIG_STORE,
    agent_record::KEY,
    session::{
        META_STORE, conversation::atom, execution::store_entries_at, history::accepted_frontier,
    },
};

pub(super) async fn require_compatible(
    db: &Database,
    history: &crate::session::HistoryRead<'_>,
    agent: &AgentDb,
) -> anyhow::Result<()> {
    let activation = history.fixture_settings_activation().await?;
    let at = Snapshot::from([activation.clone()]);
    let initial = Session::history_at(db, &at).await?;
    // Setup authored the initial pin and descriptor together. A later pin
    // (even the input's pin) must not move the Agent boundary past bad writes.
    let (_, reference) = initial
        .agent_pin(&agent.id())
        .await?
        .context("missing Agent pin at fixture activation")?;
    ensure!(
        agent.read_config_ref(reference).await?.inference.is_some(),
        "missing versioned Agent profile at fixture activation"
    );

    let session_prefix = Snapshot::from(db.get_entry(activation).await?.parents()?);
    for entry in changes(db, META_STORE, &session_prefix, history.snapshot()).await? {
        let id = entry.id_ref();
        let delta = atom::decode_doc(entry.data(META_STORE)?)
            .with_context(|| format!("invalid Session metadata delta at {id}"))?;
        ensure!(!delta.is_atomic(), "atomic Session metadata delta at {id}");
        // A signed write or tombstone matters even if a later edit restores
        // the effective value.
        for key in ["model", "agent_models"] {
            ensure!(
                delta.get_literal(key).is_none() && !delta.is_tombstone_literal(key),
                "legacy Session {key} write at {id}"
            );
        }
    }

    let current = accepted_frontier(agent.database()).await?;
    for entry in changes(
        agent.database(),
        CONFIG_STORE,
        &reference.frontier,
        &current,
    )
    .await?
    {
        let id = entry.id_ref();
        let delta = atom::decode_doc(entry.data(CONFIG_STORE)?)
            .with_context(|| format!("invalid Agent config delta at {id}"))?;
        ensure!(!delta.is_atomic(), "atomic Agent config store at {id}");
        if let Some(value) = delta.get_literal(KEY) {
            // A singleton Entry cut sees this whole replacement, not a later
            // restore or the winner at a joined frontier.
            ensure!(
                value.as_text().is_some() || value.as_doc().is_some_and(|doc| doc.is_atomic()),
                "invalid Agent config replacement at {id}"
            );
            let (config, _) = agent
                .read_config_bound(&Snapshot::from([id.clone()]))
                .await
                .with_context(|| format!("invalid Agent config replacement at {id}"))?;
            ensure!(
                config.inference.is_some(),
                "legacy Agent config replacement at {id}"
            );
        } else {
            ensure!(
                !delta.is_tombstone_literal(KEY),
                "deleted Agent config at {id}"
            );
        }
    }
    let (config, _) = agent.read_config_bound(&current).await?;
    ensure!(
        config.inference.is_some(),
        "missing current versioned Agent profile"
    );
    Ok(())
}

async fn changes(
    db: &Database,
    store: &str,
    prefix: &Snapshot,
    current: &Snapshot,
) -> anyhow::Result<Vec<Entry>> {
    let before: std::collections::HashSet<_> = store_entries_at(db, store, prefix)
        .await?
        .into_iter()
        .map(|entry| entry.id())
        .collect();
    Ok(store_entries_at(db, store, current)
        .await?
        .into_iter()
        .filter(|entry| !before.contains(entry.id_ref()))
        .collect())
}

#[derive(Clone, Copy)]
enum Drift {
    AgentConfig,
    SessionModel,
    SessionAgentModels,
}

// Model a signed write from an older client, not today's guarded helper.
async fn raw_session_edit(db: &Database, key: &str, value: Option<&str>) -> anyhow::Result<()> {
    let txn = db.new_transaction().await?;
    let store = txn.get_store::<DocStore>(META_STORE).await?;
    if let Some(value) = value {
        store.set_string(key, value).await?;
    } else {
        assert!(store.delete(key).await?);
    }
    txn.commit().await?;
    Ok(())
}

#[tokio::test]
async fn pinned_fixture_chat_refuses_restored_legacy_agent_config() -> anyhow::Result<()> {
    Box::pin(exercise_drift(Drift::AgentConfig)).await
}

#[tokio::test]
async fn pinned_fixture_chat_refuses_restored_legacy_session_model() -> anyhow::Result<()> {
    Box::pin(exercise_drift(Drift::SessionModel)).await
}

#[tokio::test]
async fn pinned_fixture_chat_refuses_restored_legacy_session_agent_models() -> anyhow::Result<()> {
    Box::pin(exercise_drift(Drift::SessionAgentModels)).await
}

async fn exercise_drift(drift: Drift) -> anyhow::Result<()> {
    let disk = tempfile::tempdir()?;
    let (shared, db, agent, x) = Box::pin(setup_fixture(&disk, Binding::OpenRouter, None)).await?;
    let agent_id = agent.id();
    let root = db.root_id().clone();
    let original_cut = db.snapshot().await?;
    let pin = Session::history_at(&db, &original_cut)
        .await?
        .agent_pin(&agent_id)
        .await?
        .unwrap()
        .1
        .clone();
    let original = agent.read_config_ref(&pin).await?;
    let (owner, store, reason) = match drift {
        Drift::AgentConfig => {
            // Model an older config writer's whole native record, which does
            // not round-trip the profile it doesn't know about.
            agent.write_config(&config(B)).await?;
            (
                agent.database(),
                CONFIG_STORE,
                "legacy Agent config replacement",
            )
        }
        Drift::SessionModel => {
            raw_session_edit(&db, "model", Some("legacy-model")).await?;
            (&db, META_STORE, "legacy Session model write")
        }
        Drift::SessionAgentModels => {
            let models = serde_json::json!({ AGENT: "legacy-agent-model" }).to_string();
            raw_session_edit(&db, "agent_models", Some(&models)).await?;
            (&db, META_STORE, "legacy Session agent_models write")
        }
    };
    let offending = owner.get_entry(&owner.snapshot().await?.tips()[0]).await?;
    let id = offending.id();
    let bytes = offending.data(store)?.to_vec();
    let signer = owner
        .auth_identity()
        .context("missing fixture signer")?
        .clone();
    assert_eq!(offending.auth().key, signer);

    match drift {
        Drift::AgentConfig => {
            agent.write_config(&original).await?;
            // Neither a compatible replacement nor an explicit repin can
            // move the fixture's boundary past the bad revision.
            assert!(
                Box::pin(Session::update_agent_pin(&db, &agent))
                    .await?
                    .is_some()
            );
        }
        Drift::SessionModel => raw_session_edit(&db, "model", None).await?,
        Drift::SessionAgentModels => raw_session_edit(&db, "agent_models", None).await?,
    }
    drop((agent, db, shared));

    let shared = reopen(&disk).await;
    let user = shared.login_account("test", "test-password").await?;
    let db = user.open_database(&root).await?;
    let agent = AgentDb::from_database(user.open_database(&agent_id).await?);
    assert_eq!(agent.read_config().await?, original);
    let meta = crate::session::try_read_meta_from_db(&db).await?;
    assert!(meta.model.is_none() && meta.agent_models.is_empty());
    let writer = Box::pin(x.fixture_writer(&db)).await?;
    let (input, attempt, recorder) = Box::pin(Session::submit_pinned_fixture(
        session(&writer).await,
        agent.clone(),
        message("user", "do not send"),
        AGENT.into(),
        TurnCancel::new(),
        intent::Submission {
            edit: None,
            one_call: Some(require_o()),
        },
    ))
    .await?;
    let session_cut = db.snapshot().await?;
    let agent_cut = agent.database().snapshot().await?;
    let lookups = x.lookups();
    let mut stub = Stub::default();
    let run = Box::pin(execute(
        &shared,
        &agent,
        &x,
        &input,
        &recorder,
        &mut stub,
        Admission::Single,
    ))
    .await;
    assert!(
        stub.requests.is_empty(),
        "legacy write reached the recording transport"
    );
    assert_eq!(x.lookups(), lookups, "legacy write reached custody");
    assert_eq!(run.unwrap_err().to_string(), format!("{reason} at {id}"));
    assert_eq!(db.snapshot().await?, session_cut);
    assert_eq!(agent.database().snapshot().await?, agent_cut);

    let owner = if matches!(drift, Drift::AgentConfig) {
        agent.database()
    } else {
        &db
    };
    let retained = owner.get_entry(&id).await?;
    assert_eq!(retained.auth().key, signer);
    assert_eq!(retained.data(store)?.to_vec(), bytes);
    let history = Session::history(&db).await?;
    let current_pin = history.agent_pin(&agent_id).await?.unwrap();
    assert_eq!(history.accepted_agent_pin(&input).await?, Some(current_pin));
    assert_eq!(current_pin.1 != &pin, matches!(drift, Drift::AgentConfig));
    let original_history = Session::history_at(&db, &original_cut).await?;
    assert_eq!(
        original_history.agent_pin(&agent_id).await?.unwrap().1,
        &pin
    );
    assert_eq!(agent.read_config_ref(&pin).await?, original);
    assert!(
        history
            .recorded_call(&recorder.call_id(0), &attempt.attempt_id)
            .await?
            .is_none()
    );
    assert!(history.conversation_accounting().await?.is_empty());
    Ok(())
}
