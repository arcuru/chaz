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
    // A pin and profile must already agree at activation. A later pin
    // (even the input's pin) must not move the Agent boundary past bad writes.
    let (_, reference) = initial
        .agent_pin(&agent.id())
        .await?
        .context("missing Agent pin at fixture activation")?;
    let baseline = agent.read_config_ref(reference).await?;
    ensure!(
        baseline.inference.is_some(),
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
            ensure!(
                config.model == baseline.model,
                "legacy Agent model drift at {id}"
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
    AgentModel,
    SessionModel,
    SessionAgentModels,
}

impl Drift {
    fn is_agent(self) -> bool {
        matches!(self, Self::AgentConfig | Self::AgentModel)
    }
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
async fn pinned_fixture_chat_refuses_restored_legacy_agent_model() -> anyhow::Result<()> {
    Box::pin(exercise_drift(Drift::AgentModel)).await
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
    let problem = matches!(drift, Drift::AgentModel).then_some("legacy-model-baseline");
    let (shared, db, agent, x) =
        Box::pin(setup_fixture(&disk, Binding::OpenRouter, problem)).await?;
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
        Drift::AgentModel => {
            // This replacement round-trips the entire alias profile. Only
            // the legacy default has drifted, and later returns to its value.
            assert!(original.inference.is_some() && original.model.is_some());
            let mut revised = original.clone();
            revised.model = None;
            agent.write_config(&revised).await?;
            (agent.database(), CONFIG_STORE, "legacy Agent model drift")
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
        Drift::AgentConfig | Drift::AgentModel => {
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
    let (input, recorder) = Box::pin(submit_probe(&db, &agent, &x)).await?;
    Box::pin(assert_dispatch_refused(
        &shared,
        &db,
        &agent,
        &x,
        &input,
        &recorder,
        &format!("{reason} at {id}"),
    ))
    .await?;

    let owner = if drift.is_agent() {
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
    assert_eq!(current_pin.1 != &pin, drift.is_agent());
    let original_history = Session::history_at(&db, &original_cut).await?;
    assert_eq!(
        original_history.agent_pin(&agent_id).await?.unwrap().1,
        &pin
    );
    assert_eq!(agent.read_config_ref(&pin).await?, original);
    if matches!(drift, Drift::AgentModel) {
        let (offending_config, _) = agent.read_config_bound(&Snapshot::from([id])).await?;
        assert_eq!(offending_config.inference, original.inference);
        assert!(offending_config.model.is_none());
    }
    Ok(())
}

async fn submit_probe(
    db: &Database,
    agent: &AgentDb,
    x: &Installation,
) -> anyhow::Result<(ID, TurnRecorder)> {
    let writer = Box::pin(x.fixture_writer(db)).await?;
    let (input, _, recorder) = Box::pin(Session::submit_pinned_fixture(
        session(&writer).await,
        agent.clone(),
        message("user", "probe admission"),
        AGENT.into(),
        TurnCancel::new(),
        intent::Submission::OneCall {
            observed: Box::pin(observe_choice(db, agent)).await?,
            request: require_o(),
        },
    ))
    .await?;
    Ok((input, recorder))
}

async fn assert_dispatch_refused(
    shared: &Instance,
    db: &Database,
    agent: &AgentDb,
    x: &Installation,
    input: &ID,
    recorder: &TurnRecorder,
    reason: &str,
) -> anyhow::Result<()> {
    let session_cut = db.snapshot().await?;
    let agent_cut = agent.database().snapshot().await?;
    let lookups = x.lookups();
    let mut stub = Stub::default();
    let run = Box::pin(execute(
        shared,
        agent,
        x,
        input,
        recorder,
        &mut stub,
        Admission::Single,
    ))
    .await;
    assert!(
        stub.requests.is_empty(),
        "inadmissible fixture reached transport"
    );
    assert_eq!(x.lookups(), lookups, "inadmissible fixture reached custody");
    assert_eq!(run.unwrap_err().to_string(), reason);
    assert_eq!(db.snapshot().await?, session_cut);
    assert_eq!(agent.database().snapshot().await?, agent_cut);
    let history = Session::history(db).await?;
    assert!(
        history
            .recorded_call(&recorder.call_id(0), &recorder.attempt.attempt_id)
            .await?
            .is_none()
    );
    assert!(history.conversation_accounting().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn pinned_fixture_chat_refuses_missing_activation_pin_after_late_pin() -> anyhow::Result<()> {
    Box::pin(exercise_pairing(
        "missing-activation-pin",
        Some("missing Agent pin at fixture activation"),
    ))
    .await
}

#[tokio::test]
async fn pinned_fixture_chat_refuses_unprofiled_activation_pin_after_repin() -> anyhow::Result<()> {
    Box::pin(exercise_pairing(
        "unprofiled-activation-pin",
        Some("missing versioned Agent profile at fixture activation"),
    ))
    .await
}

#[tokio::test]
async fn pinned_fixture_chat_allows_profile_edit_and_repin_with_unchanged_legacy_model()
-> anyhow::Result<()> {
    Box::pin(exercise_pairing("legacy-model-baseline", None)).await
}

async fn exercise_pairing(problem: &str, refusal: Option<&str>) -> anyhow::Result<()> {
    let disk = tempfile::tempdir()?;
    let (shared, db, agent, x) =
        Box::pin(setup_fixture(&disk, Binding::OpenRouter, Some(problem))).await?;
    let agent_id = agent.id();
    let root = db.root_id().clone();
    if refusal.is_none() {
        let mut revised = agent.read_config().await?;
        let mut profile = json!(revised.inference);
        profile["aliases"][0]["default_reasoning"] = json!({"effort":"high"});
        revised.inference = Some(serde_json::from_value(profile)?);
        revised.system_prompt = B.into();
        agent.write_config(&revised).await?;
        assert!(
            Box::pin(Session::update_agent_pin(&db, &agent))
                .await?
                .is_some()
        );
    }
    drop((agent, db, shared));

    let shared = reopen(&disk).await;
    let user = shared.login_account("test", "test-password").await?;
    let db = user.open_database(&root).await?;
    let agent = AgentDb::from_database(user.open_database(&agent_id).await?);
    let (input, recorder) = Box::pin(submit_probe(&db, &agent, &x)).await?;
    let history = Session::history(&db).await?;
    let activation = history.fixture_settings_activation().await?;
    let initial = Session::history_at(&db, &Snapshot::from([activation.clone()])).await?;
    let current = history
        .agent_pin(&agent_id)
        .await?
        .context("missing repaired pin")?;
    let current_config = agent.read_config_ref(current.1).await?;
    assert!(current_config.inference.is_some());
    assert_eq!(history.accepted_agent_pin(&input).await?, Some(current));
    let initial_config = match initial.agent_pin(&agent_id).await? {
        Some((id, reference)) => {
            assert_eq!(id, activation);
            assert_ne!(reference, current.1);
            Some(agent.read_config_ref(reference).await?)
        }
        None => None,
    };
    match problem {
        "missing-activation-pin" => assert!(initial_config.is_none()),
        "unprofiled-activation-pin" => assert!(initial_config.unwrap().inference.is_none()),
        "legacy-model-baseline" => {
            let initial_config = initial_config.unwrap();
            assert_ne!(initial_config.inference, current_config.inference);
            assert!(initial_config.model.is_some());
            assert_eq!(initial_config.model, current_config.model);
        }
        _ => unreachable!("unknown pairing fixture"),
    }
    if let Some(reason) = refusal {
        return Box::pin(assert_dispatch_refused(
            &shared, &db, &agent, &x, &input, &recorder, reason,
        ))
        .await;
    }

    let mut stub = Stub::default();
    Box::pin(execute(
        &shared,
        &agent,
        &x,
        &input,
        &recorder,
        &mut stub,
        Admission::Single,
    ))
    .await?;
    assert_eq!(stub.requests.len(), 1);
    assert_eq!(stub.requests[0]["model"], O);
    assert_eq!(stub.requests[0]["reasoning"], json!({"effort":"high"}));
    assert_eq!(stub.requests[0]["messages"][0]["content"], B);
    let history = Session::history(&db).await?;
    assert_eq!(history.conversation_accounting().await?.len(), 1);
    Ok(())
}
