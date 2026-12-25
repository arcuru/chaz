use super::*;
use crate::{
    inference::{Composer, Draft},
    session::history::DefaultIntent,
};

fn one_answer(draft: &mut Draft<'_>) -> anyhow::Result<intent::Request> {
    draft.select_candidate(Some("t"))?;
    draft.cycle_reasoning();
    draft.cycle_reasoning();
    let request = draft.pending().context("missing composed request")?;
    Ok(intent::Request {
        mode: request.mode,
        alias: request.alias.map(str::to_owned),
        candidate: request.settings.candidate.map(str::to_owned),
        reasoning: request.settings.reasoning,
    })
}

#[tokio::test]
async fn pinned_fixture_composer_writes_only_the_submitted_one_answer_choice() -> anyhow::Result<()>
{
    let disk = tempfile::tempdir()?;
    let (shared, db, agent, x) = Box::pin(setup_fixture(&disk, Binding::OpenRouter, None)).await?;
    let other = super::agent(&shared, "other", OTHER).await;
    Session::fixture_join_agent(&session(&db).await, &other).await?;
    let id = agent.id();
    let initial = db.snapshot().await?;
    let default_edit = Box::pin(submit(
        &db,
        &initial,
        &id,
        Edit::Patch(Patch {
            by_alias: [(
                "flash".into(),
                SettingsPatch {
                    candidate: Some(Set("o".into())),
                    reasoning: Some(Set(Effort(ReasoningEffort::High))),
                },
            )]
            .into(),
            ..Default::default()
        }),
        true,
    ))
    .await;
    let before = db.snapshot().await?;
    let agent_before = agent.database().snapshot().await?;
    let history = Box::pin(Session::history_at(&db, &before)).await?;
    let observed = Box::pin(history.pinned_defaults(&agent))
        .await?
        .context("missing pinned defaults")?;
    let binding = &observed.binding;
    let profile = &observed.profile;
    let DefaultIntent::Agreed(defaults) = observed.intent else {
        anyhow::bail!("expected agreed defaults");
    };
    assert_eq!(binding.intent_heads, [default_edit.clone()].into());
    assert_eq!(observed.frontier, before);
    let view = defaults.intent();
    let mut composer = Composer::new(binding.clone(), Mode::Require);
    {
        let mut draft = composer.observe(binding, profile, &view)?;
        assert!(draft.pending().is_none());
        assert_eq!(draft.next_default().alias.id, "flash");
        assert_eq!(draft.next_default().candidate_preference, Some("o"));
        assert_eq!(
            draft.next_default().reasoning,
            Effort(ReasoningEffort::High)
        );
        draft.select_alias(Some("small"))?;
        draft.cycle_reasoning();
        assert_eq!(
            draft.pending().unwrap().settings.reasoning,
            Some(ProviderDefault)
        );
    }
    composer.clear();
    let expected = {
        let mut draft = composer.observe(binding, profile, &view)?;
        assert!(draft.pending().is_none());
        one_answer(&mut draft)?
    };
    assert_eq!(
        serde_json::to_value(&expected)?,
        json!({
            "mode": "require", "candidate": "t", "reasoning": {"effort": "none"}
        })
    );
    assert_eq!(db.snapshot().await?, before);
    assert_eq!(agent.database().snapshot().await?, agent_before);

    let session = session(&Box::pin(x.fixture_writer(&db)).await?).await;
    let stale = ObservedChoice {
        binding: observed.binding,
        frontier: observed.frontier,
    };
    // An intervening change and restoration produces the same value but a
    // different signed head. The draft must not be applied to the replacement.
    let changed = Box::pin(submit(&db, &before, &id, select("small"), true)).await;
    let replaced = Box::pin(submit(
        &db,
        &Snapshot::from([changed]),
        &id,
        Edit::Patch(Patch {
            alias: Some(Reset),
            ..Default::default()
        }),
        true,
    ))
    .await;
    let at = Snapshot::from([replaced.clone()]);
    assert_eq!(Box::pin(agreed(&db, &at, &id)).await, defaults);
    let error = Box::pin(Session::submit_pinned_fixture(
        session.clone(),
        agent.clone(),
        message("user", "stale answer"),
        AGENT.into(),
        TurnCancel::new(),
        intent::Submission::OneCall {
            observed: stale,
            request: expected.clone(),
        },
    ))
    .await
    .err()
    .context("stale one-call submission was accepted")?;
    assert!(matches!(
        error.downcast_ref::<ConversationError>(),
        Some(ConversationError::InvalidScope(_))
    ));
    // An accepted input or Started row would advance these native tips.
    assert_eq!(db.snapshot().await?, at);

    let history = Box::pin(Session::history_at(&db, &at)).await?;
    let fresh = Box::pin(history.pinned_defaults(&agent))
        .await?
        .context("missing replacement defaults")?;
    assert_eq!(fresh.binding.intent_heads, [replaced].into());
    let mut composer = Composer::new(fresh.binding.clone(), Mode::Require);
    let request = one_answer(&mut composer.observe(&fresh.binding, &fresh.profile, &view)?)?;
    assert_eq!(request, expected);
    let fresh = ObservedChoice {
        binding: fresh.binding,
        frontier: fresh.frontier,
    };
    // Another Agent's intent and a new message extend the frontier but do
    // not invalidate the re-composed draft for this Agent.
    let intervening = Box::pin(submit(&db, &at, &other.id(), select("small"), true)).await;
    assert_eq!(db.snapshot().await?, Snapshot::from([intervening]));
    let mut stub = Stub::default();
    for (i, (text, request)) in [("one answer", Some(request)), ("ordinary", None)]
        .into_iter()
        .enumerate()
    {
        let before = db.snapshot().await?;
        let (input, attempt, recorder) = Box::pin(Session::submit_pinned_fixture(
            session.clone(),
            agent.clone(),
            message("user", text),
            AGENT.into(),
            TurnCancel::new(),
            match request.clone() {
                Some(request) => intent::Submission::OneCall {
                    observed: fresh.clone(),
                    request,
                },
                None => intent::Submission::Ordinary,
            },
        ))
        .await?;
        let accepted = db.snapshot().await?;
        assert_eq!(accepted, Snapshot::from([input.clone()]));
        let raw = db.get_entry(&input).await?;
        assert_eq!(Snapshot::from(raw.parents()?), before);
        assert!(!raw.in_subtree(intent::STORE));
        let history = Box::pin(Session::history_at(&db, &accepted)).await?;
        let key = recorder.call_id(0);
        let (_, inherited, accepted_request) =
            Box::pin(history.accepted_selection(&input, &agent, &key)).await?;
        assert_eq!(accepted_request, request);
        assert_eq!(inherited, defaults);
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
        assert_eq!(stub.requests.len(), i + 1);
        let wire = &stub.requests[i];
        let (model, effort) = if i == 0 { (T, "none") } else { (O, "high") };
        assert_eq!(wire["model"], model);
        assert_eq!(wire["reasoning"], json!({"effort": effort}));
        assert!(wire.get("reasoning_effort").is_none());
        assert_eq!(last_user_text(wire), text);
        let history = Box::pin(Session::history(&db)).await?;
        let call = history
            .recorded_call(&key, &attempt.attempt_id)
            .await?
            .context("missing signed call")?;
        assert_eq!(call.requested_model, model);
        assert_eq!(
            call.effective_nonsecret_settings.get("reasoning"),
            Some(&json!({"object": effort}))
        );
        assert_eq!(
            call.effective_nonsecret_settings.get("candidate_id"),
            Some(&json!(if i == 0 { "t" } else { "o" }))
        );
        let mut guard = session.lock().await;
        Box::pin(recorder.complete(
            &mut guard,
            Some(message(AGENT, &format!("reply {}", i + 1))),
            None,
        ))
        .await?;
    }
    assert_eq!(agent.database().snapshot().await?, agent_before);
    assert_eq!(
        Box::pin(agreed(&db, &db.snapshot().await?, &id)).await,
        defaults
    );
    Ok(())
}

fn last_user_text(wire: &Value) -> &str {
    let content = &wire["messages"].as_array().unwrap().last().unwrap()["content"];
    // OpenRouter's cache anchor can turn the latest user message into a part.
    content
        .as_str()
        .unwrap_or_else(|| content[0]["text"].as_str().unwrap())
}
