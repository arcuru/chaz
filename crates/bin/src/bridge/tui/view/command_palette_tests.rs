use super::super::{command_palette, input, presentation};
use super::list_tests::{draw, fixture, send_mouse};
use super::*;
use chaz_core::security::SecretStore;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
use ratatui::{Terminal, backend::TestBackend};
use tokio::sync::mpsc;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

fn query(app: &mut App, text: &str) {
    for c in text.chars() {
        assert!(matches!(
            input::handle_overlay_key(app, key(KeyCode::Char(c))),
            input::OverlayKey::Consumed
        ));
    }
}

#[tokio::test]
async fn command_palette_no_match_recovers_and_dispatches_fuzzy_selection() {
    let (_instance, server, backend, mut app) = fixture().await;
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    app.input = "Ship Friday".into();
    app.cursor = 5;
    assert!(command_palette::handle_shortcut(&mut app, ctrl('p')));
    query(&mut app, "zxqv");
    let screen = draw(&mut terminal, &mut app, &server, &backend).join("\n");
    assert!(
        screen.contains("Command palette") && screen.contains("(no matches)"),
        "{screen}"
    );
    assert!(matches!(
        input::handle_overlay_key(&mut app, key(KeyCode::Enter)),
        input::OverlayKey::Consumed
    ));
    input::handle_overlay_key(&mut app, ctrl('u'));
    input::handle_paste(&mut app, "XPND\nTLS\x1b".into());
    assert!(!app.active().expand_all, "paste must not dispatch");
    let screen = draw(&mut terminal, &mut app, &server, &backend).join("\n");
    assert!(screen.contains("> Expand tools · Ctrl+O"), "{screen}");
    let input::OverlayKey::Palette(action) =
        input::handle_overlay_key(&mut app, key(KeyCode::Enter))
    else {
        panic!("filtered Enter did not select an action");
    };
    let secrets = SecretStore::new(server.registry().chaz_peer().clone()).await;
    let approvals = mpsc::channel(1).0;
    let notify = presentation::channel().0;
    let models = mpsc::channel(1).0;
    let dispatch = |action, app: &mut App| {
        command_palette::dispatch(
            action, app, &server, &backend, &secrets, &approvals, &notify, &models,
        );
    };
    dispatch(action, &mut app);
    assert!(app.active().expand_all);
    assert!(app.overlay.is_none());

    // The same Enter path opens a real Settings destination, not a slash draft.
    command_palette::handle_shortcut(&mut app, ctrl('k'));
    query(&mut app, "peer backnds");
    draw(&mut terminal, &mut app, &server, &backend);
    let input::OverlayKey::Palette(action) =
        input::handle_overlay_key(&mut app, key(KeyCode::Enter))
    else {
        panic!("peer page was not selectable");
    };
    dispatch(action, &mut app);
    let screen = draw(&mut terminal, &mut app, &server, &backend).join("\n");
    assert!(
        screen.contains("Peer Settings") && screen.contains("> Backends"),
        "{screen}"
    );
    app.close_settings();
    assert_eq!(app.mode, TuiMode::Chat);
    assert_eq!((&*app.input, app.cursor), ("Ship Friday", 5));
}

#[tokio::test]
async fn command_palette_mouse_selection_and_cancel_do_not_reach_chat() {
    let (_instance, server, backend, mut app) = fixture().await;
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    app.input = "/mo".into();
    app.cursor = app.input.len();
    input::recompute_completion(&mut app);
    assert!(app.completion.is_some());
    assert!(command_palette::handle_shortcut(&mut app, ctrl('k')));
    assert!(app.overlay.is_none());
    input::handle_chat_key(&mut app, key(KeyCode::Esc));
    assert!(app.completion.is_none() && !app.should_quit);

    assert!(command_palette::handle_shortcut(&mut app, ctrl('k')));
    let rows = draw(&mut terminal, &mut app, &server, &backend);
    let model_row = rows
        .iter()
        .position(|row| row.contains("Open model picker"))
        .unwrap();
    send_mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        10,
        model_row as u16,
    );
    let screen = draw(&mut terminal, &mut app, &server, &backend).join("\n");
    assert!(screen.contains("> Open model picker"), "{screen}");
    assert_eq!(
        app.mode,
        TuiMode::Chat,
        "click selects but does not run the action"
    );
    assert!(matches!(
        input::handle_overlay_key(&mut app, key(KeyCode::Esc)),
        input::OverlayKey::Consumed
    ));
    assert!(app.overlay.is_none() && !app.should_quit);
    assert_eq!((&*app.input, app.cursor), ("/mo", 3));
}
