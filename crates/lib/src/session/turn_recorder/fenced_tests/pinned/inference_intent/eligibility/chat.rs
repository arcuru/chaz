//! One text-only, all-or-refuse pack per accepted input. The only transport
//! consumes the real Chat serializer's JSON in memory; no HTTP client exists.
use super::*;
use crate::{
    cache::{CacheAnchor, CacheOptions},
    extension::projection::{self, ContextSource, ProjectedRequest},
    runtime::{CallPreparation, LLMResponse, ResponseMetadata, RuntimeRecord, RuntimeRecorder},
    session::{
        conversation::{
            pins,
            settings::{Output, Settings},
            staging::stage_settings_descriptor,
        },
        executor_enrollment::custody::tests::enrolled_models,
    },
};
use anyhow::{Context, ensure};
use eidetica::auth::SigKey;

const O: &str = "anthropic/o";
const T: &str = "anthropic/t";

#[derive(Default)]
struct Stub(Vec<Value>);

impl Stub {
    async fn send(&mut self, wire: Value) -> LLMResponse {
        self.0.push(wire);
        tokio::task::yield_now().await;
        LLMResponse::Text {
            content: format!("reply {}", self.0.len()),
            provider_extra: Default::default(),
            metadata: Some(ResponseMetadata {
                model: "served-model".into(),
                ..Default::default()
            }),
        }
    }
}

// Fail closed on any difference between the serialized controls and the
// accepted resolution. In particular a missing field is not a JSON null.
fn applied(resolved: &Resolved<'_>, cache: CacheOptions, wire: &Value) -> anyhow::Result<Settings> {
    let candidate = resolved.candidate;
    let model = wire["model"].as_str().context("missing model")?;
    let limit: u32 = serde_json::from_value(wire["max_tokens"].clone())?;
    let reasoning = wire
        .get("reasoning")
        .map(|r| -> anyhow::Result<_> {
            ensure!(
                r.as_object().is_some_and(|o| o.len() == 1),
                "wrong reasoning object"
            );
            Ok(ReasoningControl::Object(serde_json::from_value(
                r["effort"].clone(),
            )?))
        })
        .transpose()?;
    ensure!(
        model == candidate.wire_model
            && limit as usize == resolved.output_reserve
            && reasoning == resolved.reasoning
            && wire.get("reasoning_effort").is_none()
            && wire.get("max_completion_tokens").is_none(),
        "Chat request differs from resolution"
    );
    Ok(Settings {
        candidate_id: candidate.id.clone(),
        requested_model: model.into(),
        reasoning,
        output: Some(Output::MaxTokens(limit)),
        window: candidate.context_window,
        context_ceiling: resolved.context_ceiling,
        output_reserve: resolved.output_reserve,
        cache,
    })
}

async fn execute(
    shared: &Instance,
    agent: &AgentDb,
    local: &Installation,
    input: &ID,
    recorder: &TurnRecorder,
    stub: &mut Stub,
) -> anyhow::Result<Vec<CallMessageBinding>> {
    recorder.begin_turn(false).map_err(anyhow::Error::msg)?;
    let db = recorder.session.lock().await.database().clone();
    ensure!(
        db.auth_identity() == Some(&SigKey::from_pubkey(local.executor())),
        "wrong executor"
    );
    let fresh = recorder
        .fresh_call_context(&[], &[])
        .await
        .map_err(anyhow::Error::msg)?
        .context("no pinned execution")?;
    let history = Session::history(&db).await?;
    let (config, defaults, request) =
        Box::pin(history.accepted_selection(input, agent, &recorder.call_id(0))).await?;
    let selection = Selection {
        intent: &defaults.intent(),
        request: request.as_ref().map(intent::Request::borrowed),
        worker_or_preset: None,
        needs_tools: false,
        modalities: &[],
        required_input: None,
        requested_output: 4000,
        fallback_context: 8192,
    };
    let id = agent.id();
    let resolved = Box::pin(observe(shared, &db, &id, local, &config, &selection)).await?;
    let budget = Some(resolved.input_budget());
    let pack = ProjectedRequest {
        cache: CacheOptions {
            anchors: vec![CacheAnchor::LatestUser],
            ..Default::default()
        },
        messages: fresh.messages,
        tools: vec![],
    };
    projection::check_budget(&pack, budget)?;
    let slots = fresh
        .sources
        .iter()
        .map(|source| match source {
            ContextSource::Instructions => Ok(CallMessageBinding::PinnedInstructions),
            ContextSource::ConversationRepresentation { id } => {
                Ok(CallMessageBinding::Representation(id.clone()))
            }
            _ => anyhow::bail!("not a signed Chat slot"),
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let route = route(resolved.candidate)?;
    let wire =
        crate::openai::pinned_chat_fixture(&resolved, route.base, &pack.messages, &pack.cache)
            .await?;
    let used = applied(&resolved, pack.cache.clone(), &wire)?;
    let mut observation = usage::CallObservation {
        model_sequence: 0,
        timestamp: Utc::now(),
        requested_model: used.requested_model.clone(),
        request_budget_tokens: budget,
        input_tokens: crate::context::estimate_request_tokens(&pack.messages, &[]) as u64,
        output_tokens: None,
        prices: None,
        metadata: None,
        responded: false,
    };
    let check = || local.check(&UNLOCK, shared, &id, db.root_id(), &route);
    Box::pin(check()).await?;
    recorder.bind_chat_fixture(used).await?;
    recorder
        .prepare_call(CallPreparation {
            observation: observation.clone(),
            messages: &pack.messages,
            baseline: &pack.messages,
            sources: Some(&fresh.sources),
            tools: &[],
            cache: &pack.cache,
            max_retries: 0,
            api: Some(resolved.candidate.api),
        })
        .await
        .map_err(anyhow::Error::msg)?;
    let reply = stub.send(wire).await;
    Box::pin(check()).await?;
    observation.response(&reply);
    recorder
        .observe_call(observation)
        .await
        .map_err(anyhow::Error::msg)?;
    let LLMResponse::Text {
        content,
        provider_extra,
        metadata,
    } = reply
    else {
        anyhow::bail!("unexpected tools")
    };
    recorder
        .record(RuntimeRecord::ModelResponse {
            model_sequence: 0,
            content: Some(content),
            tool_calls: vec![],
            provider_extra,
            metadata,
            terminal: true,
        })
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(slots)
}

#[tokio::test]
async fn pinned_fixture_chat_reopens_sent_controls_and_slots() -> anyhow::Result<()> {
    Box::pin(exercise_chat(None)).await
}

#[tokio::test]
async fn pinned_fixture_chat_refuses_wrong_binding_controls_and_budget() -> anyhow::Result<()> {
    for problem in ["model", "dialect", "descriptor", "budget"] {
        Box::pin(exercise_chat(Some(problem))).await?;
    }
    Ok(())
}

async fn exercise_chat(problem: Option<&str>) -> anyhow::Result<()> {
    let disk = tempfile::tempdir()?;
    let (shared, db) = sqlite_fixture_db(&disk).await;
    let mut user = shared.login_account("test", "test-password").await?;
    let mut profile = json!(profile(O));
    profile["aliases"][0]["default_reasoning"] = json!("provider_default");
    for candidate in profile["candidates"].as_array_mut().unwrap() {
        candidate["backend_id"] = json!("openrouter");
        candidate["reasoning_dialect"] = json!("object");
    }
    profile["candidates"][1]["wire_model"] = json!(T);
    if problem == Some("dialect") {
        profile["candidates"][0]["reasoning_dialect"] = json!("top_level");
        profile["aliases"][0]["default_reasoning"] = json!({"effort":"high"});
    }
    let cfg = AgentDbConfig {
        inference: Some(serde_json::from_value(profile)?),
        max_context_tokens: Some(if problem == Some("budget") {
            4001
        } else {
            200_000
        }),
        ..config(A)
    };
    let (agent, member) = create_agent_db(&mut user, AGENT, &cfg, &AgentMeta::default()).await?;
    drop(user);
    let (_, reference) = agent
        .read_config_bound(&agent.database().snapshot().await?)
        .await?;
    let at = db.snapshot().await?;
    let txn = db.new_transaction_at(&at).await?;
    if problem == Some("descriptor") {
        crate::session::conversation::staging::stage_pinned_descriptor(&txn, &db, &at).await?;
    } else {
        stage_settings_descriptor(&txn, &db, &at).await?;
    }
    pins::stage(&txn, reference, false).await?;
    txn.commit().await?;
    attach(&db, &agent.id(), &member).await?;
    let models: &[&str] = if problem == Some("model") {
        &[T]
    } else {
        &[O, T]
    };
    let x = Box::pin(enrolled_models(
        &disk.path().join("x"),
        agent.database(),
        &db,
        "openrouter",
        models,
    ))
    .await?;
    let session = session(&Box::pin(x.fixture_writer(&db)).await?).await;
    let mut stub = Stub::default();
    let mut results = Vec::new();
    for (i, question) in ["first", "second", "third"].into_iter().enumerate() {
        let submission = intent::Submission {
            edit: (i == 1).then_some((
                db.snapshot().await?,
                Edit::Patch(Patch {
                    by_alias: [(
                        "flash".into(),
                        SettingsPatch {
                            candidate: Some(Set("t".into())),
                            reasoning: Some(Set(Effort(ReasoningEffort::None))),
                        },
                    )]
                    .into(),
                    ..Default::default()
                }),
            )),
            one_call: (i == 0).then_some(intent::Request {
                mode: Mode::Require,
                alias: None,
                candidate: Some("o".into()),
                reasoning: None,
            }),
        };
        let (input, attempt, recorder) = Box::pin(Session::submit_pinned_fixture(
            session.clone(),
            agent.clone(),
            message("user", question),
            AGENT.into(),
            TurnCancel::new(),
            submission,
        ))
        .await?;
        assert_eq!(
            db.get_entry(&input).await?.in_subtree(intent::STORE),
            i == 1
        );
        let before = db.snapshot().await?;
        let run = Box::pin(execute(&shared, &agent, &x, &input, &recorder, &mut stub)).await;
        if let Some(problem) = problem {
            let err = run.unwrap_err();
            let reason = match problem {
                "model" => "no permitted route",
                "dialect" => "unsupported pinned Chat",
                "descriptor" => "wrong Chat settings descriptor",
                _ => "budget",
            };
            assert!(err.to_string().contains(reason), "{err:#}");
            assert!(stub.0.is_empty());
            assert_eq!(db.snapshot().await?, before);
            return Ok(());
        }
        let slots = run?;
        let result = db.snapshot().await?.tips()[0].clone();
        assert_eq!(
            Snapshot::from(db.get_entry(&result).await?.parents()?),
            before
        );
        results.push((result, recorder.call_id(0), attempt.attempt_id, slots));
        let mut guard = session.lock().await;
        Box::pin(recorder.complete(
            &mut guard,
            Some(message(AGENT, &format!("reply {}", i + 1))),
            None,
        ))
        .await?;
    }
    let signer = SigKey::from_pubkey(x.executor());
    let root = db.root_id().clone();
    drop((session, x, agent, db, shared));
    let shared = reopen(&disk).await;
    let user = shared.login_account("test", "test-password").await?;
    let db = user.open_database(&root).await?;
    let accounting = Session::history(&db)
        .await?
        .conversation_accounting()
        .await?;
    assert_eq!(accounting.len(), 3);
    assert_eq!(stub.0.len(), 3);
    for (i, ((entry, key, attempt, slots), wire)) in results.into_iter().zip(stub.0).enumerate() {
        let raw = db.get_entry(&entry).await?;
        assert_eq!(raw.auth().key, signer);
        result_settings::assert_delta(&raw, [8, 5, 0][i]);
        result_settings::assert_compact_provenance(&raw);
        let history = Session::history_at(&db, &Snapshot::from([entry.clone()])).await?;
        let call = history.recorded_call_entry(&entry).await?.unwrap();
        assert_eq!(call.messages, slots);
        assert_eq!(slots.len(), 2 + 2 * i);
        assert_eq!(wire["messages"].as_array().unwrap().len(), slots.len());
        let mut expected = vec![json!({"role":"system","content":A})];
        for (j, text) in ["first", "second", "third"]
            .into_iter()
            .enumerate()
            .take(i + 1)
        {
            if j == i {
                expected.push(json!({"role":"user","content":[{"type":"text", "text":text, "cache_control":{"type":"ephemeral"}}]}));
            } else {
                expected.push(json!({"role":"user", "content":text}));
                expected.push(json!({"role":"assistant", "content":format!("reply {}", j+1)}));
            }
        }
        assert_eq!(wire["messages"], json!(expected));
        assert_eq!(wire["model"], [O, T, T][i]);
        assert_eq!(wire["model"], call.requested_model);
        assert_eq!(wire["max_tokens"], 4000);
        assert!(
            wire.get("max_completion_tokens").is_none() && wire.get("reasoning_effort").is_none()
        );
        assert_eq!(
            wire.get("reasoning").cloned(),
            (i != 0).then(|| json!({"effort":"none"}))
        );
        let ceiling = [200_000, 128_000, 128_000][i];
        assert_eq!(
            json!(call.effective_nonsecret_settings),
            json!({
                "candidate_id": (["o","t","t"][i]), "reasoning": (i != 0).then(|| json!({"object":"none"})),
                "output": {"max_tokens":wire["max_tokens"]}, "window": ([1_000_000,128_000,128_000][i]),
                "context_ceiling":ceiling, "output_reserve":4000, "cache":{"anchors":["latest_user"],"ttl":"five_minutes"}
            })
        );
        let measured = &accounting
            .iter()
            .find(|e| e.invocation == attempt)
            .unwrap()
            .call;
        assert_eq!(measured.request_budget_tokens, Some(ceiling - 4000));
        assert_eq!(measured.requested_model, call.requested_model);
        assert_eq!(measured.metadata.as_ref().unwrap().model, "served-model");
        assert_eq!(history.recorded_call(&key, &attempt).await?, Some(call));
    }
    Ok(())
}
