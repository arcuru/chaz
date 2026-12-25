//! One all-or-refuse pack per send. The only transport
//! consumes the real adapter's JSON in memory; no HTTP client exists.
use super::*;
use crate::{
    cache::{CacheAnchor, CacheOptions},
    extension::projection::{self, ContextSource, ProjectedRequest},
    runtime::{CallPreparation, LLMResponse, ResponseMetadata, RuntimeRecord, RuntimeRecorder},
    session::{
        TurnAttemptStatus,
        conversation::{pins, staging::stage_settings_descriptor},
        executor_enrollment::custody::tests::enrolled_models,
    },
};
use anyhow::{Context, ensure};
use eidetica::{PublicKey, auth::SigKey};
mod composer;
mod legacy_writes;
mod pairing;
mod retry;
mod tools;

const O: &str = "anthropic/o";
const T: &str = "anthropic/t";
const RESPONSES_O: &str = "synthetic-responses-o";
const RESPONSES_T: &str = "synthetic-responses-t";
const OPAQUE: &str = "stub-opaque-reasoning";

#[derive(Clone, Copy)]
enum Binding {
    OpenRouter,
    TopLevel,
    Responses,
}

enum InFlight<'a> {
    Cancel(&'a TurnCancel),
    Rehost(&'a Database),
    Revoke(&'a AgentDb, &'a PublicKey),
}

enum First<'a> {
    Rejected,
    Uncertain,
    RefuseReceipt,
    RevokeAfterReceipt(&'a AgentDb, &'a PublicKey),
    RepinAfterReceipt,
    RejectedAgain,
}

enum Return {
    RejectedBeforeExecution,
    Response(Box<LLMResponse>),
}

// A provider response is never itself authority to send again.
enum Admission {
    Single,
    AlterWire(fn(&mut Value)),
    WrongPreparationApi,
    AllowChatFallback,
    ToolExchange(tools::Case),
}

#[derive(Default)]
struct Stub<'a> {
    requests: Vec<Value>,
    effects: Arc<AtomicUsize>,
    observations: Vec<usage::CallObservation>,
    in_flight: Option<InFlight<'a>>,
    first: Option<First<'a>>,
    omit_responses_model_on: Option<usize>,
}

impl Stub<'_> {
    async fn send(&mut self, api: ModelApi, wire: Value) -> anyhow::Result<Return> {
        self.requests.push(wire);
        // Inject after delivery to the stub, before the caller receives the reply.
        match self.in_flight.take() {
            Some(InFlight::Rehost(db)) => HomeFault::Wrong.apply(db).await?,
            Some(InFlight::Cancel(cancel)) => assert!(cancel.cancel()),
            Some(InFlight::Revoke(agent, executor)) => revoke(agent, executor).await?,
            None => {}
        }
        if let Some(first) = &self.first {
            ensure!(
                !matches!(first, First::Uncertain),
                "uncertain transport effect"
            );
            if self.requests.len() == 1 || matches!(first, First::RejectedAgain) {
                return Ok(Return::RejectedBeforeExecution);
            }
        }
        if self.requests.len() == 1 && self.requests[0].get("tools").is_some() {
            return Ok(Return::Response(Box::new(tools::reply())));
        }
        let content = format!("reply {}", self.requests.len());
        if api == ModelApi::Responses {
            let reported = (self.omit_responses_model_on != Some(self.requests.len()))
                .then_some("served-model");
            return crate::responses::parse_fixture_response(
                json!({
                    "status":"completed", "id":format!("resp_{}", self.requests.len()),
                    "model":reported, "usage":{"input_tokens":11,"output_tokens":7,"total_tokens":18},
                    "output":[
                        {"type":"reasoning", "encrypted_content":OPAQUE},
                        {"type":"message", "status":"completed", "role":"assistant",
                         "content":[{"type":"output_text", "text":content}]}
                    ]
                }),
                self.requests.last().unwrap()["model"]
                    .as_str()
                    .context("missing stub model")?,
            ).map(Box::new).map(Return::Response);
        }
        Ok(Return::Response(Box::new(LLMResponse::Text {
            content,
            provider_extra: Default::default(),
            metadata: Some(ResponseMetadata {
                model: "served-model".into(),
                ..Default::default()
            }),
        })))
    }
}

fn observation(entry: &Entry) -> anyhow::Result<Value> {
    use crate::session::conversation::atom;
    let delta = atom::decode_doc(entry.data("conversation_provenance_v1")?)?;
    assert_eq!(delta.len(), 1);
    let (_, record) = delta.iter().next().unwrap();
    let value: Value = atom::decode(record.as_text().unwrap())?;
    Ok(value["observation"].clone())
}

async fn revoke(agent: &AgentDb, executor: &PublicKey) -> anyhow::Result<()> {
    let txn = agent.database().new_transaction().await?;
    txn.get_settings()?.revoke_auth_key(executor).await?;
    txn.commit().await?;
    Ok(())
}

async fn execute(
    shared: &Instance,
    agent: &AgentDb,
    local: &Installation,
    input: &ID,
    recorder: &TurnRecorder,
    stub: &mut Stub<'_>,
    admission: Admission,
) -> anyhow::Result<Vec<CallMessageBinding>> {
    recorder.begin_turn(false).map_err(anyhow::Error::msg)?;
    let db = recorder.session.lock().await.database().clone();
    ensure!(
        db.auth_identity() == Some(&SigKey::from_pubkey(local.executor())),
        "wrong executor"
    );
    let exchange = match admission {
        Admission::ToolExchange(case) => Some(case),
        _ => None,
    };
    let mut sequence = 0;
    for send in 0..=1 {
        let retry = send == 1 && sequence == 0;
        let fresh = recorder
            .fresh_call_context(&[], &[])
            .await
            .map_err(anyhow::Error::msg)?
            .context("no pinned execution")?;
        let history = Session::history(&db).await?;
        let (accepted, defaults, request) =
            Box::pin(history.preflight_selection(input, agent, &recorder.call_id(sequence)))
                .await?;
        let selection = Selection {
            intent: &defaults.intent(),
            request: request.as_ref().map(intent::Request::borrowed),
            worker_or_preset: None,
            needs_tools: exchange.is_some(),
            modalities: &[],
            required_input: None,
            requested_output: 4000,
            fallback_context: 8192,
        };
        let id = agent.id();
        let resolved = Box::pin(observe_excluding(
            shared,
            &db,
            agent,
            local,
            &accepted,
            &selection,
            retry.then_some("o"),
        ))
        .await?;
        if matches!(
            admission,
            Admission::AllowChatFallback | Admission::ToolExchange(_)
        ) {
            ensure!(
                resolved.candidate.api == ModelApi::ChatCompletions
                    && resolved.candidate.id == if retry { "t" } else { "o" },
                "wrong Chat transport"
            );
        }
        let budget = Some(resolved.input_budget());
        let mut pack = ProjectedRequest {
            cache: CacheOptions {
                anchors: if resolved.candidate.backend_id == "openrouter" {
                    vec![CacheAnchor::LatestUser]
                } else {
                    vec![]
                },
                ..Default::default()
            },
            messages: fresh.messages,
            tools: exchange
                .map(|_| vec![tools::definition()])
                .unwrap_or_default(),
        };
        if let Some(case) = exchange
            && sequence == 1
        {
            case.alter_replay(&mut pack)?;
        }
        projection::check_budget(&pack, budget)?;
        let slots = fresh
            .sources
            .iter()
            .map(|source| match source {
                ContextSource::Instructions => Ok(CallMessageBinding::PinnedInstructions),
                ContextSource::ConversationRepresentation { id } => {
                    Ok(CallMessageBinding::Representation(id.clone()))
                }
                _ => anyhow::bail!("not a signed input slot"),
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let route = route(resolved.candidate)?;
        let api = resolved.candidate.api;
        let mut wire = if api == ModelApi::Responses {
            crate::responses::pinned_responses_fixture(&resolved, &pack.messages, &pack.cache)?
        } else {
            crate::openai::pinned_chat_fixture(
                &resolved,
                route.base,
                &pack.messages,
                &pack.cache,
                &pack.tools,
            )
            .await?
        };
        if let Admission::AlterWire(alter) = admission {
            alter(&mut wire);
        }
        let mut observation = usage::CallObservation {
            model_sequence: sequence,
            timestamp: Utc::now(),
            requested_model: resolved.candidate.wire_model.clone(),
            request_budget_tokens: budget,
            input_tokens: crate::context::estimate_request_tokens(&pack.messages, &pack.tools)
                as u64,
            output_tokens: None,
            prices: None,
            metadata: None,
            responded: false,
        };
        let check = || async {
            Box::pin(require_current_home(&db, agent, local)).await?;
            Box::pin(local.check(&UNLOCK, shared, &id, db.root_id(), &route)).await?;
            anyhow::Ok(())
        };
        Box::pin(check()).await?;
        recorder
            .bind_adapter_fixture(&resolved, &pack.cache, &wire, &pack.tools)
            .await?;
        if matches!(exchange, Some(tools::Case::WrongPreparation)) {
            pack.tools.clear();
        }
        recorder
            .prepare_call(CallPreparation {
                observation: observation.clone(),
                messages: &pack.messages,
                baseline: &pack.messages,
                sources: Some(&fresh.sources),
                tools: &pack.tools,
                cache: &pack.cache,
                max_retries: 0,
                api: Some(match admission {
                    Admission::WrongPreparationApi => ModelApi::ChatCompletions,
                    _ => api,
                }),
            })
            .await
            .map_err(anyhow::Error::msg)?;
        Box::pin(check()).await?;
        let reply = Box::pin(stub.send(api, wire)).await?;
        Box::pin(check())
            .await
            .context("fixture result authority")?;
        let Return::Response(reply) = reply else {
            Box::pin(recorder.rejected_fixture(
                matches!(admission, Admission::AllowChatFallback),
                matches!(stub.first, Some(First::RefuseReceipt)),
            ))
            .await?;
            if let Some(First::RevokeAfterReceipt(agent, executor)) = &stub.first {
                revoke(agent, executor).await?;
            } else if matches!(stub.first, Some(First::RepinAfterReceipt)) {
                // The retry sees this Entry, but must resolve the original pin.
                let mut revised = agent.read_config().await?;
                revised.system_prompt = B.into();
                let mut profile = serde_json::to_value(&revised.inference)?;
                profile["aliases"][0]["default_reasoning"] = json!({"effort":"none"});
                profile["candidates"][1]["wire_model"] = json!("revised-t");
                revised.inference = Some(serde_json::from_value(profile)?);
                agent.write_config(&revised).await?;
                ensure!(
                    Box::pin(Session::update_agent_pin(&db, agent))
                        .await?
                        .is_some()
                );
            }
            continue;
        };
        observation.response(&reply);
        if exchange.is_some() {
            stub.observations.push(observation.clone());
        }
        recorder
            .observe_call(observation)
            .await
            .map_err(anyhow::Error::msg)?;
        let (content, tool_calls, provider_extra, metadata) = match *reply {
            LLMResponse::Text {
                content,
                provider_extra,
                metadata,
            } => (Some(content), vec![], provider_extra, metadata),
            LLMResponse::ToolCalls {
                content,
                tool_calls,
                provider_extra,
                metadata,
            } => {
                ensure!(
                    sequence == 0 && exchange.is_some() && tool_calls.len() == 1,
                    "unexpected tools"
                );
                (content, tool_calls, provider_extra, metadata)
            }
        };
        let tool = tool_calls.first().cloned();
        Box::pin(require_current_home(&db, agent, local)).await?;
        recorder
            .record(RuntimeRecord::ModelResponse {
                model_sequence: sequence,
                content,
                tool_calls,
                provider_extra,
                metadata,
                terminal: tool.is_none(),
            })
            .await
            .map_err(anyhow::Error::msg)?;
        if let Some(tool) = tool {
            let case = exchange.context("unexpected tool")?;
            let args = tools::arguments(&tool)?;
            recorder
                .begin_tool_execution(sequence, 0, &tool.name, &args)
                .await
                .map_err(anyhow::Error::msg)?;
            Box::pin(check()).await.context("fixture tool authority")?;
            let outcome =
                Box::pin(case.execute(recorder, stub.effects.clone(), tool, args)).await?;
            if matches!(case, tools::Case::RevokeDuringTool) {
                revoke(agent, local.executor()).await?;
            }
            Box::pin(check())
                .await
                .context("fixture tool result authority")?;
            recorder.record(outcome).await.map_err(anyhow::Error::msg)?;
            sequence += 1;
            continue;
        }
        return Ok(slots);
    }
    anyhow::bail!("no further transport authorized")
}

#[tokio::test]
async fn pinned_fixture_chat_reopens_sent_controls_and_slots() -> anyhow::Result<()> {
    Box::pin(exercise_adapter(Binding::OpenRouter, None, None)).await
}

#[tokio::test]
async fn pinned_fixture_chat_top_level_reopens_sent_controls_and_slots() -> anyhow::Result<()> {
    Box::pin(exercise_adapter(Binding::TopLevel, None, None)).await
}

#[tokio::test]
async fn pinned_fixture_responses_reopens_sent_controls_and_accounting() -> anyhow::Result<()> {
    Box::pin(exercise_adapter(Binding::Responses, None, None)).await
}

#[tokio::test]
async fn pinned_fixture_responses_refuses_before_dispatch() -> anyhow::Result<()> {
    for problem in [
        "custody-api",
        "prepare-api",
        "descriptor",
        "max-effort",
        "budget",
    ] {
        Box::pin(exercise_adapter(Binding::Responses, Some(problem), None)).await?;
    }
    Ok(())
}

#[tokio::test]
async fn pinned_fixture_chat_refuses_explicit_native_effort_before_dispatch() -> anyhow::Result<()>
{
    Box::pin(exercise_adapter(
        Binding::OpenRouter,
        Some("native-effort"),
        None,
    ))
    .await
}

#[tokio::test]
async fn pinned_fixture_chat_refuses_wrong_binding_controls_and_budget() -> anyhow::Result<()> {
    for problem in ["model", "dialect", "descriptor", "budget"] {
        Box::pin(exercise_adapter(Binding::OpenRouter, Some(problem), None)).await?;
    }
    Ok(())
}

#[tokio::test]
async fn pinned_fixture_refuses_altered_serialized_controls() -> anyhow::Result<()> {
    type Mutation = (Binding, &'static str, fn(&mut Value));
    let cases: &[Mutation] = &[
        (
            Binding::OpenRouter,
            "serialized request differs from resolution",
            |wire| {
                wire["model"] = json!(T);
            },
        ),
        (
            Binding::Responses,
            "serialized request differs from resolution",
            |wire| {
                wire["reasoning"]["effort"] = json!("none");
            },
        ),
        (Binding::OpenRouter, "mixed reasoning dialects", |wire| {
            wire["reasoning_effort"] = json!("high");
        }),
        (Binding::TopLevel, "invalid reasoning effort", |wire| {
            wire["reasoning_effort"] = Value::Null;
        }),
        (Binding::Responses, "invalid reasoning fields", |wire| {
            wire["reasoning"]["summary"] = json!("detailed");
        }),
        (
            Binding::Responses,
            "serialized request differs from resolution",
            |wire| {
                wire["max_output_tokens"] = json!(1024);
            },
        ),
        (
            Binding::OpenRouter,
            "unexpected output limit max_output_tokens",
            |wire| {
                wire["max_output_tokens"] = wire["max_tokens"].clone();
            },
        ),
        (
            Binding::TopLevel,
            "unexpected output limit max_output_tokens",
            |wire| {
                wire["max_output_tokens"] = wire["max_completion_tokens"].clone();
            },
        ),
    ];
    for &(binding, reason, alter) in cases {
        Box::pin(exercise_adapter(binding, Some(reason), Some(alter))).await?;
    }
    Ok(())
}

fn require_o() -> AnswerRequest {
    AnswerRequest {
        mode: Mode::Require,
        alias: None,
        candidate: Some("o".into()),
        reasoning: None,
    }
}

async fn setup_fixture(
    disk: &tempfile::TempDir,
    binding: Binding,
    problem: Option<&str>,
) -> anyhow::Result<(Instance, Database, AgentDb, Installation)> {
    let (shared, db) = sqlite_fixture_db(disk).await;
    let mut user = shared.login_account("test", "test-password").await?;
    let (backend, dialect, api, o, t) = match binding {
        Binding::OpenRouter => ("openrouter", "object", ModelApi::ChatCompletions, O, T),
        Binding::TopLevel => (
            "openai-chat-fixture",
            "top_level",
            ModelApi::ChatCompletions,
            "synthetic-chat-o",
            "synthetic-chat-t",
        ),
        Binding::Responses => (
            "openai-responses-fixture",
            "object",
            ModelApi::Responses,
            RESPONSES_O,
            RESPONSES_T,
        ),
    };
    let mut profile = json!(profile(o));
    if !matches!(binding, Binding::Responses) {
        profile["aliases"][0]["default_reasoning"] = json!("provider_default");
    }
    for candidate in profile["candidates"].as_array_mut().unwrap() {
        candidate["backend_id"] = json!(backend);
        candidate["reasoning_dialect"] = json!(dialect);
        candidate["api"] = json!(api);
        if !matches!(binding, Binding::OpenRouter) {
            candidate["max_output"] = json!(2048);
        }
    }
    profile["candidates"][1]["wire_model"] = json!(t);
    if problem == Some("unsupported-tools") {
        profile["candidates"][0]["tools"] = json!(false);
    }
    if problem == Some("retry-budget") {
        // A one-token input budget exercises the real fit check without a huge prompt.
        profile["candidates"][1]["context_window"] = json!(4001);
    }
    if matches!(binding, Binding::Responses) {
        profile["candidates"][1]["max_output"] = json!(1024);
    }
    if problem == Some("dialect") {
        profile["candidates"][0]["reasoning_dialect"] = json!("top_level");
        profile["aliases"][0]["default_reasoning"] = json!({"effort":"high"});
    }
    if problem == Some("native-effort") {
        let candidate = &mut profile["candidates"][0];
        candidate["api"] = json!("anthropic-messages");
        candidate["reasoning_dialect"] = json!("unsupported");
        candidate["supported_efforts"] = json!([]);
    }
    let cfg = AgentDbConfig {
        inference: Some(serde_json::from_value(profile)?),
        model: (problem == Some("legacy-model-baseline")).then(|| "old-default".into()),
        max_context_tokens: Some(match (problem, binding) {
            (Some("budget"), Binding::Responses) => 2049,
            (Some("budget"), _) => 4001,
            _ => 200_000,
        }),
        ..config(A)
    };
    let unprofiled = problem == Some("unprofiled-activation-pin");
    let initial = if unprofiled { &config(A) } else { &cfg };
    let (agent, member) = create_agent_db(&mut user, AGENT, initial, &AgentMeta::default()).await?;
    drop(user);
    let missing_pin = problem == Some("missing-activation-pin");
    if problem == Some("descriptor") || missing_pin || unprofiled {
        // Keep the deliberately old or incomplete pairs for refusal tests.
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
        if !missing_pin {
            pins::stage(&txn, reference.clone(), false).await?;
        }
        let activation = txn.commit().await?;
        if missing_pin {
            let cut = Snapshot::from([activation]);
            let history = Session::history_at(&db, &cut).await?;
            assert_eq!(
                Box::pin(history.verify_fixture_pair(&agent))
                    .await
                    .unwrap_err()
                    .to_string(),
                "missing Agent pin at fixture activation"
            );
            assert_eq!(db.snapshot().await?, cut);
            let late = db.new_transaction_at(&cut).await?;
            pins::stage(&late, reference, false).await?;
            late.commit().await?;
        } else if unprofiled {
            agent.write_config(&cfg).await?;
            assert!(
                Box::pin(Session::update_agent_pin(&db, &agent))
                    .await?
                    .is_some()
            );
        }
    } else {
        Box::pin(Session::initialize_fixture_pair(&db, &agent)).await?;
    }
    attach(&db, &agent.id(), &member).await?;
    let models: &[&str] = if problem == Some("model") {
        &[t]
    } else {
        &[o, t]
    };
    let x = Box::pin(enrolled_models(
        &disk.path().join("x"),
        agent.database(),
        &db,
        backend,
        if api == ModelApi::Responses && problem != Some("custody-api") {
            Api::Responses
        } else {
            Api::Chat
        },
        models,
    ))
    .await?;
    Ok((shared, db, agent, x))
}

async fn exercise_adapter(
    binding: Binding,
    problem: Option<&str>,
    alter_wire: Option<fn(&mut Value)>,
) -> anyhow::Result<()> {
    let disk = tempfile::tempdir()?;
    let (shared, db, agent, x) = Box::pin(setup_fixture(&disk, binding, problem)).await?;
    let description = "post-activation description";
    if problem.is_none() {
        update_meta_on_db(&db, |meta| meta.description = Some(description.into())).await?;
    }
    let session = session(&Box::pin(x.fixture_writer(&db)).await?).await;
    let mut stub = Stub {
        omit_responses_model_on: Some(3),
        ..Default::default()
    };
    let mut results = Vec::new();
    for (i, question) in ["first", "second", "third"].into_iter().enumerate() {
        let submission = match i {
            1 => intent::Submission::Edit {
                observed: Box::pin(observe_choice(&db, &agent)).await?,
                edit: Edit::Patch(Patch {
                    by_alias: [(
                        "flash".into(),
                        SettingsPatch {
                            candidate: Some(Set("t".into())),
                            reasoning: Some(Set(Effort(match binding {
                                Binding::OpenRouter => ReasoningEffort::None,
                                Binding::TopLevel | Binding::Responses => ReasoningEffort::High,
                            }))),
                        },
                    )]
                    .into(),
                    ..Default::default()
                }),
                one_call: None,
            },
            0 => {
                let observed = Box::pin(observe_choice(&db, &agent)).await?;
                let mut request = require_o();
                if problem == Some("native-effort") {
                    request.reasoning = Some(Effort(ReasoningEffort::High));
                } else if matches!(binding, Binding::Responses) {
                    request.reasoning = Some(if problem == Some("max-effort") {
                        Effort(ReasoningEffort::Max)
                    } else {
                        ProviderDefault
                    });
                }
                intent::Submission::OneCall { observed, request }
            }
            _ => intent::Submission::Ordinary,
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
        let admission = if let Some(alter) = alter_wire {
            Admission::AlterWire(alter)
        } else if problem == Some("prepare-api") {
            Admission::WrongPreparationApi
        } else {
            Admission::Single
        };
        let run = Box::pin(execute(
            &shared, &agent, &x, &input, &recorder, &mut stub, admission,
        ))
        .await;
        if let Some(problem) = problem {
            let err = run.unwrap_err();
            if alter_wire.is_some() {
                assert_eq!(err.to_string(), "serialized request controls");
                assert!(format!("{err:#}").contains(problem), "{err:#}");
            } else {
                let reason = match problem {
                    "model" | "custody-api" | "max-effort" => "no permitted route",
                    "dialect" => "unsupported pinned Chat",
                    "descriptor" => "expected pinned alias-call-settings-v2 descriptor",
                    "prepare-api" => "fixture preparation differs from serialized request",
                    // Must fail at effort resolution, not at the fixture's
                    // separate native-transport gate after selection.
                    "native-effort" => "no permitted route",
                    "budget" => "budget",
                    _ => unreachable!("unknown fixture problem"),
                };
                assert!(err.to_string().contains(reason), "{err:#}");
            }
            assert!(stub.requests.is_empty());
            assert_eq!(db.snapshot().await?, before);
            return Ok(());
        }
        let slots = run?;
        let result = db.snapshot().await?.tips()[0].clone();
        assert_eq!(
            Snapshot::from(db.get_entry(&result).await?.parents()?),
            before
        );
        let key = recorder.call_id(0);
        let mut guard = session.lock().await;
        Box::pin(recorder.complete(
            &mut guard,
            Some(message(AGENT, &format!("reply {}", i + 1))),
            None,
        ))
        .await?;
        results.push((result, key, attempt.attempt_id, slots, db.snapshot().await?));
    }
    let signer = SigKey::from_pubkey(x.executor());
    let root = db.root_id().clone();
    let agent_id = agent.id();
    drop((session, x, agent, db, shared));
    let shared = reopen(&disk).await;
    let user = shared.login_account("test", "test-password").await?;
    let db = user.open_database(&root).await?;
    let agent = AgentDb::from_database(user.open_database(&agent_id).await?);
    assert_eq!(
        crate::session::try_read_meta_from_db(&db)
            .await?
            .description
            .as_deref(),
        Some(description)
    );
    let accounting = Session::history(&db)
        .await?
        .conversation_accounting()
        .await?;
    assert_eq!(accounting.len(), 3);
    assert_eq!(stub.requests.len(), 3);
    let mut previous_send = None;
    for (i, ((entry, key, attempt, slots, published_at), wire)) in
        results.into_iter().zip(stub.requests).enumerate()
    {
        let raw = db.get_entry(&entry).await?;
        assert_eq!(raw.auth().key, signer);
        let switched_fields = if matches!(binding, Binding::Responses) {
            7
        } else {
            5
        };
        result_settings::assert_delta(&raw, [8, switched_fields, 0][i]);
        result_settings::assert_compact_provenance(&raw);
        let history = Session::history_at(&db, &Snapshot::from([entry.clone()])).await?;
        let call = history.recorded_call_entry(&entry).await?.unwrap();
        let before_publication = Box::pin(history.pinned_client_snapshot(&agent))
            .await?
            .context("expected native snapshot")?;
        assert_eq!(before_publication.published_send, previous_send);
        assert_eq!(call.messages, slots);
        assert_eq!(slots.len(), 2 + 2 * i);
        assert_sent_input(binding, &wire, i);
        let budget = assert_sent_controls(binding, call, &wire, i != 0);
        let mut matching = accounting.iter().filter(|e| e.invocation == attempt);
        let evidence = matching.next().context("missing result accounting")?;
        assert!(matching.next().is_none(), "duplicate result accounting");
        assert_eq!(evidence.branch.as_deref(), Some(key.branch.as_str()));
        assert!(evidence.local_estimate);
        let measured = &evidence.call;
        assert_eq!(measured.request_budget_tokens, Some(budget));
        assert!((1..=budget as u64).contains(&measured.input_tokens));
        assert_eq!(measured.requested_model, call.requested_model);
        assert!(measured.responded);
        let metadata = measured.metadata.as_ref().unwrap();
        let missing_report = matches!(binding, Binding::Responses) && i == 2;
        assert_eq!(
            metadata.model,
            if missing_report {
                call.requested_model.as_str()
            } else {
                "served-model"
            }
        );
        if matches!(binding, Binding::Responses) {
            assert_eq!(metadata.response_id, Some(format!("resp_{}", i + 1)));
            assert_eq!(
                metadata.extra[crate::responses::OUTPUT_ITEMS][0]["encrypted_content"],
                OPAQUE
            );
            assert_eq!(
                (
                    metadata.usage.prompt_tokens,
                    metadata.usage.completion_tokens
                ),
                (11, 7)
            );
            assert_eq!(
                measured.output_tokens,
                Some(crate::context::estimate_tokens(&format!("reply {}", i + 1)) as u64)
            );
        }
        assert_eq!(history.recorded_call(&key, &attempt).await?, Some(call));
        let published_history = Box::pin(Session::history_at(&db, &published_at)).await?;
        let projected = Box::pin(published_history.pinned_client_snapshot(&agent))
            .await?
            .context("expected native snapshot")?;
        let sent = projected.published_send.context("missing published send")?;
        let row = projected.rows.last().context("missing published row")?;
        assert_eq!(row.representation_id.as_ref(), Some(&sent.answer));
        assert_eq!(row.content, format!("reply {}", i + 1));
        assert_eq!(sent.call, key);
        assert_eq!(sent.attempt, attempt);
        assert_eq!(sent.ordinal, 0);
        assert_eq!(sent.requested_model, wire["model"]);
        assert_eq!(sent.candidate, if i == 0 { "o" } else { "t" });
        assert_eq!(
            sent.provider_model.as_deref(),
            (!missing_report).then_some("served-model")
        );
        let control = if i == 0 {
            None
        } else {
            Some(match binding {
                Binding::OpenRouter => ReasoningControl::Object(ReasoningEffort::None),
                Binding::TopLevel => ReasoningControl::TopLevel(ReasoningEffort::High),
                Binding::Responses => ReasoningControl::Object(ReasoningEffort::High),
            })
        };
        assert_eq!(sent.reasoning, control);
        previous_send = Some(sent);
    }
    Ok(())
}

fn assert_sent_input(binding: Binding, wire: &Value, index: usize) {
    let responses = matches!(binding, Binding::Responses);
    let mut expected = if responses {
        assert_eq!(wire["instructions"], A);
        vec![]
    } else {
        vec![json!({"role":"system","content":A})]
    };
    for (i, text) in ["first", "second", "third"]
        .into_iter()
        .enumerate()
        .take(index + 1)
    {
        expected.push(if responses {
            json!({"type":"message", "role":"user", "content":[{"type":"input_text", "text":text}]})
        } else if i == index && matches!(binding, Binding::OpenRouter) {
            json!({"role":"user","content":[{"type":"text", "text":text, "cache_control":{"type":"ephemeral"}}]})
        } else {
            json!({"role":"user", "content":text})
        });
        if i < index {
            let reply = format!("reply {}", i + 1);
            expected.push(if responses {
                json!({"type":"message", "role":"assistant", "content":reply})
            } else {
                json!({"role":"assistant", "content":reply})
            });
        }
    }
    // The exact Responses input contains only the visible prior replies,
    // never an opaque output item from the stub's unavailable origin.
    assert_eq!(
        wire[if responses { "input" } else { "messages" }],
        json!(expected)
    );
}

fn assert_sent_controls(binding: Binding, call: &CallInput, wire: &Value, switched: bool) -> usize {
    assert_eq!(
        call.fidelity,
        crate::session::conversation::Fidelity::Approximate
    );
    assert_eq!(
        call.api,
        if matches!(binding, Binding::Responses) {
            "responses"
        } else {
            "chat-completions"
        }
    );
    let (candidate, window, ceiling) = if switched {
        ("t", 128_000, 128_000)
    } else {
        ("o", 1_000_000, 200_000)
    };
    let (model, reserve, output, reasoning, anchors) = match binding {
        Binding::OpenRouter => {
            assert_eq!(wire["max_tokens"], 4000);
            assert!(wire.get("max_completion_tokens").is_none());
            assert!(wire.get("reasoning_effort").is_none());
            assert_eq!(
                wire.get("reasoning").cloned(),
                switched.then(|| json!({"effort":"none"}))
            );
            (
                if switched { T } else { O },
                4000,
                json!({"max_tokens":wire["max_tokens"]}),
                switched.then(|| json!({"object":"none"})),
                json!(["latest_user"]),
            )
        }
        Binding::TopLevel => {
            assert_eq!(wire["max_completion_tokens"], 2048);
            assert!(wire.get("max_tokens").is_none());
            assert!(wire.get("reasoning").is_none());
            assert_eq!(
                wire.get("reasoning_effort"),
                switched.then_some(&json!("high"))
            );
            (
                if switched {
                    "synthetic-chat-t"
                } else {
                    "synthetic-chat-o"
                },
                2048,
                json!({"max_completion_tokens":wire["max_completion_tokens"]}),
                switched.then(|| json!({"top_level":"high"})),
                json!([]),
            )
        }
        Binding::Responses => {
            let reserve = if switched { 1024 } else { 2048 };
            assert_eq!(wire["max_output_tokens"], reserve);
            assert!(wire.get("messages").is_none());
            assert!(wire.get("max_tokens").is_none());
            assert!(wire.get("max_completion_tokens").is_none());
            assert!(wire.get("reasoning_effort").is_none());
            assert!(wire.get("tools").is_none());
            assert_eq!(wire["store"], false);
            assert_eq!(wire["stream"], false);
            assert_eq!(
                wire["reasoning"],
                if switched {
                    json!({"effort":"high", "summary":"auto"})
                } else {
                    json!({"summary":"auto"})
                }
            );
            (
                if switched { RESPONSES_T } else { RESPONSES_O },
                reserve,
                json!({"max_output_tokens":wire["max_output_tokens"]}),
                switched.then(|| json!({"object":"high"})),
                json!([]),
            )
        }
    };
    assert_eq!(wire["model"], model);
    assert_eq!(wire["model"], call.requested_model);
    assert_eq!(
        json!(call.effective_nonsecret_settings),
        json!({
            "candidate_id": candidate, "reasoning": reasoning,
            "output": output, "window":window,
            "context_ceiling":ceiling, "output_reserve":reserve, "cache":{"anchors":anchors,"ttl":"five_minutes"}
        })
    );
    ceiling - reserve
}

#[derive(Clone, Copy)]
enum HomeFault {
    Wrong,
    Missing,
    Malformed,
    Duplicate,
}

impl HomeFault {
    async fn apply(self, db: &Database) -> anyhow::Result<()> {
        update_meta_on_db(db, |meta| match self {
            Self::Wrong => {
                let (_, other) = eidetica::auth::crypto::generate_keypair();
                meta.agents[0].home_pubkey = Some(other.to_string());
            }
            Self::Missing => meta.agents[0].home_pubkey = None,
            Self::Malformed => meta.agents[0].home_pubkey = Some("invalid".into()),
            Self::Duplicate => meta.agents.push(meta.agents[0].clone()),
        })
        .await
    }
}

#[derive(Clone, Copy)]
enum Fault {
    HomeBeforeSend(HomeFault),
    RehostInFlight,
    RefuseResult,
    CancelInFlight,
    RevokeBeforeSend,
    RevokeInFlight,
    LoseResultAck,
}

#[tokio::test]
async fn pinned_fixture_chat_refused_result_stays_unsettled_on_reopen() -> anyhow::Result<()> {
    Box::pin(exercise_fault(Fault::RefuseResult)).await
}

#[tokio::test]
async fn pinned_fixture_chat_cancelled_in_flight_stays_unsettled_on_reopen() -> anyhow::Result<()> {
    Box::pin(exercise_fault(Fault::CancelInFlight)).await
}

#[tokio::test]
async fn pinned_fixture_chat_revoked_before_send_records_no_request() -> anyhow::Result<()> {
    Box::pin(exercise_fault(Fault::RevokeBeforeSend)).await
}

#[tokio::test]
async fn pinned_fixture_chat_revoked_in_flight_refuses_result_despite_session_write()
-> anyhow::Result<()> {
    Box::pin(exercise_fault(Fault::RevokeInFlight)).await
}

#[tokio::test]
async fn pinned_fixture_chat_lost_result_ack_reads_committed_call_without_dispatch()
-> anyhow::Result<()> {
    Box::pin(exercise_fault(Fault::LoseResultAck)).await
}

#[tokio::test]
async fn pinned_fixture_chat_requires_unique_local_home_before_slot_lookup() -> anyhow::Result<()> {
    for problem in [
        HomeFault::Wrong,
        HomeFault::Missing,
        HomeFault::Malformed,
        HomeFault::Duplicate,
    ] {
        Box::pin(exercise_fault(Fault::HomeBeforeSend(problem))).await?;
    }
    Ok(())
}

#[tokio::test]
async fn pinned_fixture_chat_rehost_in_flight_refuses_result_with_grants_intact()
-> anyhow::Result<()> {
    Box::pin(exercise_fault(Fault::RehostInFlight)).await
}

async fn exercise_fault(fault: Fault) -> anyhow::Result<()> {
    const QUESTION: &str = "accepted once";
    let disk = tempfile::tempdir()?;
    let (shared, db, agent, x) = Box::pin(setup_fixture(&disk, Binding::OpenRouter, None)).await?;
    let writer = Box::pin(x.fixture_writer(&db)).await?;
    let live = session(&writer).await;
    let cancel = TurnCancel::new();
    let (input, attempt, recorder) = Box::pin(Session::submit_pinned_fixture(
        live.clone(),
        agent.clone(),
        message("user", QUESTION),
        AGENT.into(),
        cancel.clone(),
        intent::Submission::OneCall {
            observed: Box::pin(observe_choice(&db, &agent)).await?,
            request: require_o(),
        },
    ))
    .await?;
    let key = recorder.call_id(0);
    let accepted = Snapshot::from([input.clone()]);
    assert_eq!(db.snapshot().await?, accepted);
    let signer = SigKey::from_pubkey(x.executor());
    let root = db.root_id().clone();
    let agent_id = agent.id();
    let requests = {
        let lookups = x.lookups();
        let in_flight = match fault {
            Fault::HomeBeforeSend(problem) => {
                problem.apply(&db).await?;
                None
            }
            Fault::RehostInFlight => Some(InFlight::Rehost(&db)),
            Fault::RefuseResult => {
                recorder.refuse_fixture_response().await;
                None
            }
            Fault::CancelInFlight => Some(InFlight::Cancel(&cancel)),
            Fault::RevokeBeforeSend => {
                revoke(&agent, x.executor()).await?;
                None
            }
            Fault::RevokeInFlight => Some(InFlight::Revoke(&agent, x.executor())),
            Fault::LoseResultAck => None,
        };
        let mut stub = Stub {
            in_flight,
            ..Default::default()
        };
        let run = Box::pin(execute(
            &shared,
            &agent,
            &x,
            &input,
            &recorder,
            &mut stub,
            Admission::Single,
        ));
        if matches!(fault, Fault::LoseResultAck) {
            let (ack, caller) = tokio::sync::oneshot::channel();
            drop(caller);
            // The actual result commits; only its acknowledgement is lost.
            // No whole-turn completion or reply publication follows.
            assert!(ack.send(run.await?).is_err());
        } else {
            let err = run.await.unwrap_err();
            let reason = match fault {
                Fault::HomeBeforeSend(_) => {
                    assert_eq!(x.lookups(), lookups);
                    "cannot verify current session home"
                }
                Fault::RehostInFlight => {
                    "fixture result authority: cannot verify current session home"
                }
                // Intentional refusal after staging, not a storage I/O fault.
                Fault::RefuseResult => "injected refusal after staging response and accounting",
                Fault::CancelInFlight => "fenced turn cancelled",
                Fault::RevokeBeforeSend => "no permitted route",
                Fault::RevokeInFlight => "fixture result authority: executor custody unavailable",
                Fault::LoseResultAck => unreachable!(),
            };
            assert!(format!("{err:#}").contains(reason), "{err:#}");
        }
        assert!(stub.in_flight.is_none());
        assert_eq!(
            stub.requests.len(),
            usize::from(!matches!(
                fault,
                Fault::RevokeBeforeSend | Fault::HomeBeforeSend(_)
            ))
        );
        stub.requests
    };
    drop((recorder, live, writer, agent, db, shared));

    let shared = reopen(&disk).await;
    let account = shared.login_account("test", "test-password").await?;
    let db = account.open_database(&root).await?;
    let agent = AgentDb::from_database(account.open_database(&agent_id).await?);
    let writer = Box::pin(x.fixture_writer(&db)).await?;
    assert_eq!(writer.current_permission().await?, Permission::Write(10));
    let reopened = session(&writer).await;
    let history = Session::history(&db).await?;
    assert_eq!(db.get_entry(&input).await?.auth().key, signer);
    assert_eq!(
        history.accepted_agent_pin(&input).await?,
        history.agent_pin(&agent_id).await?
    );
    let (config, defaults, request) =
        Box::pin(history.accepted_selection(&input, &agent, &key)).await?;
    assert_eq!(request, Some(require_o().into()));
    assert_eq!(defaults, intent::Value::default());
    if matches!(fault, Fault::RevokeBeforeSend | Fault::RevokeInFlight) {
        assert!(
            !agent
                .database()
                .get_settings()
                .await?
                .get_auth_key(x.executor())
                .await?
                .is_active()
        );
        let route = route(config.inference.as_ref().unwrap().candidate("o").unwrap())?;
        assert!(
            Box::pin(x.check(&UNLOCK, &shared, &agent_id, &root, &route))
                .await
                .is_err()
        );
    }
    assert_eq!(attempt.status, TurnAttemptStatus::Started);
    assert_eq!(
        reopened
            .lock()
            .await
            .read_turn_attempt(&attempt.attempt_id)
            .await?,
        Some(attempt.clone())
    );
    let rows = history.display_rows().await?;
    assert_eq!(rows.len(), 1, "no completed reply");
    assert_eq!(
        (rows[0].sender.as_str(), rows[0].content.as_str()),
        ("user", QUESTION)
    );
    let accounting = history.conversation_accounting().await?;
    let call = history.recorded_call(&key, &attempt.attempt_id).await?;
    if matches!(fault, Fault::LoseResultAck) {
        let [result] = history.snapshot().tips() else {
            anyhow::bail!("expected one committed result tip");
        };
        let raw = db.get_entry(result).await?;
        assert_eq!(Snapshot::from(raw.parents()?), accepted);
        assert_eq!(raw.auth().key, signer);
        result_settings::assert_delta(&raw, 8);
        result_settings::assert_compact_provenance(&raw);
        let call = call.context("no committed call for the original input")?;
        assert_eq!(call.call, key);
        assert_eq!(call.attempt, attempt.attempt_id);
        assert_eq!(call.observed.frontier, accepted);
        assert_eq!(history.recorded_call_entry(result).await?, Some(call));
        assert_eq!(
            call.messages,
            [
                CallMessageBinding::PinnedInstructions,
                CallMessageBinding::Representation(rows[0].representation_id.clone().unwrap())
            ]
        );
        let budget = assert_sent_controls(Binding::OpenRouter, call, &requests[0], false);
        assert_eq!(accounting.len(), 1);
        let evidence = &accounting[0];
        assert_eq!(evidence.invocation, attempt.attempt_id);
        assert_eq!(evidence.branch.as_deref(), Some(key.branch.as_str()));
        assert_eq!(evidence.call.requested_model, call.requested_model);
        assert_eq!(evidence.call.request_budget_tokens, Some(budget));
        assert_eq!(
            evidence.call.output_tokens,
            Some(crate::context::estimate_tokens("reply 1") as u64)
        );
        assert_eq!(
            evidence.call.metadata.as_ref().unwrap().model,
            "served-model"
        );
    } else {
        // This is absence of durable evidence, not evidence of zero cost.
        if matches!(fault, Fault::HomeBeforeSend(_) | Fault::RehostInFlight) {
            // Only the roster mutation followed acceptance. Enrollment and
            // route custody still succeed independently of home ownership.
            let [tip] = history.snapshot().tips() else {
                anyhow::bail!("expected one roster update");
            };
            assert_eq!(
                Snapshot::from(db.get_entry(tip).await?.parents()?),
                accepted
            );
            let route = route(config.inference.as_ref().unwrap().candidate("o").unwrap())?;
            Box::pin(x.check(&UNLOCK, &shared, &agent_id, &root, &route)).await?;
            assert!(
                Box::pin(require_current_home(&writer, &agent, &x))
                    .await
                    .is_err()
            );
        } else {
            assert_eq!(history.snapshot(), &accepted);
        }
        assert!(call.is_none());
        assert!(accounting.is_empty());
    }

    // Exercise the fixture admission guard with the same input on reopen.
    // There is no v2 resident/recovery writer to adopt this Started row.
    for _ in 0..2 {
        let err = Box::pin(Session::start_pinned_fixture(
            reopened.clone(),
            agent.clone(),
            message("user", QUESTION),
            AGENT.into(),
            TurnCancel::new(),
        ))
        .await
        .err()
        .context("repeated wake admitted another dispatch")?;
        assert!(err.to_string().contains("unsettled attempt"), "{err:#}");
        assert_eq!(&db.snapshot().await?, history.snapshot());
    }
    let err = Session::resident_work_at(&db, history.snapshot(), None, None, |name| name == AGENT)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("requires legacy session history"),
        "{err:#}"
    );
    Ok(())
}
