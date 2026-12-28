use super::{super::*, *};
use anyhow::Result;
use chaz_core::{
    config::{ModelApi, ReasoningControl, ReasoningEffort},
    inference::{AnswerRequest, Refusal, SettingsPatch, Submission},
    session::{DefaultIntent, InferenceFixture, Session, try_read_meta_from_db, update_meta_on_db},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use eidetica::store::DocStore;
use serde_json::json;

const PINNED_PROMPT: &str = "Use the instructions from this pinned Agent revision, not the settings dialog or the latest Agent state.";

async fn fixture(app: &mut App) -> Result<InferenceFixture> {
    Box::pin(fixture_with_route(app, ModelApi::ChatCompletions, 8192)).await
}

async fn fixture_with_route(
    app: &mut App,
    api: ModelApi,
    context_window: usize,
) -> Result<InferenceFixture> {
    let (backend, model, dialect) = match api {
        ModelApi::ChatCompletions => ("openai-chat-fixture", "synthetic-chat-o", "top_level"),
        ModelApi::Responses => (
            "openai-responses-fixture",
            "synthetic-responses-o",
            "object",
        ),
        ModelApi::AnthropicMessages => unreachable!("fixture only exercises OpenAI APIs"),
    };
    let profile = serde_json::from_value(json!({
        "version": 2, "default_alias": "quick",
        "aliases": [
            {"id": "quick", "display_name": "Quick", "default_reasoning": {"effort": "low"}, "candidates": ["o"]},
            {"id": "second", "display_name": "Second", "default_reasoning": "provider_default", "candidates": ["t"]}
        ],
        "candidates": [
            {"id": "o", "backend_id": backend, "wire_model": model,
             "api": api, "reasoning_dialect": dialect, "supported_efforts": ["none", "low"], "context_window": context_window},
            {"id": "t", "backend_id": "openai-chat-fixture", "wire_model": "synthetic-chat-t",
             "api": "chat-completions", "reasoning_dialect": "top_level", "supported_efforts": ["none"]}
        ]
    }))?;
    let fixture = Box::pin(InferenceFixture::fresh(profile, PINNED_PROMPT.into())).await?;
    let tab = app.active_mut();
    tab.session_db = fixture.database().clone();
    tab.session_db_id = tab.session_db.root_id().to_string();
    tab.current_agent = InferenceFixture::AGENT.into();
    Ok(fixture)
}

async fn install(app: &mut App, fixture: &InferenceFixture) -> Result<ObservedChoice> {
    let snapshot = Box::pin(fixture.observe()).await?;
    let observed = ObservedChoice {
        binding: snapshot.defaults.binding.clone(),
        frontier: snapshot.defaults.frontier.clone(),
    };
    let target = client::ClientTarget::capture(app.active(), observed.binding.agent.clone());
    assert!(matches!(
        client::install(
            app,
            &target,
            Some(&observed.binding.agent),
            Ok(Some(snapshot)),
            Mode::Prefer
        )?,
        client::Hydration::Observed(_)
    ));
    Ok(observed)
}

fn settings(app: &mut App, code: KeyCode) {
    assert!(matches!(
        input::handle_settings_key(
            app,
            KeyEvent::new(code, KeyModifiers::NONE),
            SettingsScope::Session,
        ),
        input::SettingsKey::None
    ));
}

fn shift_tab(app: &mut App) {
    assert!(
        input::handle_chat_key(app, KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)).is_none()
    );
}

#[tokio::test]
async fn keys_submit_combined_choices_at_original_cut_to_recording_fixture() -> Result<()> {
    Box::pin(combined(false)).await
}

#[tokio::test]
async fn keys_refuse_combined_dispatch_after_home_change_without_replay() -> Result<()> {
    Box::pin(combined(true)).await
}

async fn combined(rehost: bool) -> Result<()> {
    let (_instance, _server, _backend, mut app) = view::list_tests::fixture().await;
    let mut target = Box::pin(fixture(&mut app)).await?;
    let original = Box::pin(install(&mut app, &target)).await?;
    let history = Box::pin(Session::history(target.database())).await?;
    let Err(error) = history.agent_pin(&original.binding.agent).await else {
        panic!("fixture feature enabled v2 on the ordinary reader");
    };
    assert!(
        error
            .to_string()
            .contains("required conversation operation capabilities")
    );
    drop(history);
    app.input = "combined draft".into();
    app.open_settings(SettingsScope::Session, TuiMode::Chat);
    settings(&mut app, KeyCode::Char('3'));
    assert!(models_rows(&mut app).is_some());
    settings(&mut app, KeyCode::Enter); // list
    settings(&mut app, KeyCode::Enter); // default inherit -> quick
    settings(&mut app, KeyCode::Enter); // default quick -> second
    for _ in 0..2 {
        settings(&mut app, KeyCode::Down);
    }
    settings(&mut app, KeyCode::Enter); // default candidate t under second
    for _ in 0..2 {
        settings(&mut app, KeyCode::Down);
    }
    settings(&mut app, KeyCode::Enter); // require
    settings(&mut app, KeyCode::Down);
    settings(&mut app, KeyCode::Enter); // explicit answer alias quick
    for _ in 0..3 {
        settings(&mut app, KeyCode::Down);
    }
    settings(&mut app, KeyCode::Enter); // keep
    shift_tab(&mut app); // provider default
    shift_tab(&mut app); // explicit none
    assert_eq!(target.database().snapshot().await?, original.frontier);
    assert!(target.requests().is_empty());

    update_meta_on_db(target.database(), |meta| {
        meta.name = Some("unrelated extension".into())
    })
    .await?;
    let latest = Box::pin(install(&mut app, &target)).await?;
    assert_ne!(latest.frontier, original.frontier);
    assert_eq!(latest.binding, original.binding);
    let choice = fixture_submission(&app)?;
    assert_eq!(
        choice,
        Submission::Edit {
            observed: original,
            edit: DefaultsPatch {
                alias: Some(Change::Set("second".into())),
                by_alias: [(
                    "second".into(),
                    SettingsPatch {
                        candidate: Some(Change::Set("t".into())),
                        reasoning: None,
                    }
                )]
                .into(),
            },
            one_call: Some(AnswerRequest {
                mode: Mode::Require,
                alias: Some("quick".into()),
                candidate: None,
                reasoning: Some(Reasoning::Effort(ReasoningEffort::None)),
            }),
        }
    );
    assert_eq!(app.input, "combined draft");
    assert_eq!(target.database().snapshot().await?, latest.frontier);
    app.active_mut().current_agent = "wrong target".into();
    assert!(fixture_submission(&app).is_err());
    app.active_mut().current_agent = InferenceFixture::AGENT.into();

    let input = Box::pin(target.accept(app.input.clone(), choice.clone())).await?;
    assert!(target.requests().is_empty());
    let cut = Box::pin(target.observe()).await?.defaults;
    assert_eq!(cut.frontier, Snapshot::from([input.clone()]));
    assert_eq!(cut.binding.intent_heads, [input].into());
    let DefaultIntent::Agreed(value) = &cut.intent else {
        panic!("expected agreed defaults")
    };
    let saved = value.intent();
    assert_eq!(saved.alias, Some("second"));
    assert_eq!(saved.by_alias.len(), 1);
    assert_eq!(saved.by_alias["second"].candidate, Some("t"));
    assert_eq!(saved.by_alias["second"].reasoning, None);
    let text = app.input.clone();
    drop(app); // release the tab's DB handle before reopening SQLite
    if rehost {
        update_meta_on_db(target.database(), |meta| meta.agents[0].home_pubkey = None).await?;
        let before = target.database().snapshot().await?;
        let refused = Box::pin(target.dispatch()).await.unwrap_err();
        assert_eq!(refused.to_string(), "cannot verify current session home");
        let replay = Box::pin(target.dispatch()).await.unwrap_err();
        assert_eq!(
            replay.to_string(),
            "fenced attempt cannot execute twice or resume"
        );
        assert!(target.requests().is_empty());
        let (snapshot, accounting) = Box::pin(target.reopen()).await?;
        assert_eq!(snapshot.defaults.frontier, before);
        assert_eq!(snapshot.defaults.binding, cut.binding);
        assert_eq!(snapshot.defaults.intent, cut.intent);
        assert_eq!(snapshot.rows.len(), 1);
        assert_eq!(snapshot.rows[0].content, text);
        assert!(snapshot.published_send.is_none());
        assert!(accounting.is_empty());
        return Ok(());
    }
    Box::pin(target.dispatch()).await?;
    let [wire] = target.requests() else {
        panic!("expected exactly one recorded request")
    };
    assert_eq!(wire["model"], "synthetic-chat-o");
    assert_eq!(wire["reasoning_effort"], "none");
    assert_eq!(wire["max_completion_tokens"], 4000);
    assert!(wire.get("max_output_tokens").is_none());
    assert!(wire.get("reasoning").is_none());
    assert_eq!(
        wire["messages"],
        json!([
            {"role": "system", "content": PINNED_PROMPT},
            {"role": "user", "content": text}
        ])
    );

    // The retained choice was made before this edit wrote a new intent head.
    let wire = wire.clone();
    let published = target.database().snapshot().await?;
    let failure = Box::pin(target.accept("stale draft".into(), choice))
        .await
        .unwrap_err();
    assert!(
        failure.to_string().contains("stale composer binding"),
        "{failure}"
    );
    assert_eq!(target.database().snapshot().await?, published);
    assert_eq!(target.requests().len(), 1);
    let (snapshot, accounting) = Box::pin(target.reopen()).await?;
    assert_eq!(snapshot.defaults.frontier, published);
    assert_eq!(snapshot.defaults.binding, cut.binding);
    assert_eq!(snapshot.defaults.intent, cut.intent);
    let defaults = &snapshot.defaults;
    let DefaultIntent::Agreed(retained) = &defaults.intent else {
        panic!("expected agreed defaults after reopen")
    };
    let mut composer = Composer::new(defaults.binding.clone(), Mode::Prefer);
    let draft = composer.observe(&defaults.binding, &defaults.profile, &retained.intent())?;
    let next = draft.next_default();
    assert_eq!(next.alias.id, "second");
    assert_eq!(next.candidate_preference, Some("t"));
    assert_eq!(next.reasoning, Reasoning::ProviderDefault);
    let [question, answer] = snapshot.rows.as_slice() else {
        panic!("expected one exchange")
    };
    assert_eq!(question.content, text);
    assert_eq!(answer.content, "reply 1");
    let sent = snapshot
        .published_send
        .expect("missing published transport");
    assert_eq!(answer.representation_id.as_ref(), Some(&sent.answer));
    assert_eq!(sent.agent, cut.binding.agent);
    assert_eq!(sent.accepted_pin, cut.binding.pin);
    assert_eq!(sent.candidate, "o");
    assert_eq!(sent.requested_model, wire["model"]);
    assert_eq!(
        sent.reasoning,
        Some(ReasoningControl::TopLevel(ReasoningEffort::None))
    );
    assert_eq!(sent.provider_model.as_deref(), Some("served-model"));
    let [measured] = accounting.as_slice() else {
        panic!("expected exactly one call")
    };
    assert_eq!(measured.requested_model, sent.requested_model);
    assert_eq!(measured.request_budget_tokens, Some(8192 - 4000));
    assert!(measured.responded && measured.input_tokens > 0);
    assert!(measured.output_tokens.is_some_and(|n| n > 0));
    assert_eq!(measured.metadata.as_ref().unwrap().model, "served-model");
    Ok(())
}

#[tokio::test]
async fn keys_submit_provider_default_once_or_ordinary_after_cancel() -> Result<()> {
    for cancel in [false, true] {
        let (_instance, _server, _backend, mut app) = view::list_tests::fixture().await;
        let mut target = Box::pin(fixture(&mut app)).await?;
        let original = Box::pin(install(&mut app, &target)).await?;
        app.input = "one answer draft".into();
        shift_tab(&mut app);
        if cancel {
            assert!(
                input::handle_chat_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
                    .is_none()
            );
        } else {
            // Only the frontier changes: the one-answer request must not be
            // rebound to the newer observation at extraction.
            update_meta_on_db(target.database(), |meta| {
                meta.name = Some("unrelated extension".into())
            })
            .await?;
            assert_ne!(
                Box::pin(install(&mut app, &target)).await?.frontier,
                original.frontier
            );
        }
        let before = target.database().snapshot().await?;
        let choice = fixture_submission(&app)?;
        assert_eq!(
            choice,
            if cancel {
                Submission::Ordinary
            } else {
                Submission::OneCall {
                    observed: original.clone(),
                    request: AnswerRequest {
                        mode: Mode::Prefer,
                        alias: None,
                        candidate: None,
                        reasoning: Some(Reasoning::ProviderDefault),
                    },
                }
            }
        );
        assert!(target.requests().is_empty());
        assert_eq!(target.database().snapshot().await?, before);
        assert_eq!(app.input, "one answer draft");
        let input = Box::pin(target.accept(app.input.clone(), choice)).await?;
        let cut = Box::pin(target.observe()).await?.defaults;
        assert_eq!(cut.frontier, Snapshot::from([input]));
        assert_eq!(cut.binding.intent_heads, original.binding.intent_heads);
        Box::pin(target.dispatch()).await?;
        let [wire] = target.requests() else {
            panic!("expected exactly one recorded request")
        };
        assert_eq!(wire["model"], "synthetic-chat-o");
        if cancel {
            assert_eq!(wire["reasoning_effort"], "low");
        } else {
            assert!(wire.get("reasoning_effort").is_none(), "{wire}");
        }
        let snapshot = Box::pin(target.observe()).await?;
        let drawn = Box::pin(render_fixture(target.database(), snapshot, None)).await?;
        assert!(
            drawn.contains(if cancel {
                "Accepted request: answer #2 · no one-call request"
            } else {
                "Accepted request (prefer): answer #2 · reasoning provider default"
            }),
            "{drawn}"
        );
        if cancel {
            assert!(!drawn.contains("Fallback reason:"), "{drawn}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn keys_record_pinned_responses_with_omitted_or_explicit_none_effort() -> Result<()> {
    let (_instance, _server, _backend, mut app) = view::list_tests::fixture().await;
    for explicit_none in [false, true] {
        let mut target = Box::pin(fixture_with_route(&mut app, ModelApi::Responses, 8192)).await?;
        let original = Box::pin(install(&mut app, &target)).await?;
        app.input = "Responses draft".into();
        shift_tab(&mut app); // provider default
        if explicit_none {
            shift_tab(&mut app);
        }
        let choice = fixture_submission(&app)?;
        assert_eq!(target.database().snapshot().await?, original.frontier);
        let id = Box::pin(target.accept(app.input.clone(), choice)).await?;
        let cut = Box::pin(target.observe()).await?.defaults;
        assert_eq!(cut.frontier, Snapshot::from([id]));
        assert_eq!(cut.binding.intent_heads, original.binding.intent_heads);
        Box::pin(target.dispatch()).await?;

        let [wire] = target.requests() else {
            panic!("expected exactly one recorded request");
        };
        assert_eq!(wire["model"], "synthetic-responses-o");
        assert_eq!(wire["instructions"], PINNED_PROMPT);
        assert_eq!(
            wire["input"],
            json!([{
                "type": "message", "role": "user",
                "content": [{"type": "input_text", "text": app.input}]
            }])
        );
        assert_eq!(wire["max_output_tokens"], 4000);
        assert!(wire.get("max_completion_tokens").is_none());
        assert!(wire.get("reasoning_effort").is_none());
        assert_eq!(
            wire["reasoning"],
            if explicit_none {
                json!({"effort": "none", "summary": "auto"})
            } else {
                // Responses still asks for its default summary, not an effort.
                json!({"summary": "auto"})
            }
        );
    }
    Ok(())
}

#[tokio::test]
async fn keys_prefer_unavailable_alias_and_receive_actual_fixture_selection() -> Result<()> {
    let (_instance, _server, _backend, mut app) = view::list_tests::fixture().await;
    let mut target = Box::pin(fixture_with_route(&mut app, ModelApi::Responses, 8192)).await?;
    let original = Box::pin(install(&mut app, &target)).await?;
    app.input = "prefer a different model".into();
    app.open_settings(SettingsScope::Session, TuiMode::Chat);
    settings(&mut app, KeyCode::Char('3'));
    assert!(models_rows(&mut app).is_some());
    settings(&mut app, KeyCode::Enter); // list
    for _ in 0..5 {
        settings(&mut app, KeyCode::Down);
    }
    settings(&mut app, KeyCode::Enter); // answer alias: inherit -> quick
    settings(&mut app, KeyCode::Enter); // quick -> second (no local binding)
    for _ in 0..3 {
        settings(&mut app, KeyCode::Down);
    }
    settings(&mut app, KeyCode::Enter); // keep
    let choice = fixture_submission(&app)?;
    assert_eq!(
        choice,
        Submission::OneCall {
            observed: original.clone(),
            request: AnswerRequest {
                mode: Mode::Prefer,
                alias: Some("second".into()),
                candidate: None,
                reasoning: None,
            },
        }
    );
    assert_eq!(target.database().snapshot().await?, original.frontier);
    Box::pin(target.accept(app.input.clone(), choice)).await?;
    let selection = Box::pin(target.dispatch()).await?;
    assert_eq!(selection.fallback, Some(Refusal::NoEligibleRoute));
    assert_eq!(selection.alias, "quick");
    assert_eq!(selection.candidate.id, "o");
    assert_eq!(selection.candidate.api, ModelApi::Responses);
    assert_eq!(
        selection.reasoning,
        Some(ReasoningControl::Object(ReasoningEffort::Low))
    );
    let [wire] = target.requests() else {
        panic!("expected one authorized send")
    };
    assert_eq!(wire["model"], selection.candidate.wire_model);
    assert_eq!(wire["reasoning"]["effort"], "low");

    let snapshot = Box::pin(target.observe()).await?;
    let mut wrong_attempt = snapshot.published_send.as_ref().unwrap().clone();
    wrong_attempt.attempt = "stale attempt".into();
    assert_eq!(selection.fallback_for(&wrong_attempt), None);
    let drawn = Box::pin(render_fixture(
        target.database(),
        snapshot,
        Some(&selection),
    ))
    .await?;
    assert_prefer_answer(&drawn, "no permitted route can honor the selection");

    drop(app); // release the tab's DB handle before reopening SQLite
    Box::pin(target.reopen_with(async |db, snapshot, accounting| {
        assert_eq!(snapshot.defaults.binding, original.binding);
        let sent = snapshot
            .published_send
            .as_ref()
            .expect("missing actual send");
        assert_eq!(sent.candidate, selection.candidate.id);
        assert_eq!(sent.requested_model, selection.candidate.wire_model);
        assert_eq!(sent.reasoning, selection.reasoning);
        assert_eq!(sent.ordinal, 0);
        assert_eq!(accounting.len(), 1);

        let drawn = Box::pin(render_fixture(&db, snapshot, None)).await?;
        assert_prefer_answer(&drawn, "unavailable");
        Ok(())
    }))
    .await?;
    Ok(())
}

async fn render_fixture(
    db: &eidetica::Database,
    snapshot: chaz_core::session::PinnedClientSnapshot,
    selection: Option<&chaz_core::session::FixtureSelection>,
) -> Result<String> {
    let (_instance, tab) = session_picker_tests::test_tab_with_instance().await;
    let mut app = App::new(Default::default(), tab);
    let (notify, _) = presentation::channel();
    // This test injects verified cuts; the live watcher is tested separately.
    // Don't register on SQLite: the initial callback can outlive the render
    // and hold the exclusive database owner across the immediate reopen.
    Box::pin(client::live_tests::watch_pinned(&mut app, notify)).await?;
    let tab = app.active_mut();
    tab.session_db_id = db.root_id().to_string();
    tab.session_db = db.clone();
    let view = client::Projection::new(snapshot, None, InferenceFixture::AGENT.into());
    let view = match selection {
        Some(selection) => view.with_fixture_selection(selection),
        None => view,
    };
    client::apply(tab, Ok(view));
    Ok(tests::screen(&mut app))
}

fn assert_prefer_answer(drawn: &str, reason: &str) {
    for expected in [
        "inference-fixture (answer #2):",
        "Accepted request (prefer): answer #2 · reasoning inherit · alias second",
        "Actually sent: answer #2 · reasoning.effort=low · synthetic-responses-o (o) · transport 0",
        "Provider-reported model: served-model",
        "Next default: reasoning low · alias quick",
        &format!("Fallback reason: answer #2 · {reason}"),
    ] {
        assert!(
            drawn.contains(expected),
            "missing {expected:?} in:\n{drawn}"
        );
    }
}

#[tokio::test]
async fn keys_accept_input_but_do_not_record_when_pinned_prompt_exceeds_budget() -> Result<()> {
    let (_instance, _server, _backend, mut app) = view::list_tests::fixture().await;
    // Reserving 4000 output tokens leaves 16: enough for the draft alone,
    // but not for the draft and the instructions pinned at acceptance.
    let mut target = Box::pin(fixture_with_route(
        &mut app,
        ModelApi::ChatCompletions,
        4016,
    ))
    .await?;
    let original = Box::pin(install(&mut app, &target)).await?;
    app.input = "Hi".into();
    shift_tab(&mut app);
    let choice = fixture_submission(&app)?;
    Box::pin(target.accept(app.input.clone(), choice)).await?;
    let refusal = Box::pin(target.dispatch())
        .await
        .expect_err("request with pinned prompt must not fit");
    assert!(
        refusal.to_string().contains("over the 16-token budget"),
        "{refusal}"
    );
    assert!(target.requests().is_empty());

    let snapshot = Box::pin(target.observe()).await?;
    let [row] = snapshot.rows.as_slice() else {
        panic!("expected only the accepted input");
    };
    assert_eq!(row.content, app.input);
    assert!(snapshot.published_send.is_none());
    assert_ne!(snapshot.defaults.frontier, original.frontier);
    assert_eq!(
        snapshot.defaults.binding.intent_heads,
        original.binding.intent_heads
    );
    Ok(())
}

#[tokio::test]
async fn keys_accept_input_but_do_not_record_chat_after_restored_legacy_model_write() -> Result<()>
{
    let (_instance, _server, _backend, mut app) = view::list_tests::fixture().await;
    let mut target = Box::pin(fixture(&mut app)).await?;
    Box::pin(install(&mut app, &target)).await?;
    app.input = "accepted but not sent".into();
    shift_tab(&mut app);
    let choice = fixture_submission(&app)?;
    assert!(matches!(choice, Submission::OneCall { .. }));

    let db = target.database();
    assert!(try_read_meta_from_db(db).await?.model.is_none());
    // Model an older writer that doesn't check the v2 descriptor.
    let write = db.new_transaction().await?;
    write
        .get_store::<DocStore>("meta")
        .await?
        .set_string("model", "legacy-model")
        .await?;
    let offending = write.commit().await?;
    let restore = db.new_transaction().await?;
    assert!(
        restore
            .get_store::<DocStore>("meta")
            .await?
            .delete("model")
            .await?
    );
    let restored = restore.commit().await?;
    assert!(try_read_meta_from_db(db).await?.model.is_none());

    Box::pin(target.accept(app.input.clone(), choice)).await?;
    let result = Box::pin(target.dispatch()).await;
    assert!(
        target.requests().is_empty(),
        "legacy write reached the recording sink"
    );
    assert_eq!(
        result.unwrap_err().to_string(),
        format!("legacy Session model write at {offending}")
    );

    // Refusing to record must not misrepresent the already committed input.
    let snapshot = Box::pin(target.observe()).await?;
    let [row] = snapshot.rows.as_slice() else {
        panic!("expected only the accepted input");
    };
    assert_eq!(row.content, app.input);
    assert!(snapshot.published_send.is_none());
    let [accepted] = snapshot.defaults.frontier.tips() else {
        panic!("expected one accepted input tip");
    };
    assert_eq!(
        target.database().get_entry(accepted).await?.parents()?,
        [restored]
    );
    Ok(())
}
