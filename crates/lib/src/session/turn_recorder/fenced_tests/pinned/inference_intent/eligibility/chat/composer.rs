use super::*;
use crate::inference::{Composer, ComposerBinding};

#[tokio::test]
async fn pinned_fixture_composer_writes_only_the_submitted_one_answer_choice() -> anyhow::Result<()>
{
    let disk = tempfile::tempdir()?;
    let (shared, db, agent, x) = Box::pin(setup_fixture(&disk, Binding::OpenRouter, None)).await?;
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
    let (pin, reference) = Box::pin(history.agent_pin(&id))
        .await?
        .context("missing fixture pin")?;
    let cfg = agent.read_config_ref(reference).await?;
    let profile = cfg.inference.as_ref().context("missing fixture profile")?;
    let heads = Box::pin(intent::read_at(&db, &before, &id)).await?;
    let binding = ComposerBinding {
        session: db.root_id().clone(),
        agent: id.clone(),
        pin: pin.clone(),
        intent_heads: heads.alternatives().keys().cloned().collect(),
    };
    assert_eq!(binding.intent_heads, [default_edit].into());
    let defaults = heads.agreed()?;
    let view = defaults.intent();
    let mut composer = Composer::new(binding.clone(), Mode::Require);
    {
        let mut draft = composer.observe(&binding, profile, &view)?;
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
        let mut draft = composer.observe(&binding, profile, &view)?;
        assert!(draft.pending().is_none());
        draft.select_candidate(Some("t"))?;
        draft.cycle_reasoning();
        draft.cycle_reasoning();
        let request = draft.pending().context("missing composed request")?;
        intent::Request {
            mode: request.mode,
            alias: request.alias.map(str::to_owned),
            candidate: request.settings.candidate.map(str::to_owned),
            reasoning: request.settings.reasoning,
        }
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
    let mut stub = Stub::default();
    for (i, (text, request)) in [("one answer", Some(expected)), ("ordinary", None)]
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
            intent::Submission {
                edit: None,
                one_call: request.clone(),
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
        composer.clear();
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
