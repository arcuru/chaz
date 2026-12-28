use super::*;

const O_BUDGET: usize = 196_000;
const T_BUDGET: usize = 124_000;

#[derive(Clone, Copy, Debug)]
enum Case {
    Responded,
    Uncertain,
    RefuseReceipt,
    Unauthorized,
    RevokeAfterReceipt,
    RequireO,
    OverBudget,
    RejectedAgain,
}

#[tokio::test]
async fn pinned_fixture_chat_retry_reopens_both_transports_and_one_accounting_row()
-> anyhow::Result<()> {
    Box::pin(exercise_retry(Case::Responded)).await
}

#[tokio::test]
async fn pinned_fixture_chat_retry_stops_without_a_durable_rejection() -> anyhow::Result<()> {
    for case in [Case::Uncertain, Case::RefuseReceipt] {
        Box::pin(exercise_retry(case)).await?;
    }
    Ok(())
}

#[tokio::test]
async fn pinned_fixture_chat_retry_reopens_rejection_without_a_success() -> anyhow::Result<()> {
    for case in [
        Case::Unauthorized,
        Case::RevokeAfterReceipt,
        Case::RequireO,
        Case::OverBudget,
        Case::RejectedAgain,
    ] {
        Box::pin(exercise_retry(case)).await?;
    }
    Ok(())
}

async fn exercise_retry(case: Case) -> anyhow::Result<()> {
    let disk = tempfile::tempdir()?;
    let problem = matches!(case, Case::OverBudget).then_some("retry-budget");
    let (shared, db, agent, x) =
        Box::pin(setup_fixture(&disk, Binding::OpenRouter, problem)).await?;
    let writer = Box::pin(x.fixture_writer(&db)).await?;
    let live = session(&writer).await;
    let question = "first";
    let mut request = require_o();
    let explicit_effort = !matches!(case, Case::RequireO);
    if explicit_effort {
        request.candidate = None;
        request.reasoning = Some(Effort(ReasoningEffort::High));
    }
    let (input, attempt, recorder) = Box::pin(Session::submit_pinned_fixture(
        live.clone(),
        agent.clone(),
        message("user", question),
        AGENT.into(),
        TurnCancel::new(),
        intent::Submission::OneCall {
            observed: Box::pin(observe_choice(&db, &agent)).await?,
            request: request.clone(),
        },
    ))
    .await?;
    let accepted = Snapshot::from([input.clone()]);
    assert_eq!(db.snapshot().await?, accepted);
    let key = recorder.call_id(0);
    let attempt = attempt.attempt_id;
    let executor = x.executor().clone();
    let signer = SigKey::from_pubkey(&executor);
    let root = db.root_id().clone();
    let agent_id = agent.id();
    let mut stub = Stub {
        first: Some(match case {
            Case::Responded => First::RepinAfterReceipt,
            Case::Uncertain => First::Uncertain,
            Case::RefuseReceipt => First::RefuseReceipt,
            Case::RevokeAfterReceipt => First::RevokeAfterReceipt(&agent, x.executor()),
            Case::RejectedAgain => First::RejectedAgain,
            _ => First::Rejected,
        }),
        ..Default::default()
    };
    let admission = if matches!(case, Case::Unauthorized) {
        Admission::Single
    } else {
        Admission::AllowChatFallback
    };
    let run = Box::pin(execute(
        &shared, &agent, &x, &input, &recorder, &mut stub, admission,
    ))
    .await;
    let settled = db.snapshot().await?;
    let succeeded = matches!(case, Case::Responded);
    let expected_slots = if succeeded {
        let slots = run?;
        let mut guard = live.lock().await;
        // An edited publication is still associated with the native retry.
        Box::pin(recorder.complete(&mut guard, Some(message(AGENT, "edited reply")), None)).await?;
        Some(slots)
    } else {
        let err = run.unwrap_err();
        let reason = match case {
            Case::Uncertain => "uncertain transport effect",
            Case::RefuseReceipt => "injected rejection commit refusal",
            Case::Unauthorized | Case::RejectedAgain => "no further transport authorized",
            Case::RevokeAfterReceipt | Case::RequireO => "no permitted route",
            Case::OverBudget => "1-token budget",
            Case::Responded => unreachable!(),
        };
        assert!(format!("{err:#}").contains(reason), "{case:?}: {err:#}");
        None
    };
    let expected_sends = if succeeded || matches!(case, Case::RejectedAgain) {
        2
    } else {
        1
    };
    assert!(recorder.begin_turn(false).is_err());
    assert!(recorder.begin_turn(true).is_err());
    let answer_cut = db.snapshot().await?;
    let other_id = if succeeded {
        let mut account = shared.login_account("test", "test-password").await?;
        let (other, _) = create_agent_db(
            &mut account,
            AGENT,
            &agent.read_config().await?,
            &AgentMeta::default(),
        )
        .await?;
        Box::pin(Session::fixture_join_agent(&live, &other)).await?;
        Some(other.id())
    } else {
        None
    };
    let requests = stub.requests;
    drop((recorder, live, writer, x, agent, db, shared));

    let shared = reopen(&disk).await;
    let account = shared.login_account("test", "test-password").await?;
    let db = account.open_database(&root).await?;
    let agent = AgentDb::from_database(account.open_database(&agent_id).await?);
    let history = Session::history(&db).await?;
    let live_cut = db.snapshot().await?;
    let reader = &account;
    let projected = Box::pin(
        history.pinned_client_snapshot_with(Some(&agent_id.to_string()), |id| async move {
            Ok(AgentDb::from_database(reader.open_database(&id).await?))
        }),
    )
    .await?;
    if matches!(case, Case::RevokeAfterReceipt) {
        assert!(
            !agent
                .database()
                .get_settings()
                .await?
                .get_auth_key(&executor)
                .await?
                .is_active()
        );
    }
    assert_eq!(requests.len(), expected_sends, "{case:?}");
    assert_eq!(requests[0]["model"], O);
    if let Some(wire) = requests.get(1) {
        assert_eq!(wire["model"], T);
        assert_eq!(wire["reasoning"], json!({"effort":"high"}));
        assert_eq!(wire["messages"], requests[0]["messages"]);
    }
    let rows = history.display_rows().await?;
    assert_eq!(rows.len(), if succeeded { 2 } else { 1 });
    assert_eq!(rows[0].sender, "user");
    assert_eq!(rows[0].content, question);
    let accounting = history.conversation_accounting().await?;
    let first = history.recorded_transport(&key, &attempt, 0).await?;
    let second = history.recorded_transport(&key, &attempt, 1).await?;
    let rejection = history.transport_observation(&key, &attempt, 0).await?;
    if !succeeded {
        assert!(projected.published_send.is_none(), "{case:?}");
        assert!(accounting.is_empty(), "{case:?}");
        assert_eq!(
            second.is_some(),
            matches!(case, Case::RejectedAgain),
            "{case:?}"
        );
        assert_eq!(history.snapshot(), &settled);
    }
    if matches!(case, Case::Uncertain | Case::RefuseReceipt) {
        assert!(first.is_none(), "{case:?}");
        assert!(rejection.is_none(), "{case:?}");
        assert_eq!(history.snapshot(), &accepted);
        assert!(history.recorded_call(&key, &attempt).await?.is_none());
        return Ok(());
    }

    let first = first.with_context(|| format!("missing durable first transport for {case:?}"))?;
    let rejection = rejection.with_context(|| format!("missing durable rejection for {case:?}"))?;
    let slots = [
        CallMessageBinding::PinnedInstructions,
        CallMessageBinding::Representation(rows[0].representation_id.clone().unwrap()),
    ];
    assert_eq!(first.messages, slots);
    assert_eq!(first.observed.frontier, accepted);
    assert_controls(first, &requests[0], false, explicit_effort);
    assert_eq!(rejection.requested_model, O);
    assert_eq!(rejection.request_budget_tokens, Some(O_BUDGET));
    assert!((1..=O_BUDGET as u64).contains(&rejection.input_tokens));
    assert!(rejection.output_tokens.is_none());
    assert!(rejection.metadata.is_none());
    assert!(!rejection.responded);
    if matches!(case, Case::OverBudget) {
        assert!(rejection.input_tokens > 1);
    }

    let [tip] = settled.tips() else {
        anyhow::bail!("expected one pre-completion tip for {case:?}");
    };
    let raw_tip = db.get_entry(tip).await?;
    assert_eq!(raw_tip.auth().key, signer);
    let retry_cut = if second.is_some() {
        Snapshot::from(raw_tip.parents()?)
    } else {
        settled.clone()
    };
    let receipt_cut = if succeeded {
        assert_ne!(
            history.accepted_agent_pin(&input).await?,
            history.agent_pin(&agent_id).await?
        );
        Snapshot::from(db.get_entry(&retry_cut.tips()[0]).await?.parents()?)
    } else {
        retry_cut.clone()
    };
    let [receipt] = receipt_cut.tips() else {
        anyhow::bail!("expected one rejection receipt tip for {case:?}");
    };
    let raw = db.get_entry(receipt).await?;
    assert_eq!(raw.auth().key, signer);
    assert_eq!(Snapshot::from(raw.parents()?), accepted);
    assert_eq!(history.recorded_call_entry(receipt).await?, Some(first));
    result_settings::assert_delta(&raw, 8);
    assert_eq!(first.call, key);
    assert_eq!(first.attempt, attempt);
    if second.is_none() {
        assert_eq!(history.recorded_call(&key, &attempt).await?, Some(first));
        return Ok(());
    }

    let second = second.context("missing durable retry transport")?;
    assert_eq!(second.observed.frontier, retry_cut);
    assert_eq!(history.recorded_call_entry(tip).await?, Some(second));
    assert!(history.recorded_call(&key, &attempt).await.is_err());
    assert_ne!(second.observed.frontier, first.observed.frontier);
    assert_eq!(second.messages, slots);
    assert_sent_input(Binding::OpenRouter, &requests[0], 0);
    assert_controls(second, &requests[1], true, true);
    result_settings::assert_delta(&raw_tip, 4);
    assert_eq!(second.call, key);
    assert_eq!(second.attempt, attempt);
    let retry = history
        .transport_observation(&key, &attempt, 1)
        .await?
        .context("missing retry observation")?;
    assert_eq!(retry.request_budget_tokens, Some(T_BUDGET));
    assert_eq!(retry.responded, succeeded);
    assert_eq!(retry.requested_model, T);
    if !succeeded {
        assert!(retry.output_tokens.is_none());
        return Ok(());
    }
    assert_eq!(expected_slots.as_deref(), Some(slots.as_slice()));
    let publication = db.get_entry(&answer_cut.tips()[0]).await?;
    let fact =
        serde_json::from_value(observation(&publication)?["completion"]["response"].clone())?;
    assert_eq!(
        history.response_transport(&fact).await?,
        Some((&key, attempt.as_str(), 1))
    );
    let earlier = Session::history_at(&db, &receipt_cut).await?;
    assert!(earlier.response_transport(&fact).await?.is_none());
    assert_eq!(earlier.recorded_call_entry(receipt).await?, Some(first));
    assert_eq!(rows[1].sender, AGENT);
    assert_eq!(rows[1].content, "edited reply");
    assert_eq!(projected.rows, rows);
    let sent = projected
        .published_send
        .context("expected the published answering transport")?;
    assert_eq!(sent.answer, rows[1].representation_id.clone().unwrap());
    assert_eq!(sent.agent, agent_id);
    assert_eq!(
        &sent.accepted_pin,
        history.accepted_agent_pin(&input).await?.unwrap().0
    );
    assert_ne!(sent.accepted_pin, projected.defaults.binding.pin);
    let profile = projected.defaults.profile;
    assert_eq!(
        profile.alias("flash").unwrap().default_reasoning,
        Effort(ReasoningEffort::None)
    );
    assert_eq!(profile.candidate("t").unwrap().wire_model, "revised-t");
    assert_eq!(sent.call, key);
    assert_eq!(sent.one_call, Some(request));
    assert_eq!(sent.attempt, attempt);
    assert_eq!(sent.ordinal, 1);
    assert_eq!(sent.candidate, "t");
    assert_eq!(sent.requested_model, requests[1]["model"]);
    assert_eq!(
        sent.reasoning,
        Some(ReasoningControl::Object(ReasoningEffort::High))
    );
    assert_eq!(sent.provider_model.as_deref(), Some("served-model"));

    let other = AgentDb::from_database(account.open_database(&other_id.unwrap()).await?);
    let foreign = Box::pin(history.pinned_client_snapshot(&other))
        .await?
        .unwrap();
    assert_eq!(
        foreign.rows, projected.rows,
        "the foreign answer is still displayed"
    );
    assert!(
        foreign.published_send.is_none(),
        "same names/settings do not establish authorship"
    );
    assert_eq!(db.snapshot().await?, live_cut, "the read does not write");
    let [evidence] = accounting.as_slice() else {
        anyhow::bail!("expected only the responding transport in accounting");
    };
    assert_eq!(evidence.invocation, attempt);
    assert_eq!(evidence.call.timestamp, retry.timestamp);
    assert_eq!(evidence.branch.as_deref(), Some(key.branch.as_str()));
    assert!(evidence.local_estimate);
    assert!(evidence.call.responded);
    assert_eq!(evidence.call.requested_model, T);
    assert_eq!(evidence.call.request_budget_tokens, Some(T_BUDGET));
    assert_eq!(evidence.call.input_tokens, rejection.input_tokens);
    assert_eq!(
        evidence.call.output_tokens,
        Some(crate::context::estimate_tokens("reply 2") as u64)
    );
    assert_eq!(
        evidence.call.metadata.as_ref().unwrap().model,
        "served-model"
    );
    Ok(())
}

pub(super) fn assert_controls(
    call: &CallInput,
    wire: &Value,
    switched: bool,
    explicit_effort: bool,
) {
    let (candidate, model, window, ceiling) = if switched {
        ("t", T, 128_000, 128_000)
    } else {
        ("o", O, 1_000_000, 200_000)
    };
    assert_eq!(call.api, "chat-completions");
    assert_eq!(call.requested_model, model);
    assert_eq!(wire["model"], model);
    assert_eq!(wire["max_tokens"], 4000);
    assert!(wire.get("max_completion_tokens").is_none());
    assert!(wire.get("reasoning_effort").is_none());
    assert_eq!(
        wire.get("reasoning").cloned(),
        explicit_effort.then(|| json!({"effort":"high"}))
    );
    assert_eq!(
        json!(call.effective_nonsecret_settings),
        json!({
            "candidate_id": candidate, "reasoning": explicit_effort.then(|| json!({"object":"high"})),
            "output": {"max_tokens":4000}, "window":window,
            "context_ceiling":ceiling, "output_reserve":4000,
            "cache":{"anchors":["latest_user"],"ttl":"five_minutes"}
        })
    );
}
