use super::*;
use crate::{
    config::ReasoningEffort,
    inference::{
        AnswerRequest,
        Reasoning::{Effort, ProviderDefault},
    },
    session::conversation::{
        ConversationError,
        intent::{
            self,
            Change::{Reset, Set},
            Edit, ObservedChoice, Patch, SettingsPatch,
        },
        staging::MessageRole,
    },
};

mod defaults_read;
#[cfg(unix)]
mod eligibility;

const ALIAS: &str = "~model.a";

fn settings(patch: SettingsPatch) -> Patch {
    Patch {
        by_alias: [(ALIAS.into(), patch)].into(),
        ..Default::default()
    }
}

fn select(alias: &str) -> Edit {
    Edit::Patch(Patch {
        alias: Some(Set(alias.into())),
        ..Default::default()
    })
}

#[cfg(unix)]
async fn observe_choice(db: &Database, agent: &AgentDb) -> anyhow::Result<ObservedChoice> {
    let history = Box::pin(Session::history(db)).await?;
    Ok(Box::pin(ObservedChoice::read_at(db, history.snapshot(), &agent.id())).await?)
}

// A synthetic user append gives even a no-op a real Entry to inspect. This
// exercises staging, not host acceptance or dispatch.
async fn submit(db: &Database, at: &Snapshot, agent: &ID, edit: Edit, changed: bool) -> ID {
    let txn = db.new_transaction_at(at).await.unwrap();
    let heads = intent::read_at(db, at, agent).await.unwrap();
    let value = intent::stage(db, &txn, agent, heads, edit).await.unwrap();
    Staging::at(db, at, &txn, "fixture")
        .await
        .unwrap()
        .append(vec![(
            Payload::Input {
                sender: "user".into(),
                text: "hello".into(),
            },
            View::Message(MessageRole::User),
        )])
        .await
        .unwrap();
    let id = txn.commit().await.unwrap();
    let entry = db.get_entry(&id).await.unwrap();
    assert_eq!(entry.in_subtree(intent::STORE), changed);
    assert_eq!(
        agreed(db, &Snapshot::from([id.clone()]), agent).await,
        value
    );
    id
}

async fn agreed(db: &Database, at: &Snapshot, agent: &ID) -> intent::Value {
    intent::read_at(db, at, agent)
        .await
        .unwrap()
        .agreed()
        .unwrap()
}

#[tokio::test]
async fn sparse_defaults_reopen_and_reset_without_touching_another_session() {
    let disk = tempfile::tempdir().unwrap();
    let (instance, db) = sqlite_fixture_db(&disk).await;
    let first = agent(&instance, "first", A).await;
    let id = first.id();
    let pin = Session::fixture_join_agent(&session(&db).await, &first)
        .await
        .unwrap();
    assert!(!db.get_entry(&pin).await.unwrap().in_subtree(intent::STORE));
    let base = db.snapshot().await.unwrap();
    // Even a reset before the first edit must not register a new store.
    let initial = submit(
        &db,
        &base,
        &id,
        Edit::Patch(Patch {
            alias: Some(Reset),
            ..Default::default()
        }),
        false,
    )
    .await;
    let txn = db.new_transaction().await.unwrap();
    assert!(
        txn.get_index()
            .await
            .unwrap()
            .get_entry(intent::STORE)
            .await
            .unwrap_err()
            .is_not_found()
    );
    drop(txn);
    let mut patch = settings(SettingsPatch {
        candidate: Some(Set("route.1".into())),
        reasoning: Some(Set(ProviderDefault)),
    });
    patch.alias = Some(Set(ALIAS.into()));
    submit(
        &db,
        &Snapshot::from([initial]),
        &id,
        Edit::Patch(patch.clone()),
        true,
    )
    .await;
    let root = db.root_id().clone();
    drop((db, first, instance));

    let instance = reopen(&disk).await;
    let mut user = instance
        .login_account("test", "test-password")
        .await
        .unwrap();
    let db = user.open_database(&root).await.unwrap();
    let first = AgentDb::from_database(user.open_database(&id).await.unwrap());
    let second = user
        .create_database(eidetica::crdt::Doc::new(), &user.get_default_key().unwrap())
        .await
        .unwrap();
    Session::fixture_join_agent(&session(&second).await, &first)
        .await
        .unwrap();
    assert_eq!(
        agreed(&second, &second.snapshot().await.unwrap(), &id).await,
        intent::Value::default()
    );
    let saved = db.snapshot().await.unwrap();
    let value = agreed(&db, &saved, &id).await;
    let view = value.intent();
    assert_eq!(view.alias, Some(ALIAS));
    assert_eq!(view.by_alias[ALIAS].reasoning, Some(ProviderDefault));
    assert_eq!(view.by_alias[ALIAS].candidate, Some("route.1"));
    submit(&db, &saved, &id, Edit::Patch(patch), false).await;
    let patch = settings(SettingsPatch {
        reasoning: Some(Set(Effort(ReasoningEffort::None))),
        ..Default::default()
    });
    submit(
        &db,
        &db.snapshot().await.unwrap(),
        &id,
        Edit::Patch(patch),
        true,
    )
    .await;
    let at = db.snapshot().await.unwrap();
    let value = agreed(&db, &at, &id).await;
    assert_eq!(
        value.by_alias[ALIAS].reasoning,
        Some(Effort(ReasoningEffort::None))
    );
    assert_eq!(value.by_alias[ALIAS].candidate.as_deref(), Some("route.1"));
    let mut reset = settings(SettingsPatch {
        candidate: Some(Reset),
        reasoning: Some(Reset),
    });
    reset.alias = Some(Reset);
    submit(&db, &at, &id, Edit::Patch(reset.clone()), true).await;
    let cleared = db.snapshot().await.unwrap();
    assert_eq!(agreed(&db, &cleared, &id).await, intent::Value::default());
    submit(&db, &cleared, &id, Edit::Patch(reset), false).await;
    assert_eq!(
        agreed(&db, &saved, &id).await.by_alias[ALIAS].reasoning,
        Some(ProviderDefault)
    );
}

#[tokio::test]
async fn pinned_fixture_binds_edit_and_request_only_to_the_addressed_call() {
    use crate::{inference::Mode, session::CallId};
    let (instance, _, db) = crate::session::test_helpers::test_session_db().await;
    let first = agent(&instance, "first", A).await;
    let other = agent(&instance, "other", OTHER).await;
    let session = session(&db).await;
    let revision = |model| AgentDbConfig {
        inference: Some(profile(model)),
        ..config(A)
    };
    first.write_config(&revision("old")).await.unwrap();
    other.write_config(&revision("peer")).await.unwrap();
    let pin = Session::fixture_join_agent(&session, &first).await.unwrap();
    Session::fixture_join_agent(&session, &other).await.unwrap();
    let base = db.snapshot().await.unwrap();
    // Today's Agent head has no aliases. Only the accepted pin can validate this.
    first.write_config(&config(B)).await.unwrap();
    let send = |observed, alias, request| {
        Box::pin(Session::submit_pinned_fixture(
            session.clone(),
            first.clone(),
            message("user", "answer"),
            AGENT.into(),
            TurnCancel::new(),
            intent::Submission::Edit {
                observed,
                edit: select(alias),
                one_call: Some(request),
            },
        ))
    };
    let mut request = AnswerRequest {
        mode: Mode::Require,
        alias: None,
        candidate: Some("o".into()),
        reasoning: Some(Effort(ReasoningEffort::None)),
    };
    // o belongs to the old default flash but not the newly staged small.
    let observed = ObservedChoice::read_at(&db, &base, &first.id())
        .await
        .unwrap();
    let failure = send(observed.clone(), "small", request.clone())
        .await
        .err()
        .unwrap();
    assert!(matches!(
        failure.downcast_ref::<ConversationError>(),
        Some(ConversationError::Malformed(_))
    ));
    assert_eq!(db.snapshot().await.unwrap(), base);
    // o cannot honor this effort. That is a route refusal, not malformed input.
    request.alias = Some("flash".into());
    let (input, attempt, recorder) = send(observed, "small", request.clone()).await.unwrap();
    let accepted = db.snapshot().await.unwrap();
    assert_eq!(accepted, Snapshot::from([input.clone()]));
    let entry = db.get_entry(&input).await.unwrap();
    assert_eq!(Snapshot::from(entry.parents().unwrap()), base);
    for store in [
        intent::STORE,
        "conversation_v1",
        "conversation_provenance_v1",
        crate::session::TURN_ATTEMPTS_STORE,
    ] {
        assert!(entry.in_subtree(store), "missing {store}");
    }
    let call = CallId {
        request: attempt.request_id.as_str().into(),
        branch: recorder.identity.execution_id.unwrap(),
        model_sequence: 0,
    };
    // An unsettled attempt blocks even after successfully staging a new edit.
    let observed = ObservedChoice::read_at(&db, &accepted, &first.id())
        .await
        .unwrap();
    let duplicate = send(observed, "flash", request.clone())
        .await
        .err()
        .unwrap();
    assert!(matches!(
        duplicate.downcast_ref::<ConversationError>(),
        Some(ConversationError::IdentityConflict(_))
    ));
    assert_eq!(db.snapshot().await.unwrap(), accepted);
    submit(&db, &accepted, &first.id(), select("flash"), true).await;
    first.write_config(&revision("new")).await.unwrap();
    assert!(
        Session::update_agent_pin(&db, &first)
            .await
            .unwrap()
            .is_some()
    );
    let history = Session::history(&db).await.unwrap();
    assert_eq!(
        history.accepted_agent_pin(&input).await.unwrap().unwrap().0,
        &pin
    );
    for sequence in [0, 0, 1] {
        let logical = CallId {
            model_sequence: sequence,
            ..call.clone()
        };
        let (config, defaults, one_call) =
            Box::pin(history.accepted_selection(&input, &first, &logical))
                .await
                .unwrap();
        assert_eq!(default_model(&config), "old");
        assert_eq!(defaults.alias.as_deref(), Some("small"));
        assert_eq!(one_call, (sequence == 0).then(|| request.clone().into()));
    }
    assert!(
        Box::pin(history.accepted_selection(&input, &other, &call))
            .await
            .is_err()
    );
    for unrelated in [
        CallId {
            branch: "child".into(),
            ..call.clone()
        },
        CallId {
            request: "steer".into(),
            ..call
        },
    ] {
        assert!(
            Box::pin(history.accepted_selection(&input, &first, &unrelated))
                .await
                .is_err()
        );
    }
    let at = db.snapshot().await.unwrap();
    let prior = Snapshot::from([submit(&db, &at, &other.id(), select("small"), true).await]);
    // With no edit the request inherits small, not the profile default flash.
    request.mode = Mode::Prefer;
    request.alias = None;
    let invalid = Box::pin(Session::submit_pinned_fixture(
        session.clone(),
        other.clone(),
        message("user", "prefer o"),
        AGENT.into(),
        TurnCancel::new(),
        intent::Submission::OneCall {
            observed: ObservedChoice::read_at(&db, &prior, &other.id())
                .await
                .unwrap(),
            request,
        },
    ))
    .await
    .err()
    .unwrap();
    assert!(matches!(
        invalid.downcast_ref::<ConversationError>(),
        Some(ConversationError::Malformed(_))
    ));
    assert_eq!(db.snapshot().await.unwrap(), prior);
    let (ordinary, attempt, recorder) = Box::pin(Session::start_pinned_fixture(
        session,
        other.clone(),
        message("user", "ordinary"),
        AGENT.into(),
        TurnCancel::new(),
    ))
    .await
    .unwrap();
    assert!(
        !db.get_entry(&ordinary)
            .await
            .unwrap()
            .in_subtree(intent::STORE)
    );
    let next = CallId {
        request: attempt.request_id.as_str().into(),
        branch: recorder.identity.execution_id.unwrap(),
        model_sequence: 0,
    };
    let history = Session::history(&db).await.unwrap();
    let (_, defaults, one_call) = Box::pin(history.accepted_selection(&ordinary, &other, &next))
        .await
        .unwrap();
    assert_eq!(defaults.alias.as_deref(), Some("small"));
    assert_eq!(one_call, None);
}

#[tokio::test]
async fn pinned_fixture_rejects_stale_edit_even_after_compatible_repin() -> anyhow::Result<()> {
    use crate::inference::Mode;
    let (instance, _, db) = crate::session::test_helpers::test_session_db().await;
    let first = agent(&instance, "first", A).await;
    let other = agent(&instance, "other", OTHER).await;
    let mut config = AgentDbConfig {
        inference: Some(profile("same")),
        ..config(A)
    };
    first.write_config(&config).await?;
    let live = session(&db).await;
    Session::fixture_join_agent(&live, &first).await?;
    Session::fixture_join_agent(&live, &other).await?;
    let old = db.snapshot().await?;
    let observed = ObservedChoice::read_at(&db, &old, &first.id()).await?;
    let wrong_agent = ObservedChoice::read_at(&db, &old, &other.id()).await?;
    config.system_prompt = B.into();
    first.write_config(&config).await?;
    assert!(Session::update_agent_pin(&db, &first).await?.is_some());
    let current = db.snapshot().await?;
    let fresh = ObservedChoice::read_at(&db, &current, &first.id()).await?;
    assert_ne!(observed.binding.pin, fresh.binding.pin);
    assert_eq!(observed.binding.intent_heads, fresh.binding.intent_heads);

    // Even a currently correct binding must describe what was at the claimed cut.
    let mismatched_cut = ObservedChoice {
        binding: fresh.binding.clone(),
        frontier: old,
    };
    let mut wrong_session = fresh.clone();
    wrong_session.binding.session = first.id();
    let mut foreign_cut = fresh.clone();
    foreign_cut.frontier = first.database().snapshot().await?;
    let request = AnswerRequest {
        mode: Mode::Require,
        alias: Some("flash".into()),
        candidate: Some("o".into()),
        reasoning: None,
    };
    for (observed, one_call) in [
        (observed.clone(), None),
        (observed, Some(request)),
        (mismatched_cut, None),
        (wrong_agent, None),
        (wrong_session, None),
        (foreign_cut, None),
    ] {
        let failure = Box::pin(Session::submit_pinned_fixture(
            live.clone(),
            first.clone(),
            message("user", "do not accept"),
            AGENT.into(),
            TurnCancel::new(),
            intent::Submission::Edit {
                observed,
                edit: select("small"),
                one_call,
            },
        ))
        .await
        .err()
        .expect("invalid observed choice was accepted");
        assert!(matches!(
            failure.downcast_ref::<ConversationError>(),
            Some(ConversationError::InvalidScope(_))
        ));
        // No input, intent mutation, or Started row was committed.
        assert_eq!(db.snapshot().await?, current);
    }

    // A valid and reachable observation is still not valid for an earlier
    // transaction if its frontier is outside those actual input parents.
    let later = submit(&db, &current, &other.id(), select("small"), true).await;
    let later = ObservedChoice::read_at(&db, &Snapshot::from([later]), &first.id()).await?;
    assert_eq!(later.binding, fresh.binding);
    assert!(matches!(
        later
            .validate(&db, &current, &first.id(), &fresh.binding.pin)
            .await,
        Err(ConversationError::InvalidScope(_))
    ));
    Ok(())
}

#[tokio::test]
async fn malformed_signed_value_is_not_an_inherited_default() {
    let (instance, _, db) = crate::session::test_helpers::test_session_db().await;
    let first = agent(&instance, "first", A).await;
    let id = first.id();
    Session::fixture_join_agent(&session(&db).await, &first)
        .await
        .unwrap();
    let base = db.snapshot().await.unwrap();
    let txn = db.new_transaction_at(&base).await.unwrap();
    txn.get_store::<intent::IntentStore>(intent::STORE)
        .await
        .unwrap()
        .0
        .set(
            crate::native_doc::field_key(&id.to_string()),
            r#"{"alias":null}"#,
        )
        .await
        .unwrap();
    let bad = Snapshot::from([txn.commit().await.unwrap()]);
    assert!(matches!(
        intent::read_at(&db, &bad, &id).await,
        Err(ConversationError::Integrity(_))
    ));
    assert_eq!(agreed(&db, &base, &id).await, intent::Value::default());
}

#[tokio::test]
async fn equal_siblings_agree_but_divergence_requires_an_observed_whole_value() {
    let (instance, _, db) = crate::session::test_helpers::test_session_db().await;
    let first = agent(&instance, "first", A).await;
    first
        .write_config(&AgentDbConfig {
            inference: Some(profile("first")),
            ..config(A)
        })
        .await
        .unwrap();
    let other = agent(&instance, "other", OTHER).await;
    let session = session(&db).await;
    Session::fixture_join_agent(&session, &first).await.unwrap();
    Session::fixture_join_agent(&session, &other).await.unwrap();
    let base = db.snapshot().await.unwrap();
    let id = first.id();
    let left = submit(&db, &base, &id, select("flash"), true).await;
    let right = submit(&db, &base, &id, select("flash"), true).await;
    let both = db.snapshot().await.unwrap();
    let equal = intent::read_at(&db, &both, &id).await.unwrap();
    assert_eq!(equal.alternatives().len(), 2);
    let chosen = equal.agreed().unwrap();
    assert_eq!(chosen.alias.as_deref(), Some("flash"));
    submit(&db, &both, &id, select("flash"), false).await;
    // A reset descending from only one of the equal heads is a real write.
    let reset = Edit::Patch(Patch {
        alias: Some(Reset),
        ..Default::default()
    });
    let cleared = submit(&db, &Snapshot::from([left]), &id, reset, true).await;
    submit(&db, &base, &other.id(), select("other"), true).await;
    let joined = db.snapshot().await.unwrap();
    let conflict = intent::read_at(&db, &joined, &id).await.unwrap();
    assert!(matches!(
        conflict.agreed(),
        Err(ConversationError::IdentityConflict(_))
    ));
    assert_eq!(
        agreed(&db, &joined, &other.id()).await.alias.as_deref(),
        Some("other")
    );
    assert_eq!(conflict.alternatives().len(), 2);
    assert_eq!(conflict.alternatives()[&right], chosen);
    assert_eq!(conflict.alternatives()[&cleared], intent::Value::default());
    assert!(matches!(
        Box::pin(Session::submit_pinned_fixture(
            session.clone(),
            first.clone(),
            message("user", "stale resolution"),
            AGENT.into(),
            TurnCancel::new(),
            intent::Submission::Edit {
                observed: ObservedChoice::read_at(&db, &both, &id).await.unwrap(),
                edit: Edit::Resolve(chosen.clone()),
                one_call: None,
            },
        ))
        .await
        .err()
        .unwrap()
        .downcast_ref::<ConversationError>(),
        Some(ConversationError::InvalidScope(_))
    ));
    assert_eq!(db.snapshot().await.unwrap(), joined);
    let txn = db.new_transaction_at(&joined).await.unwrap();
    assert!(matches!(
        intent::stage(&db, &txn, &id, conflict, select("flash")).await,
        Err(ConversationError::IdentityConflict(_))
    ));
    assert!(
        txn.get_local_data::<eidetica::crdt::Doc>(intent::STORE)
            .unwrap()
            .is_none()
    );
    // Choose exactly the mutable projection. The resolution must still write.
    let store = txn
        .get_store::<intent::IntentStore>(intent::STORE)
        .await
        .unwrap();
    let raw = store
        .0
        .get_string(crate::native_doc::field_key(&id.to_string()))
        .await
        .unwrap();
    let projection: intent::Value = serde_json::from_str(&raw).unwrap();
    drop((store, txn));
    assert!(
        intent::read_at(&db, &joined, &id)
            .await
            .unwrap()
            .alternatives()
            .values()
            .any(|v| v == &projection)
    );
    let (resolved, _, _) = Box::pin(Session::submit_pinned_fixture(
        session,
        first,
        message("user", "joined resolution"),
        AGENT.into(),
        TurnCancel::new(),
        intent::Submission::Edit {
            observed: ObservedChoice::read_at(&db, &joined, &id).await.unwrap(),
            edit: Edit::Resolve(projection.clone()),
            one_call: None,
        },
    ))
    .await
    .unwrap();
    let current = db.snapshot().await.unwrap();
    let heads = intent::read_at(&db, &current, &id).await.unwrap();
    assert_eq!(heads.alternatives(), &[(resolved, projection)].into());
    assert_eq!(
        agreed(&db, &current, &other.id()).await.alias.as_deref(),
        Some("other")
    );
    assert!(
        intent::read_at(&db, &joined, &id)
            .await
            .unwrap()
            .agreed()
            .is_err()
    );
}
