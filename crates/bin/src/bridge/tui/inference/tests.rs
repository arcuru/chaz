use std::time::Duration;

use chaz_core::bridge::ApprovalExchange;
use chaz_core::config::ReasoningEffort;
use chaz_core::session::{EntryType, SessionEntry};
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

pub(super) fn observe(app: &mut App, mode: Mode) {
    let tab = app.active();
    app.inference.install(Observation {
        incarnation: tab.live.incarnation,
        target_name: tab.current_agent.clone(),
        binding: ComposerBinding {
            session: tab.session_db.root_id().clone(),
            agent: ID::from_bytes("agent-root"),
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
        default_alias: None,
        by_alias: [
            (
                "quick".into(),
                (
                    Some("b".into()),
                    Some(Reasoning::Effort(ReasoningEffort::High)),
                ),
            ),
            ("second".into(), (Some("a".into()), None)),
        ]
        .into(),
        mode,
        recorded: None,
    });
}

pub(super) fn refresh(app: &mut App, change: impl FnOnce(&mut Observation)) {
    let mut next = app.inference.observation.as_ref().unwrap().clone();
    change(&mut next);
    app.inference.install(next);
}

fn recorded(obs: &Observation) -> RecordedSend {
    RecordedSend {
        session: obs.binding.session.clone(),
        agent: obs.binding.agent.clone(),
        call: CallId {
            request: "req-8".into(),
            branch: "main".into(),
            model_sequence: 2,
        },
        attempt: "try-1".into(),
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
    refresh(&mut app, |obs| obs.recorded = Some(recorded(obs)));
    let drawn = has(
        &mut app,
        "Actually sent: reasoning.effort=none · requested-old (old-candidate) · call req-8/main/2 attempt try-1",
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
        obs.recorded = Some(RecordedSend {
            session: ID::from_bytes("foreign-session"),
            ..recorded(obs)
        });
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
