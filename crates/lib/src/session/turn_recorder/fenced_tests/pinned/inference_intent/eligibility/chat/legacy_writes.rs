use super::*;
use crate::{
    agent_db::CONFIG_STORE,
    session::{META_STORE, conversation::atom},
};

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

enum LegacyReasoningEdit {
    Set,
    Delete,
    Restore,
    Unchanged,
}

#[tokio::test]
async fn pinned_fixture_chat_refuses_set_legacy_session_reasoning() -> anyhow::Result<()> {
    Box::pin(exercise_legacy_reasoning(LegacyReasoningEdit::Set)).await
}

#[tokio::test]
async fn pinned_fixture_chat_refuses_deleted_legacy_session_reasoning() -> anyhow::Result<()> {
    Box::pin(exercise_legacy_reasoning(LegacyReasoningEdit::Delete)).await
}

#[tokio::test]
async fn pinned_fixture_chat_refuses_restored_legacy_session_reasoning() -> anyhow::Result<()> {
    Box::pin(exercise_legacy_reasoning(LegacyReasoningEdit::Restore)).await
}

#[tokio::test]
async fn pinned_fixture_chat_allows_preboundary_legacy_session_reasoning() -> anyhow::Result<()> {
    Box::pin(exercise_legacy_reasoning(LegacyReasoningEdit::Unchanged)).await
}

async fn exercise_legacy_reasoning(edit: LegacyReasoningEdit) -> anyhow::Result<()> {
    const KEY: &str = "reasoning_overrides";
    const REVISED: &str = r#"{ "[\"openrouter\",\"anthropic/o\"]": "none" }"#;
    let disk = tempfile::tempdir()?;
    let problem =
        (!matches!(edit, LegacyReasoningEdit::Set)).then_some("legacy-reasoning-baseline");
    let (shared, db, agent, x) =
        Box::pin(setup_fixture(&disk, Binding::OpenRouter, problem)).await?;
    let root = db.root_id().clone();
    let agent_id = agent.id();

    let offending = if matches!(edit, LegacyReasoningEdit::Unchanged) {
        None
    } else {
        let value = (!matches!(edit, LegacyReasoningEdit::Delete)).then_some(REVISED);
        raw_session_edit(&db, KEY, value).await?;
        let entry = db.get_entry(&db.snapshot().await?.tips()[0]).await?;
        let delta = atom::decode_doc(entry.data(META_STORE)?)?;
        assert_eq!(delta.get_literal(KEY).and_then(|v| v.as_text()), value);
        assert_eq!(delta.is_tombstone_literal(KEY), value.is_none());
        for key in ["model", "agent_models"] {
            assert!(delta.get_literal(key).is_none() && !delta.is_tombstone_literal(key));
        }
        if matches!(edit, LegacyReasoningEdit::Restore) {
            raw_session_edit(&db, KEY, Some(RETAINED_REASONING)).await?;
        }
        Some(entry)
    };
    update_meta_on_db(&db, |meta| meta.description = Some("unrelated edit".into())).await?;
    drop((agent, db, shared));

    let shared = reopen(&disk).await;
    let user = shared.login_account("test", "test-password").await?;
    let db = user.open_database(&root).await?;
    let agent = AgentDb::from_database(user.open_database(&agent_id).await?);
    let txn = db.new_transaction().await?;
    let meta = txn.get_store::<DocStore>(META_STORE).await?;
    assert_eq!(meta.get_string("description").await?, "unrelated edit");
    match edit {
        LegacyReasoningEdit::Set => assert_eq!(meta.get_string(KEY).await?, REVISED),
        LegacyReasoningEdit::Delete => {
            assert!(meta.get_string(KEY).await.unwrap_err().is_not_found())
        }
        LegacyReasoningEdit::Restore | LegacyReasoningEdit::Unchanged => {
            assert_eq!(meta.get_string(KEY).await?, RETAINED_REASONING);
        }
    }
    let (input, recorder) = Box::pin(submit_probe(&db, &agent, &x)).await?;
    if let Some(entry) = offending {
        let id = entry.id_ref();
        Box::pin(assert_dispatch_refused(
            &shared,
            &db,
            &agent,
            &x,
            &input,
            &recorder,
            &format!("legacy Session {KEY} write at {id}"),
        ))
        .await?;
        assert_eq!(
            db.get_entry(id).await?.data(META_STORE)?,
            entry.data(META_STORE)?
        );
    } else {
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
        assert!(stub.requests[0].get("reasoning").is_none());
        assert_eq!(
            Session::history(&db)
                .await?
                .conversation_accounting()
                .await?
                .len(),
            1
        );
    }
    Ok(())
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

pub(super) async fn submit_probe(
    db: &Database,
    agent: &AgentDb,
    x: &Installation,
) -> anyhow::Result<(ID, FixtureRecorder)> {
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

#[tokio::test]
async fn preflight_selection_keeps_the_addressed_v2_input_after_repin() -> anyhow::Result<()> {
    let disk = tempfile::tempdir()?;
    let (_shared, db, agent, x) = Box::pin(setup_fixture(&disk, Binding::OpenRouter, None)).await?;
    let original = agent.read_config().await?;
    let before_input = db.snapshot().await?;
    let (input, recorder) = Box::pin(submit_probe(&db, &agent, &x)).await?;

    let mut revised = original.clone();
    revised.system_prompt = B.into();
    agent.write_config(&revised).await?;
    assert!(
        Box::pin(Session::update_agent_pin(&db, &agent))
            .await?
            .is_some()
    );
    // Even the first intent Store registration can postdate this input.
    let at = db.snapshot().await?;
    let txn = db.new_transaction_at(&at).await?;
    let heads = intent::read_at(&db, &at, &agent.id()).await?;
    intent::stage(&db, &txn, &agent.id(), heads, select("small")).await?;
    txn.commit().await?;
    update_meta_on_db(&db, |meta| meta.description = Some("unrelated edit".into())).await?;

    let session_tips = db.snapshot().await?;
    let agent_tips = agent.database().snapshot().await?;
    let history = Session::history_at(&db, &session_tips).await?;
    for sequence in [0, 1] {
        let (config, defaults, one_call) =
            Box::pin(history.preflight_selection(&input, &agent, &recorder.call_id(sequence)))
                .await?;
        assert_eq!(config, original);
        assert_eq!(defaults, intent::Value::default());
        assert_eq!(one_call, (sequence == 0).then(|| require_o().into()));
    }

    let call = recorder.call_id(0);
    let metadata_entry = &session_tips.tips()[0];
    assert!(db.get_entry(metadata_entry).await?.in_subtree(META_STORE));
    for (entry, key, mismatch) in [
        (metadata_entry, call.clone(), "input"),
        (
            &input,
            CallId {
                request: "other request".into(),
                ..call.clone()
            },
            "request",
        ),
        (
            &input,
            CallId {
                branch: "other branch".into(),
                ..call.clone()
            },
            "branch",
        ),
    ] {
        assert!(
            Box::pin(history.preflight_selection(entry, &agent, &key))
                .await
                .is_err(),
            "preflight accepted the wrong {mismatch}"
        );
    }
    let stale = Session::history_at(&db, &before_input).await?;
    assert!(
        Box::pin(stale.preflight_selection(&input, &agent, &call))
            .await
            .is_err(),
        "preflight found the input outside the selected cut"
    );
    assert_eq!(db.snapshot().await?, session_tips);
    assert_eq!(agent.database().snapshot().await?, agent_tips);

    // Session selection is fixed, but this same handle must still see new
    // Agent drift, even after the current config has been restored.
    agent.write_config(&config(B)).await?;
    agent.write_config(&revised).await?;
    let restored = agent.database().snapshot().await?;
    let error = Box::pin(history.preflight_selection(&input, &agent, &call))
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("legacy Agent config replacement")
    );
    assert_eq!(db.snapshot().await?, session_tips);
    assert_eq!(agent.database().snapshot().await?, restored);
    Ok(())
}

#[tokio::test]
async fn preflight_selection_refuses_pinned_v1_even_with_a_valid_call() -> anyhow::Result<()> {
    let disk = tempfile::tempdir()?;
    let (_shared, db, agent, x) = Box::pin(setup_fixture(
        &disk,
        Binding::OpenRouter,
        Some("descriptor"),
    ))
    .await?;
    let (input, recorder) = Box::pin(submit_probe(&db, &agent, &x)).await?;
    let call = recorder.call_id(0);
    let session_tips = db.snapshot().await?;
    let agent_tips = agent.database().snapshot().await?;
    let history = Session::history_at(&db, &session_tips).await?;
    let (_, _, request) = Box::pin(history.accepted_selection(&input, &agent, &call)).await?;
    assert_eq!(request, Some(require_o().into()));
    assert!(
        Box::pin(history.preflight_selection(&input, &agent, &call))
            .await
            .is_err()
    );
    assert_eq!(db.snapshot().await?, session_tips);
    assert_eq!(agent.database().snapshot().await?, agent_tips);
    Ok(())
}

#[tokio::test]
async fn preflight_selection_refuses_ordinary_session_history() -> anyhow::Result<()> {
    let (instance, _, db) = crate::session::test_helpers::test_session_db().await;
    let agent = agent(&instance, AGENT, A).await;
    let request = session(&db)
        .await
        .lock()
        .await
        .add_entry(message("user", "ordinary input"))
        .await?;
    let call = CallId {
        request: request.as_str().into(),
        branch: BRANCH.into(),
        model_sequence: 0,
    };
    let session_tips = db.snapshot().await?;
    let agent_tips = agent.database().snapshot().await?;
    let history = Session::history_at(&db, &session_tips).await?;
    assert!(
        Box::pin(history.preflight_selection(&session_tips.tips()[0], &agent, &call))
            .await
            .is_err()
    );
    assert_eq!(db.snapshot().await?, session_tips);
    assert_eq!(agent.database().snapshot().await?, agent_tips);
    Ok(())
}

pub(super) async fn assert_dispatch_refused(
    shared: &Instance,
    db: &Database,
    agent: &AgentDb,
    x: &Installation,
    input: &ID,
    recorder: &FixtureRecorder,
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
    let before = db.snapshot().await?;
    let agent_before = agent.database().snapshot().await?;
    let history = Session::history_at(&db, &before).await?;
    let pairing = Box::pin(history.verify_fixture_pair(&agent)).await;
    if let Some(reason) = refusal {
        assert_eq!(pairing.unwrap_err().to_string(), reason);
    } else {
        // A compatible later pin does not replace the verified original pair.
        let (activation, reference) = pairing?;
        assert_ne!(history.agent_pin(&agent_id).await?.unwrap().0, &activation);
        assert_ne!(history.agent_pin(&agent_id).await?.unwrap().1, &reference);
    }
    assert_eq!(db.snapshot().await?, before);
    assert_eq!(agent.database().snapshot().await?, agent_before);
    let (input, recorder) = Box::pin(submit_probe(&db, &agent, &x)).await?;
    let history = Session::history(&db).await?;
    let fixture = Box::pin(history.fixture_read()).await?;
    let activation = fixture.settings_activation()?;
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
