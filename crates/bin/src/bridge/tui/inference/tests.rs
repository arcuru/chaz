use std::time::Duration;

use chaz_core::bridge::ApprovalExchange;
use chaz_core::config::{ReasoningControl, ReasoningEffort};
use chaz_core::session::{
    CallId, DefaultIntent, DisplayRow, EntryType, PinnedClientSnapshot, PinnedDefaults,
    RepresentationId, SessionEntry,
};
use chaz_core::tool::{RiskLevel, ToolApprovalInfo};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend};
use serde_json::json;

use super::super::{
    ChatAction, HelpPage, Overlay, SettingsScope, input, reconnect,
    session_picker_tests::{test_tab, test_tab_with_instance},
    view,
};
use super::*;
use client::{ClientTarget, Hydration};

pub(super) fn observe(app: &mut App, mode: Mode) {
    let agent = ID::from_bytes("agent-root");
    let target = ClientTarget::capture(app.active(), agent.clone());
    let snapshot = fixture_snapshot(app, agent.clone());
    client::install(app, &target, Some(&agent), Ok(Some(snapshot)), mode).unwrap();
}

pub(super) fn fixture_snapshot(app: &App, agent: ID) -> PinnedClientSnapshot {
    let defaults = PinnedDefaults {
        binding: ComposerBinding {
            session: app.active().session_db.root_id().clone(),
            agent,
            pin: ID::from_bytes("agent-pin"),
            intent_heads: [ID::from_bytes("intent-1")].into(),
        },
        frontier: Snapshot::from([ID::from_bytes("session-tip")]),
        profile: serde_json::from_value(json!({
            "version": 2,
            "default_alias": "quick",
            "aliases": [{
                "id": "quick", "display_name": "Quick",
                "default_reasoning": "provider_default", "candidates": ["a", "b"]
            }, {
                "id": "second", "display_name": "Second",
                "default_reasoning": "provider_default", "candidates": ["a"]
            }],
            "candidates": [{
                "id": "a", "backend_id": "local", "wire_model": "prospective-a",
                "api": "chat-completions", "reasoning_dialect": "top_level",
                "supported_efforts": ["none", "low"]
            }, {
                "id": "b", "backend_id": "local", "wire_model": "prospective-b",
                "api": "responses", "reasoning_dialect": "object", "supported_efforts": ["high"]
            }]
        }))
        .unwrap(),
        intent: DefaultIntent::Agreed(
            serde_json::from_value(json!({
                "by_alias": {
                    "quick": { "candidate": "b", "reasoning": { "effort": "high" } },
                    "second": { "candidate": "a" }
                }
            }))
            .unwrap(),
        ),
    };
    PinnedClientSnapshot {
        rows: vec![DisplayRow {
            sender: "chaz".into(),
            content: "reply body".into(),
            kind: EntryType::Message,
            representation_id: Some(RepresentationId {
                database: defaults.binding.session.to_string(),
                operation: "publication".into(),
                index: 0,
            }),
            reply_to: Some("prior question".into()),
        }],
        defaults,
        published_send: None,
    }
}

pub(super) fn refresh(app: &mut App, change: impl FnOnce(&mut Observation)) {
    let mut next = app.inference.observation.as_ref().unwrap().clone();
    change(&mut next);
    app.inference.install(next);
}

pub(super) fn recorded(binding: &ComposerBinding) -> RecordedSend {
    RecordedSend {
        answer: RepresentationId {
            database: binding.session.to_string(),
            operation: "publication".into(),
            index: 0,
        },
        agent: binding.agent.clone(),
        accepted_pin: binding.pin.clone(),
        call: CallId {
            request: "req-8".into(),
            branch: "main".into(),
            model_sequence: 2,
        },
        one_call: None,
        attempt: "try-1".into(),
        ordinal: 1,
        candidate: "old-candidate".into(),
        requested_model: "requested-old".into(),
        reasoning: Some(ReasoningControl::Object(ReasoningEffort::None)),
        provider_model: Some("reported-other".into()),
    }
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(
        code,
        if code == KeyCode::BackTab {
            KeyModifiers::SHIFT
        } else {
            KeyModifiers::NONE
        },
    )
}

fn chat(app: &mut App, code: KeyCode) -> Option<ChatAction> {
    input::handle_chat_key(app, key(code))
}

fn screen_at(app: &mut App, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| view::ui_chat(frame, app, &["extension status".into()]))
        .unwrap();
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn screen(app: &mut App) -> String {
    screen_at(app, 120, 24)
}

fn has(app: &mut App, expected: &str) -> String {
    let drawn = screen(app);
    assert!(
        drawn.contains(expected),
        "missing {expected:?} in:\n{drawn}"
    );
    drawn
}

#[tokio::test]
async fn pinned_snapshot_maps_rows_and_scoped_defaults_without_claiming_a_send() {
    let (_instance, tab) = test_tab_with_instance().await;
    let mut app = App::new(Default::default(), tab);
    input::paste_draft(&mut app, "keep my text".into());
    let agent = ID::from_bytes("authoritative-agent");
    let target = ClientTarget::capture(app.active(), agent.clone());
    let mut snapshot = fixture_snapshot(&app, agent.clone());
    snapshot.defaults.intent = DefaultIntent::Agreed(
        serde_json::from_value(json!({
            "alias": "second",
            "by_alias": {
                "quick": { "reasoning": "provider_default" },
                "second": { "candidate": "a", "reasoning": { "effort": "none" } }
            }
        }))
        .unwrap(),
    );
    let expected_id = snapshot.rows[0].representation_id.clone();
    let frontier = snapshot.defaults.frontier.clone();
    let binding = snapshot.defaults.binding.clone();
    let db = app.active().session_db.clone();
    let before = db.snapshot().await.unwrap();
    let Hydration::Observed(rows) = client::install(
        &mut app,
        &target,
        Some(&agent),
        Ok(Some(snapshot)),
        Mode::Require,
    )
    .unwrap() else {
        panic!("expected pinned observation");
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].content, "reply body");
    assert_eq!(rows[0].representation_id, expected_id);
    assert_eq!(rows[0].reply_to.as_deref(), Some("prior question"));
    assert!(app.active().entries.is_empty());
    let obs = app.inference.observation.as_ref().unwrap();
    assert_eq!(obs.incarnation, app.active().live.incarnation);
    assert_eq!(obs.binding, binding);
    assert_eq!(obs.frontier, frontier);
    assert_eq!(obs.preference("quick").candidate, None);
    assert_eq!(
        obs.preference("quick").reasoning,
        Some(Reasoning::ProviderDefault)
    );
    let unaddressed = obs.preference("unaddressed");
    assert_eq!((unaddressed.candidate, unaddressed.reasoning), (None, None));
    chat(&mut app, KeyCode::BackTab);
    let drawn = has(
        &mut app,
        "Next default: reasoning none · alias second · prefer a",
    );
    assert!(drawn.contains("Pending (require): reasoning provider default"));
    assert!(drawn.contains("Actually sent: unavailable"));
    assert!(drawn.contains("Provider-reported model: unavailable"));
    assert_eq!(app.input, "keep my text");
    assert_eq!(db.snapshot().await.unwrap(), before);
}

#[tokio::test]
async fn pinned_refresh_rejects_blocked_or_stale_scopes_without_resurrecting_drafts() {
    let mut app = App::new(Default::default(), test_tab().await);
    input::paste_draft(&mut app, "keep my text".into());
    let agent = ID::from_bytes("agent-root");
    let target = ClientTarget::capture(app.active(), agent.clone());
    let fixture = |app: &App| fixture_snapshot(app, agent.clone());
    let refresh =
        |app: &mut App, result| client::install(app, &target, Some(&agent), result, Mode::Require);

    observe(&mut app, Mode::Require);
    chat(&mut app, KeyCode::BackTab);
    let mut moved = fixture(&app);
    moved.defaults.frontier = Snapshot::from([ID::from_bytes("session-tip-2")]);
    refresh(&mut app, Ok(Some(moved))).unwrap();
    has(&mut app, "Pending (require): reasoning provider default");
    let mut edited = fixture(&app);
    edited.defaults.binding.intent_heads = [ID::from_bytes("intent-2")].into();
    edited.defaults.frontier = Snapshot::from([ID::from_bytes("session-tip-3")]);
    refresh(&mut app, Ok(Some(edited))).unwrap();
    has(&mut app, "Pending: inherit");
    chat(&mut app, KeyCode::BackTab);

    let mut divergent = fixture(&app);
    let DefaultIntent::Agreed(previous) = divergent.defaults.intent else {
        unreachable!()
    };
    divergent.defaults.intent = DefaultIntent::Divergent(
        [
            (ID::from_bytes("left"), previous),
            (ID::from_bytes("right"), Default::default()),
        ]
        .into(),
    );
    let DefaultIntent::Divergent(heads) = &divergent.defaults.intent else {
        unreachable!()
    };
    divergent.defaults.binding.intent_heads = heads.keys().cloned().collect();
    let Hydration::Divergent(blocked) = refresh(&mut app, Ok(Some(divergent))).unwrap() else {
        panic!("divergence must not fall back to legacy or enable the composer");
    };
    assert_eq!(blocked.rows.len(), 1);
    assert_eq!(blocked.defaults.binding.intent_heads.len(), 2);
    assert!(!app.inference.has_observation());

    observe(&mut app, Mode::Require);
    has(&mut app, "Pending: inherit");
    chat(&mut app, KeyCode::BackTab);
    let error = refresh(&mut app, Err(anyhow::anyhow!("blocked cut")))
        .err()
        .expect("blocked read must be an error, not legacy");
    assert_eq!(error.to_string(), "blocked cut");
    assert!(!app.inference.has_observation());

    let mut foreign = fixture(&app);
    foreign.defaults.binding.session = ID::from_bytes("foreign-session");
    assert!(refresh(&mut app, Ok(Some(foreign))).is_err());
    assert!(matches!(
        refresh(&mut app, Ok(None)).unwrap(),
        Hydration::Legacy
    ));

    let other_agent = ID::from_bytes("same-name-replacement");
    let stale = fixture(&app);
    let replacement = ClientTarget::capture(app.active(), other_agent.clone());
    let fresh = fixture_snapshot(&app, other_agent.clone());
    client::install(
        &mut app,
        &replacement,
        Some(&other_agent),
        Ok(Some(fresh)),
        Mode::Require,
    )
    .unwrap();
    chat(&mut app, KeyCode::BackTab);
    assert!(matches!(
        client::install(
            &mut app,
            &target,
            Some(&other_agent),
            Ok(Some(stale)),
            Mode::Require
        )
        .unwrap(),
        Hydration::Ignored
    ));
    has(&mut app, "Pending (require): reasoning provider default");

    // Even reopening the same database and target cannot reuse an old result.
    let mut reopened = test_tab().await;
    reopened.session_db = app.active().session_db.clone();
    reopened.session_db_id = app.active().session_db_id.clone();
    app.push_tab(reopened);
    observe(&mut app, Mode::Require);
    chat(&mut app, KeyCode::BackTab);
    assert!(matches!(
        refresh(&mut app, Err(anyhow::anyhow!("old tab error"))).unwrap(),
        Hydration::Ignored
    ));
    has(&mut app, "Pending (require): reasoning provider default");
    app.set_active_tab(0);
    assert_eq!(app.input, "keep my text");
}

#[tokio::test]
async fn cycle_and_cancel_change_only_the_pending_answer_in_real_chat() {
    let (_instance, tab) = test_tab_with_instance().await;
    let mut app = App::new(Default::default(), tab);
    app.active_mut().add_local(SessionEntry {
        sender: "user".into(),
        content: "prior message".into(),
        timestamp: chrono::Utc::now(),
        entry_type: EntryType::Message,
        metadata: None,
        routing: None,
    });
    input::paste_draft(&mut app, "unsent text".into());
    app.cursor = 4;
    observe(&mut app, Mode::Require);
    let db = app.active().session_db.clone();
    let before = db.snapshot().await.unwrap();

    has(&mut app, "Pending: inherit");
    for choice in ["provider default", "none", "low", "high"] {
        assert!(chat(&mut app, KeyCode::BackTab).is_none());
        let drawn = has(&mut app, &format!("Pending (require): reasoning {choice}"));
        assert!(drawn.contains("Next default: reasoning high · alias quick · prefer b"));
        assert!(drawn.contains("Actually sent: unavailable"));
        assert!(drawn.contains("Provider-reported model: unavailable"));
    }
    chat(&mut app, KeyCode::BackTab);
    has(&mut app, "Pending: inherit"); // Unsupported levels skipped and wrapped.
    chat(&mut app, KeyCode::BackTab);
    assert!(chat(&mut app, KeyCode::Esc).is_none());
    let drawn = has(&mut app, "Pending: inherit");
    assert!(drawn.contains("prior message"));
    assert!(!app.should_quit);
    assert_eq!(app.input, "unsent text");
    assert_eq!(app.cursor, 4);
    assert_eq!(db.snapshot().await.unwrap(), before);

    observe(&mut app, Mode::Prefer);
    chat(&mut app, KeyCode::BackTab);
    has(&mut app, "Pending (prefer): reasoning provider default");
    // No request writer in this slice: Enter still returns the exact legacy
    // action, without making the preview historical evidence or keeping it.
    assert!(
        matches!(chat(&mut app, KeyCode::Enter), Some(ChatAction::SendMessage(text)) if text == "unsent text")
    );
    let drawn = has(&mut app, "Pending: inherit");
    assert!(drawn.contains("Actually sent: unavailable"));
    assert_eq!(db.snapshot().await.unwrap(), before);
}

#[tokio::test]
async fn completion_help_settings_and_approval_own_backtab() {
    let mut app = App::new(Default::default(), test_tab().await);
    observe(&mut app, Mode::Prefer);
    chat(&mut app, KeyCode::Char('/'));
    let n = app.completion.as_ref().unwrap().matches.len();
    assert!(n > 1);
    assert!(chat(&mut app, KeyCode::BackTab).is_none());
    assert_eq!(app.completion.as_ref().unwrap().selected, n - 1);
    chat(&mut app, KeyCode::Esc);
    chat(&mut app, KeyCode::BackTab);
    has(&mut app, "Pending: inherit"); // Dismissed slash prefix still isn't chat.
    chat(&mut app, KeyCode::Backspace);

    // Load a real file popup, on a temporary tree, without any subprocess.
    let dir = tempfile::tempdir().unwrap();
    for name in ["first.txt", "second.txt"] {
        std::fs::write(dir.path().join(name), "").unwrap();
    }
    app.input = "@".into();
    app.cursor = 1;
    app.files.update(&app.input, app.cursor, &app.paste, true);
    let path = dir.path().to_owned();
    app.files.drive_from(move || Ok(path));
    let indexed = tokio::time::timeout(Duration::from_secs(5), app.files.receive())
        .await
        .unwrap();
    app.files.finish(indexed);
    assert_eq!(app.files.rows(), ["first.txt", "second.txt"]);
    assert!(chat(&mut app, KeyCode::BackTab).is_none());
    assert_eq!(app.files.selected, 1);
    assert!(chat(&mut app, KeyCode::Esc).is_none());
    has(&mut app, "Pending: inherit");
    chat(&mut app, KeyCode::Backspace);

    chat(&mut app, KeyCode::F(1));
    assert!(matches!(
        input::handle_overlay_key(&mut app, key(KeyCode::Tab)),
        input::OverlayKey::Consumed
    ));
    assert!(matches!(
        app.overlay,
        Some(Overlay::ContextHelp(HelpPage::Actions(_)))
    ));
    assert!(matches!(
        input::handle_overlay_key(&mut app, key(KeyCode::BackTab)),
        input::OverlayKey::Consumed
    ));
    assert!(matches!(
        app.overlay,
        Some(Overlay::ContextHelp(HelpPage::Keys))
    ));
    input::handle_overlay_key(&mut app, key(KeyCode::Esc));
    has(&mut app, "Pending: inherit");

    app.open_settings(SettingsScope::Session, TuiMode::Chat);
    let before = app.session_settings_index;
    assert!(matches!(
        input::handle_settings_key(&mut app, key(KeyCode::BackTab), SettingsScope::Session),
        input::SettingsKey::None
    ));
    assert_ne!(app.session_settings_index, before);
    app.close_settings();
    has(&mut app, "Pending: inherit");
    chat(&mut app, KeyCode::BackTab);
    has(&mut app, "Pending (prefer): reasoning provider default");

    let (decision_tx, mut rx) = tokio::sync::oneshot::channel();
    app.install_approval(
        0,
        ApprovalExchange {
            info: ToolApprovalInfo {
                name: "fixture".into(),
                arguments_display: "{}".into(),
                risk_level: RiskLevel::Low,
            },
            decision_tx,
        },
    );
    assert!(chat(&mut app, KeyCode::BackTab).is_none());
    let drawn = has(&mut app, "Tool approval (low)");
    assert!(!drawn.contains("Pending"));
    assert!(rx.try_recv().is_err());
    assert!(matches!(
        chat(&mut app, KeyCode::Esc),
        Some(ChatAction::Dispatch(chaz_core::commands::Command::Stop))
    ));
    app.active_mut().pending_approval = None;
    has(&mut app, "Pending (prefer): reasoning provider default");
}

#[tokio::test]
async fn scope_changes_discard_the_choice_without_losing_draft_text() {
    let mut app = App::new(Default::default(), test_tab().await);
    input::paste_draft(&mut app, "keep my draft".into());
    observe(&mut app, Mode::Require);

    // A draw may observe a new pin, or a key may arrive before the next draw.
    chat(&mut app, KeyCode::BackTab);
    refresh(&mut app, |obs| {
        obs.binding.pin = ID::from_bytes("replacement-pin")
    });
    has(&mut app, "Pending: inherit");
    chat(&mut app, KeyCode::BackTab);
    refresh(&mut app, |obs| {
        obs.binding.intent_heads = [ID::from_bytes("replacement-head")].into()
    });
    chat(&mut app, KeyCode::BackTab);
    has(&mut app, "Pending (require): reasoning provider default");

    // Even when the pin moves away and back within one draw batch, nothing
    // staged against the old observation can return.
    refresh(&mut app, |obs| {
        obs.binding.pin = ID::from_bytes("agent-pin")
    });
    refresh(&mut app, |obs| {
        obs.binding.pin = ID::from_bytes("replacement-pin")
    });
    has(&mut app, "Pending: inherit");
    // A same-name replacement Agent also differs in root identity.
    chat(&mut app, KeyCode::BackTab);
    refresh(&mut app, |obs| {
        obs.binding.agent = ID::from_bytes("replacement-agent")
    });
    has(&mut app, "Pending: inherit");
    chat(&mut app, KeyCode::BackTab);
    app.active_mut().current_agent = "other".into();
    assert!(!has(&mut app, "agent: other · model:").contains("Pending"));
    observe(&mut app, Mode::Prefer);
    has(&mut app, "Pending: inherit");

    // Retargeting the text isn't interpreted as another authorized profile.
    chat(&mut app, KeyCode::BackTab);
    input::paste_draft(&mut app, " @another".into());
    chat(&mut app, KeyCode::BackTab);
    has(&mut app, "Pending: inherit");
    for _ in 0.." @another".len() {
        chat(&mut app, KeyCode::Backspace);
    }
    chat(&mut app, KeyCode::BackTab);
    has(&mut app, "Pending (prefer): reasoning provider default");
    app.push_tab(test_tab().await);
    assert!(!screen(&mut app).contains("Pending"));
    assert!(app.input.is_empty());
    app.set_active_tab(0);
    observe(&mut app, Mode::Prefer);
    has(&mut app, "Pending: inherit");
    assert_eq!(app.input, "keep my draft");

    chat(&mut app, KeyCode::BackTab);
    reconnect::disconnect(&mut app, "Fixture disconnected");
    chat(&mut app, KeyCode::BackTab);
    assert!(!screen(&mut app).contains("Pending"));
    observe(&mut app, Mode::Prefer); // Even stale data with matching IDs can't enable a dead tab.
    chat(&mut app, KeyCode::BackTab);
    assert!(!screen(&mut app).contains("Pending"));
    app.backend_available = true;
    app.active_mut().live.unbound = false;
    assert!(!screen(&mut app).contains("Pending"));
    observe(&mut app, Mode::Prefer);
    has(&mut app, "Pending: inherit");
    assert_eq!(app.input, "keep my draft");
}

#[tokio::test]
async fn status_keeps_recorded_send_and_provider_evidence_separate_from_pending() {
    let mut app = App::new(Default::default(), test_tab().await);
    observe(&mut app, Mode::Require);
    chat(&mut app, KeyCode::BackTab);
    refresh(&mut app, |obs| obs.recorded = Some(recorded(&obs.binding)));
    let drawn = has(
        &mut app,
        "Actually sent: reasoning.effort=none · requested-old (old-candidate) · transport 1 · call req-8/main/2 attempt try-1",
    );
    assert!(drawn.contains("Provider-reported model: reported-other"));
    assert!(drawn.contains("Pending (require): reasoning provider default"));
    assert!(drawn.contains("Next default: reasoning high"));
    assert!(!drawn.contains("prospective-"));

    refresh(&mut app, |obs| {
        let sent = obs.recorded.as_mut().unwrap();
        sent.reasoning = None;
        sent.provider_model = None;
    });
    let drawn = has(&mut app, "Actually sent: reasoning omitted · requested-old");
    assert!(drawn.contains("Provider-reported model: unavailable"));
    assert!(!drawn.contains("reported-other"));
    assert!(!drawn.contains("Provider-reported model: requested-old"));

    refresh(&mut app, |obs| {
        let sent = obs.recorded.as_mut().unwrap();
        sent.agent = ID::from_bytes("someone-else");
        sent.provider_model = Some("foreign-model".into());
    });
    let drawn = has(&mut app, "Actually sent: unavailable");
    assert!(drawn.contains("Provider-reported model: unavailable"));
    assert!(!drawn.contains("requested-old") && !drawn.contains("foreign-model"));
    refresh(&mut app, |obs| {
        let mut sent = recorded(&obs.binding);
        sent.answer.database = ID::from_bytes("foreign-session").to_string();
        obs.recorded = Some(sent);
    });
    has(&mut app, "Actually sent: unavailable");

    refresh(&mut app, |obs| {
        obs.binding.session = ID::from_bytes("other-session")
    });
    let drawn = screen(&mut app);
    assert!(!drawn.contains("Pending") && !drawn.contains("reported-other"));
}

#[tokio::test]
async fn absent_observation_keeps_legacy_chat_and_compact_status_stays_editable() {
    let mut app = App::new(Default::default(), test_tab().await);
    app.active_mut().effective_model = "legacy-model".into();
    input::paste_draft(&mut app, "long-lived draft".into());
    let before = has(&mut app, "model: legacy-model");
    assert!(!before.contains("Pending"));
    assert!(chat(&mut app, KeyCode::BackTab).is_none());
    assert_eq!(screen(&mut app), before);
    assert!(chat(&mut app, KeyCode::Esc).is_none());
    assert!(app.should_quit);
    app.should_quit = false;

    observe(&mut app, Mode::Prefer);
    chat(&mut app, KeyCode::BackTab);
    let drawn = screen_at(&mut app, 48, 9);
    assert!(
        drawn.contains("Pending (prefer): reasoning provider default"),
        "{drawn}"
    );
    assert!(drawn.contains("extension status"), "{drawn}");
    assert!(drawn.contains("long-lived draft"), "{drawn}");
}
