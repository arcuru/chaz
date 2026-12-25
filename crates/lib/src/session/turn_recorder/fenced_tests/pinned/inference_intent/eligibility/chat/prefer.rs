use super::*;

#[tokio::test]
async fn pinned_chat_prefer_fallback_sends_only_authorized_inheritance() -> anyhow::Result<()> {
    Box::pin(exercise(Binding::TopLevel)).await
}

#[tokio::test]
async fn pinned_responses_prefer_fallback_sends_only_authorized_inheritance() -> anyhow::Result<()>
{
    Box::pin(exercise(Binding::Responses)).await
}

async fn exercise(binding: Binding) -> anyhow::Result<()> {
    for (mode, inherited_authorized) in [
        (Mode::Prefer, true),
        (Mode::Require, true),
        (Mode::Prefer, false),
    ] {
        Box::pin(exercise_case(binding, mode, inherited_authorized)).await?;
    }
    Ok(())
}

async fn exercise_case(
    binding: Binding,
    mode: Mode,
    inherited_authorized: bool,
) -> anyhow::Result<()> {
    let disk = tempfile::tempdir()?;
    let scenario = if inherited_authorized {
        "prefer-t-only"
    } else {
        "prefer-neither"
    };
    let (shared, db, agent, local) =
        Box::pin(setup_fixture(&disk, binding, Some(scenario))).await?;
    let writer = session(&Box::pin(local.fixture_writer(&db)).await?).await;
    let original = Box::pin(observe_choice(&db, &agent)).await?;
    let agent_cut = agent.database().snapshot().await?;
    let (api, model, output_field, output_limit) = match binding {
        Binding::TopLevel => (
            ModelApi::ChatCompletions,
            "synthetic-chat-t",
            "max_completion_tokens",
            2048,
        ),
        Binding::Responses => (ModelApi::Responses, RESPONSES_T, "max_output_tokens", 1024),
        Binding::OpenRouter => unreachable!(),
    };
    let mut stub = Stub::default();
    let mut published = Vec::new();
    let succeeds = mode == Mode::Prefer && inherited_authorized;
    for sequence in 0..if succeeds { 2 } else { 1 } {
        let request = if sequence == 0 {
            intent::Submission::OneCall {
                observed: original.clone(),
                request: AnswerRequest {
                    mode,
                    alias: Some("flash".into()),
                    candidate: Some("o".into()),
                    reasoning: Some(Effort(ReasoningEffort::High)),
                },
            }
        } else {
            intent::Submission::Ordinary
        };
        let (input, attempt, recorder) = Box::pin(Session::submit_pinned_fixture(
            writer.clone(),
            agent.clone(),
            message("user", "answer this"),
            AGENT.into(),
            TurnCancel::new(),
            request,
        ))
        .await?;
        let raw_input = db.get_entry(&input).await?;
        assert!(!raw_input.in_subtree(intent::STORE));
        let accepted_cut = db.snapshot().await?;
        let executor = Box::pin(recording::Executor::begin(
            &shared, &agent, &local, &input, &recorder,
        ))
        .await?;
        let result = Box::pin(executor.execute(
            Default::default(),
            |_| Ok(()),
            async || Ok(()),
            async |sent_api, wire| {
                assert_eq!(sent_api, api);
                stub.send(sent_api, wire).await
            },
        ))
        .await;
        if !succeeds {
            let Err(error) = result else {
                panic!("ineligible call succeeded")
            };
            assert_eq!(error.downcast::<Refusal>()?, Refusal::NoEligibleRoute);
            assert!(stub.requests.is_empty());
            assert_eq!(db.snapshot().await?, accepted_cut);
            let history = Box::pin(Session::history(&db)).await?;
            let snapshot = Box::pin(history.pinned_client_snapshot(&agent))
                .await?
                .context("missing snapshot")?;
            assert!(snapshot.published_send.is_none());
            assert!(history.conversation_accounting().await?.is_empty());
            assert!(
                history
                    .recorded_call(&recorder.call_id(0), &attempt.attempt_id)
                    .await?
                    .is_none()
            );
            assert_eq!(snapshot.defaults.binding, original.binding);
            assert_eq!(agent.database().snapshot().await?, agent_cut);
            return Ok(());
        }
        let recorded = result?.context("unexpected transport rejection")?;
        assert_eq!(stub.requests.len(), sequence + 1);
        let wire = &stub.requests[sequence];
        assert_eq!(wire["model"], model);
        assert_eq!(wire[output_field], output_limit);
        assert!(wire.get("reasoning_effort").is_none());
        assert!(wire["reasoning"].get("effort").is_none());
        assert!(wire.get("fallback").is_none());
        let used = recorded.selection;
        assert_eq!(used.alias, "small");
        assert_eq!(used.candidate.id, "t");
        assert_eq!(used.candidate.api, api);
        assert_eq!(used.candidate.wire_model, model);
        assert_eq!(used.reasoning, None);
        assert_eq!(
            used.fallback,
            (sequence == 0).then_some(Refusal::NoEligibleRoute)
        );
        assert_eq!(agent.database().snapshot().await?, agent_cut);

        let result_entry = db.snapshot().await?.tips()[0].clone();
        assert_eq!(db.get_entry(&result_entry).await?.parents()?, [input]);
        let mut guard = writer.lock().await;
        Box::pin(recorder.complete(
            &mut guard,
            Some(message(AGENT, &format!("reply {}", sequence + 1))),
            None,
        ))
        .await?;
        published.push((
            db.snapshot().await?,
            recorder.call_id(0),
            attempt.attempt_id,
        ));
    }

    let root = db.root_id().clone();
    let agent_id = agent.id();
    drop((writer, local, agent, db, shared));
    let shared = reopen(&disk).await;
    let user = shared.login_account("test", "test-password").await?;
    let db = user.open_database(&root).await?;
    let agent = AgentDb::from_database(user.open_database(&agent_id).await?);
    assert_eq!(agent.database().snapshot().await?, agent_cut);
    for (i, (cut, key, attempt)) in published.into_iter().enumerate() {
        let history = Box::pin(Session::history_at(&db, &cut)).await?;
        let snapshot = Box::pin(history.pinned_client_snapshot(&agent))
            .await?
            .context("missing snapshot")?;
        assert_eq!(snapshot.defaults.binding, original.binding);
        let sent = snapshot
            .published_send
            .context("missing published result")?;
        assert_eq!(sent.call, key);
        assert_eq!(sent.attempt, attempt);
        assert_eq!(sent.ordinal, 0);
        assert_eq!(sent.candidate, "t");
        assert_eq!(sent.requested_model, model);
        assert_eq!(sent.reasoning, None);
        assert_eq!(sent.provider_model.as_deref(), Some("served-model"));
        let call = history
            .recorded_call(&key, &attempt)
            .await?
            .context("missing recorded call")?;
        assert_eq!(call.requested_model, model);
        let accounting = history.conversation_accounting().await?;
        assert_eq!(accounting.len(), i + 1);
        let measured = accounting
            .iter()
            .find(|e| e.invocation == attempt)
            .context("missing accounting")?;
        assert!(measured.local_estimate && measured.call.responded);
        assert_eq!(measured.call.requested_model, model);
        assert_eq!(
            measured.call.request_budget_tokens,
            Some(128_000 - output_limit)
        );
    }
    Ok(())
}
