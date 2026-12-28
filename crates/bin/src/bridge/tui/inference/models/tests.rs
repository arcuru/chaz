use chaz_core::config::ReasoningEffort;
use chaz_core::inference::Submission;
use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEventKind};
use ratatui::{Terminal, backend::TestBackend};

use super::super::super::{
    ChatAction, ClickTarget, ModelPickerScope, Overlay, handle_chat_action, input, presentation,
    reconnect, view::list_tests,
};
use super::super::tests::{observe, refresh, screen};
use super::*;

fn open(app: &mut App) {
    app.open_settings(SettingsScope::Session, TuiMode::Chat);
    press(app, KeyCode::Char('3'));
}

fn key(app: &mut App, code: KeyCode) -> input::SettingsKey {
    input::handle_settings_key(
        app,
        KeyEvent::new(code, KeyModifiers::NONE),
        SettingsScope::Session,
    )
}

fn press(app: &mut App, code: KeyCode) {
    assert!(matches!(key(app, code), input::SettingsKey::None));
}

#[tokio::test]
async fn models_settings_stages_sparse_defaults_at_observed_cut_and_keeps_siblings() {
    let (_instance, server, backend, mut app) = list_tests::fixture().await;
    let db = app.active().session_db.clone();
    let before = db.snapshot().await.unwrap();
    let peer_before = server.registry().chaz_peer().snapshot().await.unwrap();
    let group_before = server.registry().chaz_group().snapshot().await.unwrap();
    app.input = "existing draft".into();
    app.cursor = 4;
    observe(&mut app, Mode::Prefer);
    refresh(&mut app, |obs| obs.default_alias = Some("quick".into()));
    let obs = app.inference.observation.as_ref().unwrap();
    let binding = obs.binding.clone();
    let frontier = obs.frontier.clone();

    open(&mut app);
    let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
    let mut draw =
        |app: &mut App| list_tests::draw(&mut terminal, app, &server, &backend).join("\n");
    let shown = draw(&mut app);
    assert!(shown.contains("Models (local only) · agent-00"), "{shown}");
    assert!(shown.contains("Defaults: this Agent in this session"));
    assert!(shown.contains("Answer: one answer only"));
    assert!(!shown.contains("Session pin"));
    assert!(shown.contains("Default alias: quick"));
    press(&mut app, KeyCode::Enter); // category -> list
    press(&mut app, KeyCode::Enter); // quick -> second
    assert!(draw(&mut app).contains("* Default alias: second"));
    press(&mut app, KeyCode::Char('r')); // second -> reset observed quick
    assert!(draw(&mut app).contains("* Default alias: inherit"));
    assert_eq!(
        app.inference
            .models
            .as_ref()
            .unwrap()
            .pending
            .defaults
            .as_ref()
            .unwrap()
            .alias,
        Some(Change::Reset)
    );
    press(&mut app, KeyCode::Enter); // inherit -> quick (observed, so removed)
    assert!(!draw(&mut app).contains("* Default alias"));
    assert!(
        app.inference
            .models
            .as_ref()
            .unwrap()
            .pending
            .defaults
            .is_none()
    );

    press(&mut app, KeyCode::Down); // per-alias selector
    press(&mut app, KeyCode::Enter); // inspect sibling; do not edit it
    assert!(draw(&mut app).contains("Default prefer: a"));
    assert!(
        app.inference
            .models
            .as_ref()
            .unwrap()
            .pending
            .defaults
            .is_none()
    );
    press(&mut app, KeyCode::Enter); // quick again
    press(&mut app, KeyCode::Down); // candidate
    press(&mut app, KeyCode::Char('r')); // reset b only for quick
    press(&mut app, KeyCode::Down); // reasoning
    press(&mut app, KeyCode::Char('r'));
    assert!(draw(&mut app).contains("* Default reasoning: inherit"));
    press(&mut app, KeyCode::Enter);
    assert!(draw(&mut app).contains("* Default reasoning: provider default"));
    press(&mut app, KeyCode::Enter);
    assert!(draw(&mut app).contains("* Default reasoning: none"));

    // An unrelated newer session frontier doesn't change the observation of
    // this Agent's intent, or substitute a new cut for the explicit edit.
    refresh(&mut app, |obs| {
        obs.frontier = Snapshot::from([ID::from_bytes("another-session-tip")])
    });
    for _ in 0..5 {
        press(&mut app, KeyCode::Down);
    }
    assert!(draw(&mut app).contains("›   Keep staged for draft"));
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.mode, TuiMode::Chat);
    let Submission::Edit {
        observed,
        edit: defaults,
        one_call: None,
    } = fixture_submission(&app).unwrap()
    else {
        panic!("expected only a sparse default edit");
    };
    assert_eq!(observed.binding, binding);
    assert_eq!(observed.frontier, frontier);
    assert!(defaults.alias.is_none());
    assert_eq!(defaults.by_alias.len(), 1);
    assert_eq!(defaults.by_alias["quick"].candidate, Some(Change::Reset));
    assert_eq!(
        defaults.by_alias["quick"].reasoning,
        Some(Change::Set(Reasoning::Effort(ReasoningEffort::None)))
    );
    let obs = app.inference.observation.as_ref().unwrap();
    let proposal = obs.intent(Some(&defaults));
    assert_eq!(proposal.by_alias["second"].candidate, Some("a"));
    assert_eq!(obs.preference("quick").candidate, Some("b"));
    let drawn = screen(&mut app);
    assert!(drawn.contains("Session defaults staged locally · not applied"));
    assert!(drawn.contains("Next default: reasoning high · alias quick · prefer b"));
    assert!(drawn.contains("Actually sent: unavailable"));
    assert_eq!((&*app.input, app.cursor), ("existing draft", 4));
    assert_eq!(db.snapshot().await.unwrap(), before);
    assert_eq!(
        server.registry().chaz_peer().snapshot().await.unwrap(),
        peer_before
    );
    assert_eq!(
        server.registry().chaz_group().snapshot().await.unwrap(),
        group_before
    );
}

#[tokio::test]
async fn models_settings_compact_stages_exact_answer_and_cancel_preserves_existing_draft() {
    let (_instance, server, backend, mut app) = list_tests::fixture().await;
    app.input = "draft text".into();
    app.cursor = 3;
    observe(&mut app, Mode::Prefer);
    input::handle_chat_key(
        &mut app,
        KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
    );
    assert!(screen(&mut app).contains("Pending (prefer): reasoning provider default"));

    open(&mut app);
    let mut terminal = Terminal::new(TestBackend::new(40, 8)).unwrap();
    let mut draw =
        |app: &mut App| list_tests::draw(&mut terminal, app, &server, &backend).join("\n");
    assert!(draw(&mut app).contains("Models 3/"));
    press(&mut app, KeyCode::Right);
    for _ in 0..4 {
        press(&mut app, KeyCode::Down);
    }
    press(&mut app, KeyCode::Enter); // require
    assert!(draw(&mut app).contains("* Answer mode: require"));
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Enter); // exact a
    assert!(draw(&mut app).contains("* Answer candidate: a"));
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Enter);
    assert!(draw(&mut app).contains("* Answer reasoning: none"));
    press(&mut app, KeyCode::Enter);
    assert!(draw(&mut app).contains("* Answer reasoning: low"));
    press(&mut app, KeyCode::Enter);
    assert!(draw(&mut app).contains("Answer reasoning: inherit")); // no high on a
    press(&mut app, KeyCode::Enter); // provider default
    press(&mut app, KeyCode::Up);
    press(&mut app, KeyCode::Up);
    press(&mut app, KeyCode::Enter); // explicit quick, same alias
    press(&mut app, KeyCode::Enter); // second: a is shared, but drop candidate + effort
    let shown = draw(&mut app);
    assert!(shown.contains("* Answer alias: second"), "{shown}");
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Down);
    let shown = draw(&mut app);
    assert!(shown.contains("Answer candidate: inherit"), "{shown}");
    assert!(shown.contains("Answer reasoning: inherit"));
    press(&mut app, KeyCode::Esc); // cancels working edits only
    assert!(screen(&mut app).contains("Pending (prefer): reasoning provider default"));
    assert_eq!((&*app.input, app.cursor), ("draft text", 3));

    open(&mut app);
    draw(&mut app);
    press(&mut app, KeyCode::Right);
    for _ in 0..4 {
        press(&mut app, KeyCode::Down);
    }
    press(&mut app, KeyCode::Enter); // require
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Enter); // second
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Enter); // exact a for second
    draw(&mut app);
    let region = *app
        .click_regions
        .iter()
        .find(|r| r.target == ClickTarget::SettingsDetailRow(6))
        .unwrap();
    list_tests::send_mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        region.x,
        region.y,
    );
    assert_eq!(app.session_models_cursor, 6);
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Enter); // provider default
    press(&mut app, KeyCode::Enter); // none
    press(&mut app, KeyCode::Down);
    assert!(draw(&mut app).contains("›   Keep staged for draft"));
    press(&mut app, KeyCode::Enter);
    let shown = screen(&mut app);
    assert!(
        shown.contains("Pending (require): reasoning none · alias second · candidate a"),
        "{shown}"
    );
    assert!(!shown.contains("Session defaults staged"));
    assert_eq!((&*app.input, app.cursor), ("draft text", 3));
}

#[tokio::test]
async fn models_settings_answer_inheritance_uses_staged_alias_without_carrying_effort() {
    let (_instance, server, backend, mut app) = list_tests::fixture().await;
    observe(&mut app, Mode::Prefer);
    app.input = "draft".into();
    for _ in 0..4 {
        input::handle_chat_key(
            &mut app,
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
        );
    }
    assert!(screen(&mut app).contains("Pending (prefer): reasoning high"));

    // The direct session-picker action is still available for legacy chat,
    // but with an observation it must not start backend model discovery.
    let secrets =
        chaz_core::security::SecretStore::new(server.registry().chaz_peer().clone()).await;
    handle_chat_action(
        ChatAction::OpenModelPicker {
            scope: ModelPickerScope::Session,
        },
        &mut app,
        &server,
        &backend,
        &secrets,
        &tokio::sync::mpsc::channel(1).0,
        &presentation::channel().0,
        &tokio::sync::mpsc::channel(1).0,
    );
    assert_eq!(app.mode, TuiMode::Settings(SettingsScope::Session));
    assert!(!app.model_picker_loading);
    let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
    let mut draw =
        |app: &mut App| list_tests::draw(&mut terminal, app, &server, &backend).join("\n");
    draw(&mut app);
    press(&mut app, KeyCode::Enter); // explicit quick, same effective alias
    assert!(draw(&mut app).contains("* Answer reasoning: high"));
    press(&mut app, KeyCode::Enter); // second: discard the old effort
    let shown = draw(&mut app);
    assert!(shown.contains("Answer alias: inherit (second)"), "{shown}");
    assert!(shown.contains("Answer reasoning: inherit"));
    for _ in 0..8 {
        press(&mut app, KeyCode::Down);
    }
    press(&mut app, KeyCode::Enter);
    let shown = screen(&mut app);
    assert!(shown.contains("Pending: inherit"));
    assert!(shown.contains("Session defaults staged locally · not applied · alias second"));
    assert!(shown.contains("Next default: reasoning high · alias quick · prefer b"));
    input::handle_chat_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!screen(&mut app).contains("Session defaults staged"));
    assert_eq!(app.input, "draft");
}

#[tokio::test]
async fn models_settings_stale_observations_and_modals_never_reach_legacy_picker() {
    let (_instance, server, backend, mut app) = list_tests::fixture().await;
    let db = app.active().session_db.clone();
    let before = db.snapshot().await.unwrap();
    let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
    let mut draw =
        |app: &mut App| list_tests::draw(&mut terminal, app, &server, &backend).join("\n");
    app.input = "keep this".into();
    app.cursor = 3;
    observe(&mut app, Mode::Require);
    open(&mut app);
    draw(&mut app);
    press(&mut app, KeyCode::Right);

    for change in [
        (
            "pin",
            (|obs: &mut Observation| obs.binding.pin = ID::from_bytes("new pin"))
                as fn(&mut Observation),
        ),
        ("intent", |obs| {
            obs.binding.intent_heads = [ID::from_bytes("new intent")].into()
        }),
        ("target", |obs| {
            obs.binding.agent = ID::from_bytes("same-name replacement")
        }),
    ] {
        press(&mut app, KeyCode::Enter);
        assert!(draw(&mut app).contains("* Default alias: quick"));
        refresh(&mut app, change.1);
        // The control has not been drawn for the new observation yet.
        press(&mut app, KeyCode::Enter);
        assert!(!draw(&mut app).contains("* Default alias"), "{}", change.0);
    }

    app.overlay = Some(Overlay::Help { scroll: 0 });
    press(&mut app, KeyCode::Enter);
    app.overlay = None;
    let (decision_tx, mut rx) = tokio::sync::oneshot::channel();
    app.install_approval(
        0,
        chaz_core::bridge::ApprovalExchange {
            info: chaz_core::tool::ToolApprovalInfo {
                name: "test".into(),
                arguments_display: "{}".into(),
                risk_level: chaz_core::tool::RiskLevel::Low,
            },
            decision_tx,
        },
    );
    press(&mut app, KeyCode::Enter);
    assert!(rx.try_recv().is_err());
    app.active_mut().pending_approval = None;
    assert!(!draw(&mut app).contains("* Default alias"));
    press(&mut app, KeyCode::Enter);
    refresh(&mut app, |obs| {
        obs.binding.session = ID::from_bytes("foreign Session")
    });
    press(&mut app, KeyCode::Enter);
    let shown = draw(&mut app);
    assert!(shown.contains("Scoped models unavailable"), "{shown}");
    assert!(!shown.contains("Session pin"));
    assert!(app.inference.pending.defaults.is_none());
    assert!(app.inference.models.is_none());

    observe(&mut app, Mode::Prefer);
    draw(&mut app);
    press(&mut app, KeyCode::Enter);
    assert!(draw(&mut app).contains("* Default alias: quick"));
    reconnect::disconnect(&mut app, "Fixture disconnected");
    press(&mut app, KeyCode::Enter);
    assert!(draw(&mut app).contains("Scoped models unavailable"));
    press(&mut app, KeyCode::Esc);
    assert_eq!((&*app.input, app.cursor), ("keep this", 3));
    assert_eq!(db.snapshot().await.unwrap(), before);

    app.backend_available = true;
    app.active_mut().live.unbound = false;
    open(&mut app);
    let shown = draw(&mut app);
    assert!(shown.contains("Session pin"), "{shown}");
    assert!(matches!(
        key(&mut app, KeyCode::Enter),
        input::SettingsKey::OpenModelPicker(None)
    ));
}
