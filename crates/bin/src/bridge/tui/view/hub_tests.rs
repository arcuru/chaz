//! Session hub and launch regressions: the hub is the base view, launch and
//! view-close never create or delete stored sessions, and drafts, scroll and
//! Settings callers survive navigation. Frames are drawn, not snapshotted.
use super::super::{
    App, ModelPickerScope, TuiMode, dispatch_model_selection, dispatch_picker_selection, input,
    launch_session, open_session_picker,
};
use super::list_tests::{draw, fixture, send_mouse};
use super::*;
use chaz_core::backends::ModelInfo;
use chaz_core::security::SecretStore;
use chaz_core::session::SessionIndex;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
use ratatui::{Terminal, backend::TestBackend};
use std::collections::HashSet;
use tokio::sync::mpsc;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

async fn session_ids(server: &Server) -> Vec<String> {
    let mut ids: Vec<_> = server
        .registry()
        .list_sessions()
        .await
        .unwrap()
        .into_iter()
        .map(|index| index.session_db_id)
        .collect();
    ids.sort();
    ids
}

fn frame(app: &mut App, server: &Arc<Server>, backend: &BackendManager, w: u16, h: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    let screen = draw(&mut terminal, app, server, backend).join("\n");
    println!("{w}x{h} {mode:?}:\n{screen}", mode = app.mode);
    screen
}

fn channels() -> (
    mpsc::Sender<super::super::TaggedApproval>,
    super::super::presentation::Sender,
) {
    (mpsc::channel(8).0, super::super::presentation::channel().0)
}

async fn settle(app: &mut App) {
    while app.operations.is_pending() {
        let done = tokio::time::timeout(std::time::Duration::from_secs(5), app.operations.recv())
            .await
            .unwrap()
            .unwrap();
        super::super::operations::apply(app, done);
    }
}

#[tokio::test]
async fn hub_launch_creates_nothing_and_is_a_safe_base_view() {
    let (_instance, server, backend, _) = fixture().await;
    let before = session_ids(&server).await;
    assert!(
        launch_session(&server, None, false)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        session_ids(&server).await,
        before,
        "plain launch created a session"
    );

    let mut app = App::hub(HashSet::new());
    open_session_picker(&mut app);
    assert!(app.tabs.is_empty());
    assert_eq!(app.mode, TuiMode::SessionPicker);

    // Loading, failed and empty are distinct and all keep New reachable.
    let loading = frame(&mut app, &server, &backend, 80, 24);
    assert!(loading.contains("+ New session"), "{loading}");
    assert!(loading.contains("Loading sessions…"), "{loading}");
    assert!(loading.contains("s peer settings"), "{loading}");
    assert!(loading.contains("Ctrl+C quit"), "{loading}");
    assert!(
        !loading.contains("Esc back"),
        "no conversation to go back to: {loading}"
    );
    app.retire_picker();
    app.session_picker_error = Some("store offline".into());
    let failed = frame(&mut app, &server, &backend, 80, 24);
    assert!(
        failed.contains("Failed to load sessions: store offline — Ctrl+P retries."),
        "{failed}"
    );
    assert!(!failed.contains("No saved sessions"), "{failed}");
    app.session_picker_error = None;
    let empty = frame(&mut app, &server, &backend, 80, 24);
    assert!(empty.contains("No saved sessions yet"), "{empty}");
    for (w, h) in [(80, 24), (120, 40), (40, 8)] {
        for state in ["empty", "loading", "error"] {
            app.session_catalog_loading = state == "loading";
            app.session_picker_error = (state == "error").then(|| "store offline".into());
            let screen = frame(&mut app, &server, &backend, w, h);
            assert!(screen.contains("New session"), "{w}x{h} {state}: {screen}");
            let message = match state {
                "loading" => "Loading sessions…",
                "error" => "Failed to load sessions:",
                _ => "No saved sessions yet",
            };
            assert!(screen.contains(message), "{w}x{h} {state}: {screen}");
            assert!(screen.lines().last().unwrap().contains("n new"));
        }
    }
    app.session_catalog_loading = false;
    app.session_picker_error = None;

    // The base hub cannot be dismissed into a nonexistent conversation.
    for code in [KeyCode::Esc, KeyCode::Up, KeyCode::Down] {
        assert!(input::handle_picker_key(&mut app, key(code)).is_none());
        assert_eq!(app.mode, TuiMode::SessionPicker);
    }
    app.ensure_view();
    assert_eq!(app.mode, TuiMode::SessionPicker);

    // Wheel and clicks over an empty hub never reach a missing transcript.
    let _ = frame(&mut app, &server, &backend, 80, 24);
    send_mouse(&mut app, MouseEventKind::ScrollDown, 10, 10);
    send_mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 70, 20);
    let new = app
        .click_regions
        .iter()
        .find(|r| matches!(r.target, super::super::ClickTarget::PickerNew))
        .copied()
        .unwrap();
    assert!(matches!(
        input::handle_mouse(
            &mut app,
            super::list_tests::mouse(MouseEventKind::Down(MouseButton::Left), new.x, new.y)
        ),
        Some(input::MouseOutcome::PickerOpenSelected)
    ));

    // Peer Settings returns to the tabless hub even below either size limit.
    for (w, h) in [(80, 24), (120, 40), (40, 8), (39, 8), (40, 7)] {
        assert!(input::handle_picker_key(&mut app, key(KeyCode::Char('s'))).is_none());
        assert_eq!(app.mode, TuiMode::Settings(SettingsScope::Peer));
        let screen = frame(&mut app, &server, &backend, w, h);
        let expected = if w < 40 || h < 8 {
            "Too small: need 40×8"
        } else {
            "Peer"
        };
        assert!(screen.contains(expected), "{w}x{h}: {screen}");
        send_mouse(&mut app, MouseEventKind::ScrollDown, 30, 5);
        super::list_tests::settings_key(&mut app, KeyCode::Down);
        super::list_tests::settings_key(&mut app, KeyCode::Esc);
        assert_eq!(app.mode, TuiMode::SessionPicker, "{w}x{h}");
        assert!(app.tabs.is_empty(), "{w}x{h}");
    }
    assert_eq!(session_ids(&server).await, before);
}

#[tokio::test]
async fn hub_frames_fit_supported_sizes_with_unicode_rows() {
    let (_instance, server, backend, _) = fixture().await;
    let mut app = App::hub(HashSet::new());
    super::super::apply_session_catalog(
        &mut app,
        vec![SessionIndex {
            session_db_id: "session-café".into(),
            source: Some("tui".into()),
            bridge: chaz_core::session::BridgeKind::Tui,
            created_at: None,
            status: chaz_core::session::SessionStatus::Active,
            name: Some("café 界 e\u{301}".into()),
        }],
    );
    // Synced metadata can bypass local write validation. Test the displayed
    // cells, including visible evidence of controls rather than silent removal.
    for (suffix, shown) in [("", ""), (" \u{202e}\u{1b}", " ��")] {
        app.session_list[0].name = Some(format!("café 界 e\u{301}{suffix}"));
        app.session_list[0].description = Some(format!("Résumé 界 e\u{301}{suffix}"));
        for (w, h) in [(80, 24), (120, 40), (40, 8)] {
            let screen = frame(&mut app, &server, &backend, w, h);
            // The frame helper includes the blank continuation cell of 界.
            assert!(
                screen.contains(&format!("\"café 界  é{shown}\"")),
                "{w}x{h}: {screen}"
            );
            assert!(
                screen.contains(&format!("Résumé 界  é{shown}")),
                "{w}x{h}: {screen}"
            );
            assert!(!screen.contains(['\u{202e}', '\u{1b}']), "{screen:?}");
            let lines: Vec<_> = screen.lines().collect();
            assert_eq!(lines.len(), h as usize);
            assert!(screen.contains("New session"), "{w}x{h}: {screen}");
            let footer = lines.last().unwrap();
            assert!(footer.contains("n new"), "{w}x{h} footer: {footer:?}");
            assert!(!footer.contains("Esc back"), "{w}x{h} footer: {footer:?}");
        }
    }
}

#[tokio::test]
async fn launch_creates_or_reopens_exactly_the_requested_session() {
    let (_instance, server, _backend, _) = fixture().await;
    let base = session_ids(&server).await;

    // Prompt-only: exactly one new, unnamed, TUI-origin session.
    let prompt_db = launch_session(&server, None, true).await.unwrap().unwrap();
    let prompt_id = prompt_db.root_id().to_string();
    let after_prompt = session_ids(&server).await;
    assert_eq!(after_prompt.len(), base.len() + 1);
    let row = server
        .registry()
        .list_sessions()
        .await
        .unwrap()
        .into_iter()
        .find(|index| index.session_db_id == prompt_id)
        .unwrap();
    assert_eq!(row.bridge, chaz_core::session::BridgeKind::Tui);
    assert_eq!(row.name, None, "no special name for a prompt session");

    // Absent name: created once and named; present name (with or without a
    // prompt): reopened, never duplicated.
    let work = launch_session(&server, Some("work"), false)
        .await
        .unwrap()
        .unwrap();
    let work_id = work.root_id().to_string();
    assert_eq!(
        server.registry().find_by_name("work").await.unwrap(),
        Some(work_id.clone())
    );
    let after_named = session_ids(&server).await;
    assert_eq!(after_named.len(), after_prompt.len() + 1);
    for prompt in [true, false] {
        let again = launch_session(&server, Some("work"), prompt)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(again.root_id().to_string(), work_id);
    }
    assert_eq!(session_ids(&server).await, after_named);

    // An ordinary session that happens to be called `tui` is just a session:
    // a hub launch neither reuses nor replaces it.
    let (_, tui) = server.registry().create_session(Some("tui")).await.unwrap();
    let tui_id = tui.root_id().to_string();
    server
        .registry()
        .set_session_name(&tui_id, "tui".into())
        .await
        .unwrap();
    let with_tui = session_ids(&server).await;
    assert!(
        launch_session(&server, None, false)
            .await
            .unwrap()
            .is_none()
    );
    let reopened = launch_session(&server, Some("tui"), false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reopened.root_id().to_string(), tui_id);
    assert_eq!(session_ids(&server).await, with_tui);

    // Failed authorization must not publish an alias. Construct a legacy stale
    // index entry directly to check that launch refuses to replace it.
    assert!(
        server
            .registry()
            .set_session_name("not-a-session", "ghost".into())
            .await
            .is_err()
    );
    assert!(
        server
            .registry()
            .find_by_name("ghost")
            .await
            .unwrap()
            .is_none()
    );
    let txn = server
        .registry()
        .chaz_group()
        .new_transaction()
        .await
        .unwrap();
    txn.get_store::<eidetica::store::DocStore>("session_names")
        .await
        .unwrap()
        .set_string("ghost", "not-a-session")
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let error = launch_session(&server, Some("ghost"), true)
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("Failed to open session 'ghost'"),
        "{error:#}"
    );
    assert_eq!(session_ids(&server).await, with_tui);
}

#[tokio::test]
async fn hub_inspection_reports_unavailable_for_reference_only_row() {
    use super::super::{apply_session_catalog, session_preview};

    let (_instance, server, backend, _) = fixture().await;
    let mut indices = server.registry().list_sessions().await.unwrap();
    let row = indices.first_mut().unwrap();
    let id = row.session_db_id.clone();
    row.source = Some("spawn:reference".into());
    let mut app = App::hub(HashSet::new());
    apply_session_catalog(&mut app, indices);
    app.picker_index = app
        .session_list
        .iter()
        .position(|row| row.session_db_id == id)
        .unwrap()
        + 1;
    session_preview::open(&mut app, &server);
    let details = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session_preview::receive(&mut app.overlay),
    )
    .await
    .unwrap();
    let Some(Overlay::SessionPreview(preview)) = &mut app.overlay else {
        panic!("inspection must stay open on read failure");
    };
    preview.finish(details);
    assert!(frame(&mut app, &server, &backend, 40, 8).contains("Session metadata unavailable"));
    input::handle_overlay_key(&mut app, key(KeyCode::Esc));
    assert!(app.overlay.is_none());
    assert_eq!(app.mode, TuiMode::SessionPicker);
    assert_eq!(app.picker_selection(), id);
    assert!(app.tabs.is_empty());
}

#[tokio::test]
async fn new_open_switch_and_close_preserve_sessions_drafts_and_scroll() {
    let (_instance, server, backend, _) = fixture().await;
    let existing = session_ids(&server).await;
    let (approval_tx, notify_tx) = channels();
    let mut app = App::hub(HashSet::new());
    open_session_picker(&mut app);

    // New creates and opens exactly one stored session.
    dispatch_picker_selection(
        "__new__".into(),
        &mut app,
        &server,
        &backend,
        &approval_tx,
        &notify_tx,
    );
    settle(&mut app).await;
    assert_eq!(app.mode, TuiMode::Chat);
    assert_eq!(app.tabs.len(), 1);
    let created = app.active().session_db_id.clone();
    let after_new = session_ids(&server).await;
    assert_eq!(after_new.len(), existing.len() + 1);
    assert!(after_new.contains(&created));

    for c in "draft-é界".chars() {
        input::handle_chat_key(&mut app, key(KeyCode::Char(c)));
    }
    input::handle_chat_key(&mut app, key(KeyCode::Left));
    let (draft, cursor) = (app.input.clone(), app.cursor);
    // Retain a valid scroll position: an empty transcript has no scrollback.
    app.active_mut().set_entries(
        (0..100)
            .map(|i| {
                super::transcript_tests::entry("user", &format!("history {i}"), EntryType::Message)
            })
            .collect(),
    );
    app.active_mut().scroll_offset = 5;

    // Hub → another stored session: a fresh composer there.
    open_session_picker(&mut app);
    assert!(!frame(&mut app, &server, &backend, 80, 24).contains("Ctrl+C quit · Esc"));
    assert!(input::handle_picker_key(&mut app, key(KeyCode::Esc)).is_none());
    assert_eq!(app.mode, TuiMode::Chat, "Esc returns to the live caller");
    assert_eq!((app.input.as_str(), app.cursor), (draft.as_str(), cursor));
    open_session_picker(&mut app);
    dispatch_picker_selection(
        existing[0].clone(),
        &mut app,
        &server,
        &backend,
        &approval_tx,
        &notify_tx,
    );
    settle(&mut app).await;
    assert_eq!(app.tabs.len(), 2);
    assert_eq!(app.active().session_db_id, existing[0]);
    assert!(app.input.is_empty());
    app.input = "second".into();
    app.cursor = 3;

    // Switching back restores the first view's draft, cursor and scroll.
    app.set_active_tab(0);
    assert_eq!((app.input.as_str(), app.cursor), (draft.as_str(), cursor));
    assert_eq!(app.active().scroll_offset, 5);
    // Plain PageUp/PageDown still scroll this view rather than switching tabs.
    input::handle_chat_key(&mut app, key(KeyCode::PageUp));
    assert_eq!(app.active().scroll_offset, 25);
    assert_eq!(app.active().session_db_id, created);
    input::handle_chat_key(&mut app, key(KeyCode::PageDown));
    assert_eq!(app.active().scroll_offset, 5);
    assert_eq!(app.active().session_db_id, created);
    assert_eq!((app.input.as_str(), app.cursor), (draft.as_str(), cursor));
    let screen = frame(&mut app, &server, &backend, 120, 40);
    assert!(screen.contains("Ctrl+S settings"), "{screen}");
    assert!(screen.contains("Ctrl+H/L tabs"), "{screen}");
    // Picking an already-open session focuses its view, not a duplicate.
    open_session_picker(&mut app);
    dispatch_picker_selection(
        existing[0].clone(),
        &mut app,
        &server,
        &backend,
        &approval_tx,
        &notify_tx,
    );
    settle(&mut app).await;
    assert_eq!(app.tabs.len(), 2);
    assert_eq!((app.input.as_str(), app.cursor), ("second", 3));

    // Session Settings round trip keeps the caller, scope and composer.
    app.set_active_tab(0);
    app.open_settings(SettingsScope::Session, TuiMode::Chat);
    let screen = frame(&mut app, &server, &backend, 80, 24);
    assert!(screen.contains("Session Settings"), "{screen}");
    super::list_tests::settings_key(&mut app, KeyCode::Esc);
    assert_eq!(app.mode, TuiMode::Chat);
    assert_eq!(app.active().session_db_id, created);
    assert_eq!((app.input.as_str(), app.cursor), (draft.as_str(), cursor));
    assert_eq!(app.active().scroll_offset, 5);

    // Closing views never deletes sessions; the last one lands on the hub.
    app.close_tab_at(app.active_tab);
    assert_eq!(app.active().session_db_id, existing[0]);
    assert_eq!((app.input.as_str(), app.cursor), ("second", 3));
    app.close_tab_at(app.active_tab);
    assert!(app.tabs.is_empty() && app.input.is_empty());
    app.ensure_view();
    assert_eq!(app.mode, TuiMode::SessionPicker);
    assert_eq!(session_ids(&server).await, after_new);
    let screen = frame(&mut app, &server, &backend, 80, 24);
    assert!(!screen.contains("Esc back"), "{screen}");

    // Reopen works and creates nothing.
    dispatch_picker_selection(
        created.clone(),
        &mut app,
        &server,
        &backend,
        &approval_tx,
        &notify_tx,
    );
    settle(&mut app).await;
    assert_eq!(app.mode, TuiMode::Chat);
    assert_eq!(app.active().session_db_id, created);
    assert_eq!(session_ids(&server).await, after_new);
}

#[tokio::test]
async fn hub_open_uses_the_selected_root_even_when_it_is_another_sessions_name() {
    use super::super::{apply_session_catalog, handle_chat_action};

    let (_instance, server, backend, fixture_app) = fixture().await;
    let a = fixture_app.active().session_db_id.clone();
    let (b, _) = server.registry().create_session(Some("tui")).await.unwrap();
    server
        .registry()
        .set_session_name(&b.0, a.clone())
        .await
        .unwrap();
    let rows = server.registry().list_sessions().await.unwrap();
    let before = session_ids(&server).await;
    let (approval, notify) = channels();
    let mut app = App::hub(HashSet::new());
    for mouse in [false, true] {
        for warm in [false, true] {
            open_session_picker(&mut app);
            apply_session_catalog(&mut app, rows.clone());
            let row = app
                .session_list
                .iter()
                .position(|row| row.session_db_id == a)
                .unwrap();
            let selected = if mouse {
                let _ = frame(&mut app, &server, &backend, 80, 24);
                let region = app.click_regions.iter().find(|r| {
                    matches!(r.target, super::super::ClickTarget::PickerSelect(i) if i == row)
                }).unwrap();
                let event = super::list_tests::mouse(
                    MouseEventKind::Down(MouseButton::Left),
                    region.x,
                    region.y,
                );
                assert!(input::handle_mouse(&mut app, event).is_none());
                assert!(matches!(
                    input::handle_mouse(&mut app, event),
                    Some(input::MouseOutcome::PickerOpenSelected)
                ));
                app.picker_selection()
            } else {
                for _ in 0..=row {
                    assert!(input::handle_picker_key(&mut app, key(KeyCode::Down)).is_none());
                }
                input::handle_picker_key(&mut app, key(KeyCode::Enter)).unwrap()
            };
            assert_eq!(selected, a);
            dispatch_picker_selection(selected, &mut app, &server, &backend, &approval, &notify);
            assert_eq!(
                app.operations.is_pending(),
                !warm,
                "warm focus must not reopen"
            );
            settle(&mut app).await;
            assert_eq!(app.mode, TuiMode::Chat);
            assert_eq!(app.tabs.len(), 1);
            assert_eq!(app.active().session_db_id, a, "mouse={mouse}, warm={warm}");
            if warm {
                assert_eq!((app.input.as_str(), app.cursor), ("A draft", 3));
            } else {
                app.input = "A draft".into();
                app.cursor = 3;
            }
        }

        if !mouse {
            app.close_tab_at(app.active_tab);
        }
    }

    assert!(!server.is_watching_session(&b.0).await);
    app.input = format!("/join {a}");
    app.cursor = app.input.len();
    let action = input::handle_chat_key(&mut app, key(KeyCode::Enter)).unwrap();
    let secrets = SecretStore::new(server.registry().chaz_peer().clone()).await;
    let models = mpsc::channel(8).0;
    handle_chat_action(
        action, &mut app, &server, &backend, &secrets, &approval, &notify, &models,
    );
    settle(&mut app).await;
    assert_eq!(
        app.active().session_db_id,
        b.0,
        "textual /join remains name-first"
    );
    assert_eq!(session_ids(&server).await, before);
}

#[tokio::test]
async fn hub_failures_stay_in_the_hub_and_peer_actions_need_no_conversation() {
    let (_instance, server, backend, fixture_app) = fixture().await;
    let a = fixture_app.active().session_db_id.clone();
    let (b, _) = server.registry().create_session(Some("tui")).await.unwrap();
    server
        .registry()
        .set_session_name(&b.0, a.clone())
        .await
        .unwrap();
    let rows = server.registry().list_sessions().await.unwrap();
    let before = session_ids(&server).await;
    fixture_app
        .active()
        .session_db
        .with_transaction(|txn| async move {
            txn.get_store::<eidetica::store::DocStore>("meta")
                .await?
                .set_string("agents", "not-json")
                .await
        })
        .await
        .unwrap();
    let (approval_tx, notify_tx) = channels();
    let mut app = App::hub(HashSet::new());
    open_session_picker(&mut app);
    super::super::apply_session_catalog(&mut app, rows);
    app.picker_index = app
        .session_list
        .iter()
        .position(|row| row.session_db_id == a)
        .unwrap()
        + 1;
    let selected = input::handle_picker_key(&mut app, key(KeyCode::Enter)).unwrap();
    dispatch_picker_selection(
        selected,
        &mut app,
        &server,
        &backend,
        &approval_tx,
        &notify_tx,
    );
    settle(&mut app).await;
    assert_eq!(app.mode, TuiMode::SessionPicker);
    assert!(app.tabs.is_empty());
    assert!(!server.is_watching_session(&a).await);
    assert!(!server.is_watching_session(&b.0).await);
    let notice = app.hub_notice.clone().expect("failure notice");
    assert!(notice.contains("Failed to switch session"), "{notice}");
    let screen = frame(&mut app, &server, &backend, 80, 24);
    assert!(screen.contains("Failed to switch session"), "{screen}");
    input::handle_picker_key(&mut app, key(KeyCode::Down));
    assert!(app.hub_notice.is_none(), "next hub key clears the notice");
    assert_eq!(session_ids(&server).await, before);

    // An agent-global model edit from Peer Settings dispatches without a
    // session and reports where the user is.
    app.open_settings(SettingsScope::Peer, TuiMode::SessionPicker);
    app.model_picker_scope = ModelPickerScope::AgentGlobal("nobody".into());
    app.model_picker_caller = app.mode;
    app.mode = TuiMode::ModelPicker;
    let _ = frame(&mut app, &server, &backend, 80, 24);
    app.ensure_view();
    assert_eq!(app.mode, TuiMode::ModelPicker);
    dispatch_model_selection(
        "stub".into(),
        &mut app,
        &server,
        &backend,
        &SecretStore::new(server.registry().chaz_peer().clone()).await,
        &approval_tx,
        &notify_tx,
    );
    settle(&mut app).await;
    assert_eq!(app.mode, TuiMode::Settings(SettingsScope::Peer));
    let status = app.settings_status.clone().unwrap_or_default();
    assert!(
        status.contains("No hosted agent matches 'nobody'"),
        "{status}"
    );
    assert!(app.tabs.is_empty());
    assert_eq!(session_ids(&server).await, before);
}

#[tokio::test]
async fn hub_peer_model_picker_with_models_and_no_pin_needs_no_tab() {
    let (_instance, server, backend, _) = fixture().await;
    let mut app = App::hub(HashSet::new());
    app.open_settings(SettingsScope::Peer, TuiMode::SessionPicker);
    app.seed_model_picker(
        &backend,
        None,
        ModelPickerScope::AgentGlobal("agent-00".into()),
    );
    app.rebuild_model_list(vec![ModelInfo {
        id: "stub-model".into(),
        ..Default::default()
    }]);
    app.model_picker_caller = app.mode;
    app.mode = TuiMode::ModelPicker;
    for (w, h) in [(80, 24), (120, 40), (40, 8)] {
        let screen = frame(&mut app, &server, &backend, w, h);
        assert!(
            screen.contains("Pick model — agent-00"),
            "{w}x{h}: {screen}"
        );
        if w >= 80 {
            assert!(screen.contains("stub-model"), "{w}x{h}: {screen}");
        }
        assert_eq!(app.model_picker_selection().as_deref(), Some("stub-model"));
        assert!(
            !screen.contains("(current)"),
            "no model is pinned: {screen}"
        );
    }
    input::handle_model_picker_key(&mut app, key(KeyCode::Esc));
    assert_eq!(app.mode, TuiMode::Settings(SettingsScope::Peer));
    super::list_tests::settings_key(&mut app, KeyCode::Esc);
    assert_eq!(app.mode, TuiMode::SessionPicker);
    assert!(app.tabs.is_empty());
}

#[tokio::test]
async fn hub_tab_cycle_cannot_change_settings_or_switcher_caller() {
    let (_instance, server, backend, mut app) = fixture().await;
    let first = app.active().session_db_id.clone();
    let (_, db) = server.registry().create_session(Some("tui")).await.unwrap();
    let id = db.root_id().to_string();
    let tab = super::super::build_tab(&server, &backend, db, id)
        .await
        .unwrap();
    app.push_tab(tab);
    app.set_active_tab(0);
    app.input = "first draft".into();
    app.cursor = 4;
    app.active_mut().scroll_offset = 7;
    for mode in [
        TuiMode::SessionPicker,
        TuiMode::Settings(SettingsScope::Session),
        TuiMode::Settings(SettingsScope::Peer),
        TuiMode::ModelPicker,
    ] {
        app.mode = mode;
        for direction in [-1, 1] {
            super::super::cycle_tab(&mut app, direction);
            assert_eq!(
                app.active().session_db_id,
                first,
                "caller changed in {mode:?}"
            );
            assert_eq!((app.input.as_str(), app.cursor), ("first draft", 4));
            assert_eq!(app.active().scroll_offset, 7);
        }
    }
    app.mode = TuiMode::Chat;
    super::super::cycle_tab(&mut app, 1);
    assert_ne!(app.active().session_db_id, first);
    super::super::cycle_tab(&mut app, -1);
    assert_eq!(app.active().session_db_id, first);
    assert_eq!((app.input.as_str(), app.cursor), ("first draft", 4));
}

#[tokio::test]
async fn hub_return_from_settings_rebinds_the_picker_and_rejects_retired_delivery() {
    use super::super::components::Watches;
    let (_instance, server, backend, _) = fixture().await;
    let mut app = App::hub(HashSet::new());
    let mut watches = Watches::new();
    open_session_picker(&mut app);
    watches.sync_picker(&mut app, &server);
    let retired = tokio::time::timeout(std::time::Duration::from_secs(3), watches.next())
        .await
        .unwrap();
    app.open_settings(SettingsScope::Peer, TuiMode::SessionPicker);
    watches.retire_picker_if_hidden(&mut app);
    app.close_settings();
    watches.sync_picker(&mut app, &server);
    watches.apply(&mut app, &server, &backend, retired);
    assert!(app.session_list.is_empty());
    let loading = frame(&mut app, &server, &backend, 80, 24);
    assert!(loading.contains("Loading sessions…"), "{loading}");
    let load = tokio::time::timeout(std::time::Duration::from_secs(3), watches.next())
        .await
        .unwrap();
    watches.apply(&mut app, &server, &backend, load);
    assert_eq!(app.session_list.len(), session_ids(&server).await.len());
    assert!(!app.session_list.is_empty());
    watches.shutdown().await;
}

#[tokio::test]
async fn description_edit_updates_picker_through_the_watched_session() {
    use super::super::{
        ChatAction, apply_session_catalog, handle_chat_action, presentation, refresh,
    };
    use chaz_core::commands::Command;

    let (_instance, server, backend, _) = fixture().await;
    let (approval_tx, _) = channels();
    let (notify_tx, wake) = presentation::channel();
    let models_tx = mpsc::channel(8).0;
    let secrets = SecretStore::new(server.registry().chaz_peer().clone()).await;
    let mut app = App::hub(HashSet::new());
    open_session_picker(&mut app);
    dispatch_picker_selection(
        "__new__".into(),
        &mut app,
        &server,
        &backend,
        &approval_tx,
        &notify_tx,
    );
    settle(&mut app).await;
    let id = app.active().session_db_id.clone();
    server
        .registry()
        .set_session_name(&id, "planning".into())
        .await
        .unwrap();

    // Seed the picker index. Only the watched session owns the loaded metadata.
    let index = server
        .registry()
        .list_sessions()
        .await
        .unwrap()
        .into_iter()
        .find(|index| index.session_db_id == id)
        .unwrap();
    apply_session_catalog(&mut app, vec![index]);
    assert_eq!(app.session_list[0].description, None);
    app.mode = TuiMode::Chat;

    let run = async |app: &mut App, cmd: Command| {
        handle_chat_action(
            ChatAction::Dispatch(cmd),
            app,
            &server,
            &backend,
            &secrets,
            &approval_tx,
            &notify_tx,
            &models_tx,
        );
        settle(app).await;
    };
    let observe = async |app: &mut App, expected: Option<&str>| {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                presentation::apply_latest(app, |app, idx| {
                    refresh::derive_tab(app, &server, &backend, idx);
                });
                if app.session_list[0].description.as_deref() == expected {
                    break;
                }
                wake.notified().await;
            }
        })
        .await
        .unwrap();
    };
    let canonical = async || {
        let (_, db) = server.registry().open_session(&id).await.unwrap();
        chaz_core::session::try_read_meta_from_db(&db)
            .await
            .unwrap()
    };

    run(
        &mut app,
        Command::DescribeSession("Q3 budget with finance".into()),
    )
    .await;
    assert_eq!(
        app.session_list[0].description, None,
        "completion is not persisted display authority"
    );
    observe(&mut app, Some("Q3 budget with finance")).await;
    // The GUI applies the watched projection in place, with no catalog reload.
    assert!(!app.session_catalog_loading);
    assert_eq!(
        app.session_list[0].description.as_deref(),
        Some("Q3 budget with finance")
    );
    assert_eq!(app.session_list[0].name.as_deref(), Some("planning"));
    let meta = canonical().await;
    assert_eq!(meta.description.as_deref(), Some("Q3 budget with finance"));
    assert_eq!(meta.name.as_deref(), Some("planning"));
    assert!(
        app.active()
            .entries
            .iter()
            .any(|e| e.content == "Session description set: Q3 budget with finance")
    );

    open_session_picker(&mut app);
    let screen = frame(&mut app, &server, &backend, 80, 24);
    assert!(screen.contains("\"planning\""), "{screen}");
    assert!(screen.contains("    Q3 budget with finance"), "{screen}");
    // A narrow pane truncates the description line rather than wrapping it.
    let narrow = frame(&mut app, &server, &backend, 20, 8);
    assert!(narrow.contains("    Q3 budget wit…│"), "{narrow}");
    app.mode = TuiMode::Chat;

    // A refused edit leaves both the cached row and stored value unchanged.
    run(&mut app, Command::DescribeSession("two\nlines".into())).await;
    assert_eq!(
        app.session_list[0].description.as_deref(),
        Some("Q3 budget with finance")
    );
    assert_eq!(
        canonical().await.description.as_deref(),
        Some("Q3 budget with finance")
    );

    run(&mut app, Command::ClearSessionDescription).await;
    assert_eq!(
        app.session_list[0].description.as_deref(),
        Some("Q3 budget with finance")
    );
    observe(&mut app, None).await;
    assert_eq!(app.session_list[0].description, None);
    assert_eq!(app.session_list[0].name.as_deref(), Some("planning"));
    let meta = canonical().await;
    assert_eq!(meta.description, None);
    assert_eq!(meta.name.as_deref(), Some("planning"));
    open_session_picker(&mut app);
    let screen = frame(&mut app, &server, &backend, 80, 24);
    assert!(!screen.contains("Q3 budget"), "{screen}");
    app.mode = TuiMode::Chat;

    // Double-width text is clipped by terminal cells and still shows the ellipsis.
    let description = "界".repeat(12);
    run(&mut app, Command::DescribeSession(description.clone())).await;
    observe(&mut app, Some(&description)).await;
    open_session_picker(&mut app);
    let narrow = frame(&mut app, &server, &backend, 20, 8);
    let line = narrow.lines().find(|l| l.contains('界')).expect(&narrow);
    assert!(line.contains('…') && line.ends_with('│'), "{narrow}");
}

#[tokio::test]
async fn session_shortcuts_create_focus_and_retain_the_previous_conversation() {
    use super::super::{ChatAction, Command, handle_chat_action, show_system_msg};

    let (_instance, server, backend, mut app) = fixture().await;
    let (approval, notify) = channels();
    let (models, _) = mpsc::channel(4);
    let secrets = SecretStore::new(server.registry().chaz_peer().clone()).await;
    let original_id = app.active().session_db_id.clone();
    show_system_msg(&mut app, "retained transcript".into());
    app.input = "unsent draft".into();
    app.cursor = 4;
    app.active_mut().scroll_offset = 5;
    let before = session_ids(&server).await;
    let new_key = KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL);
    app.overlay = Some(super::super::Overlay::Help { scroll: 0 });
    assert!(matches!(
        input::handle_overlay_key(&mut app, new_key),
        input::OverlayKey::Consumed
    ));
    assert!(app.overlay.is_some());
    assert_eq!(session_ids(&server).await, before);
    app.overlay = None;
    let action = input::handle_chat_key(&mut app, new_key).unwrap();
    assert!(matches!(
        action,
        ChatAction::Dispatch(Command::NewSession(None))
    ));
    assert!(!app.active().expand_all && !app.active().live.expand_thinking);
    handle_chat_action(
        action, &mut app, &server, &backend, &secrets, &approval, &notify, &models,
    );
    settle(&mut app).await;
    assert_eq!(app.mode, TuiMode::Chat);
    assert_eq!(app.tabs.len(), 2);
    assert_eq!(app.active_tab, 1);
    assert_ne!(app.active().session_db_id, original_id);
    assert!(app.input.is_empty());
    assert_eq!(session_ids(&server).await.len(), before.len() + 1);
    let screen = frame(&mut app, &server, &backend, 160, 30);
    assert!(screen.contains("Ctrl+N new"), "{screen}");
    assert!(!screen.contains("retained transcript"), "{screen}");
    super::super::cycle_tab(&mut app, -1);
    assert_eq!(app.active().session_db_id, original_id);
    assert_eq!((app.input.as_str(), app.cursor), ("unsent draft", 4));
    assert_eq!(app.active().scroll_offset, 5);
    let entries = app.active().entries.clone();
    app.active_mut().scroll_offset = 0;
    assert!(frame(&mut app, &server, &backend, 160, 30).contains("retained transcript"));

    let expand_key = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
    for expanded in [true, false] {
        assert!(input::handle_chat_key(&mut app, expand_key).is_none());
        assert_eq!(app.active().expand_all, expanded);
        let old_key = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert!(input::handle_chat_key(&mut app, old_key).is_none());
        assert_eq!(
            app.active().expand_all,
            expanded,
            "Ctrl+R still toggles expansion"
        );
        let screen = frame(&mut app, &server, &backend, 160, 30);
        assert_eq!(screen.contains(" | EXP"), expanded, "{screen}");
    }
    assert_eq!(app.active().entries.len(), entries.len());
    assert_eq!(app.active().entries[0].content, entries[0].content);
    assert_eq!((app.input.as_str(), app.cursor), ("unsent draft", 4));

    app.mode = TuiMode::SessionPicker;
    let thinking_key = KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL);
    assert!(input::handle_picker_key(&mut app, thinking_key).is_none());
    let selected = input::handle_picker_key(&mut app, new_key).unwrap();
    assert_eq!(selected, "__new__");
    dispatch_picker_selection(selected, &mut app, &server, &backend, &approval, &notify);
    settle(&mut app).await;
    assert_eq!(app.mode, TuiMode::Chat);
    assert_eq!(app.tabs.len(), 3);
    assert_eq!(app.active_tab, 2);
    assert_eq!(session_ids(&server).await.len(), before.len() + 2);
}

#[tokio::test]
async fn expand_toggle_is_session_local() {
    use super::super::handle_chat_action;

    let (_instance, server, backend, mut app) = fixture().await;
    let (approval, notify) = channels();
    let (models, _) = mpsc::channel(4);
    let secrets = SecretStore::new(server.registry().chaz_peer().clone()).await;

    // A second session in its own tab.
    let new_key = KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL);
    let action = input::handle_chat_key(&mut app, new_key).unwrap();
    handle_chat_action(
        action, &mut app, &server, &backend, &secrets, &approval, &notify, &models,
    );
    settle(&mut app).await;
    assert_eq!(app.tabs.len(), 2);

    // Toggling Ctrl+O in the active (second) session expands only that tab.
    let expand_key = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
    assert!(input::handle_chat_key(&mut app, expand_key).is_none());
    assert!(app.active().expand_all);
    assert!(
        !app.tabs[0].expand_all,
        "first session must keep its own default"
    );
    assert!(frame(&mut app, &server, &backend, 160, 30).contains(" | EXP"));

    // The first session is unchanged when it becomes the active one: no EXP
    // indicator, and toggling it does not disturb the second session.
    super::super::cycle_tab(&mut app, -1);
    assert!(!frame(&mut app, &server, &backend, 160, 30).contains(" | EXP"));
    assert!(input::handle_chat_key(&mut app, expand_key).is_none());
    assert!(app.active().expand_all);
    assert!(app.tabs[1].expand_all, "second session keeps its expansion");

    // `/expand` is per-session too: submitting it in the first session
    // collapses that tab only, leaving the second session expanded.
    app.input = "/expand".into();
    assert!(input::handle_chat_key(&mut app, key(KeyCode::Enter)).is_none());
    assert!(!app.active().expand_all);
    assert!(app.tabs[1].expand_all, "second session keeps its expansion");
}

#[tokio::test]
async fn session_shortcuts_respect_modes_and_modals() {
    use super::super::{SettingsPrompt, SettingsPromptIntent};

    let (_instance, server, backend, mut app) = fixture().await;
    let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
    let tab_count = app.tabs.len();
    for overlay in [
        Overlay::Help { scroll: 0 },
        Overlay::RenamePrompt {
            session_db_id: app.active().session_db_id.clone(),
            title: "Rename".into(),
            input: "draft".into(),
            cursor: 5,
        },
    ] {
        app.overlay = Some(overlay);
        for c in ['n', 't', 'r', 'o'] {
            assert!(matches!(
                input::handle_overlay_key(&mut app, ctrl(c)),
                input::OverlayKey::Consumed
            ));
        }
        assert!(app.overlay.is_some());
        assert!(!app.active().expand_all);
        if let Some(Overlay::RenamePrompt { input, .. }) = &app.overlay {
            assert_eq!(input, "draft");
        }
    }
    app.overlay = None;
    let (decision_tx, mut decision_rx) = tokio::sync::oneshot::channel();
    app.active_mut().pending_approval = Some(chaz_core::bridge::ApprovalExchange {
        info: chaz_core::tool::ToolApprovalInfo {
            name: "test".into(),
            arguments_display: "{}".into(),
            risk_level: chaz_core::tool::RiskLevel::High,
        },
        decision_tx,
    });
    for c in ['t', 'r', 'o'] {
        assert!(input::handle_chat_key(&mut app, ctrl(c)).is_none());
        assert!(app.has_pending_approval());
    }
    assert!(!app.active().expand_all);
    assert!(decision_rx.try_recv().is_err());
    app.active_mut().pending_approval = None;

    app.mode = TuiMode::ModelPicker;
    app.model_picker_loading = false;
    assert!(matches!(
        input::handle_model_picker_key(&mut app, ctrl('r')),
        input::ModelPickerKey::Refresh
    ));
    for c in ['t', 'o'] {
        assert!(matches!(
            input::handle_model_picker_key(&mut app, ctrl(c)),
            input::ModelPickerKey::None
        ));
    }
    assert!(app.model_search.is_empty());

    app.open_settings(SettingsScope::Peer, TuiMode::SessionPicker);
    frame(&mut app, &server, &backend, 120, 40);
    assert!(matches!(
        input::handle_settings_key(&mut app, key(KeyCode::Char('r')), SettingsScope::Peer),
        input::SettingsKey::OpenAgentDiff { .. }
    ));
    app.settings_prompt = Some(SettingsPrompt {
        label: "Add default".into(),
        input: "draft".into(),
        cursor: 5,
        intent: SettingsPromptIntent::AddPeerDefault,
    });
    for c in ['n', 't', 'r', 'o'] {
        assert!(matches!(
            input::handle_settings_key(&mut app, ctrl(c), SettingsScope::Peer),
            input::SettingsKey::None
        ));
    }
    assert_eq!(app.settings_prompt.as_ref().unwrap().input, "draft");
    assert_eq!(app.tabs.len(), tab_count);
    input::handle_settings_key(&mut app, key(KeyCode::Char('r')), SettingsScope::Peer);
    assert_eq!(app.settings_prompt.as_ref().unwrap().input, "draftr");
    app.settings_prompt = None;

    app.mode = TuiMode::SessionPicker;
    super::super::apply_session_catalog(&mut app, server.registry().list_sessions().await.unwrap());
    app.picker_index = 1;
    for c in ['r', 'o'] {
        assert!(input::handle_picker_key(&mut app, ctrl(c)).is_none());
        assert!(app.overlay.is_none());
    }
    input::handle_picker_key(&mut app, key(KeyCode::Char('r')));
    assert!(matches!(app.overlay, Some(Overlay::RenamePrompt { .. })));
    assert_eq!(app.tabs.len(), 1);
    assert!(!app.active().expand_all);
    assert!(
        input::command_catalog()
            .iter()
            .any(|(cmd, hint)| *cmd == "/expand" && hint.contains("Ctrl+O"))
    );
}

#[tokio::test]
async fn worker_hub_open_is_inspection_only_and_preserves_parent_draft() {
    use super::super::{ChatAction, Command, handle_chat_action};
    let (_instance, server, backend, mut app) = fixture().await;
    let parent = app.active().session_db_id.clone();
    app.input = "retained parent draft".into();
    app.cursor = app.input.len();
    let (id, child) = server
        .registry()
        .create_child_session(&parent, Some("spawn:legacy-worker"))
        .await
        .unwrap();
    let mut session = chaz_core::session::Session::try_new(id.clone(), child.clone())
        .await
        .unwrap();
    session
        .add_entry(chaz_core::session::SessionEntry {
            sender: "submitter".into(),
            content: "original Worker assignment".into(),
            timestamp: chrono::Utc::now(),
            entry_type: chaz_core::session::EntryType::Directive,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    let before = child.snapshot().await.unwrap();
    let (approval, notify) = channels();
    let models = mpsc::channel(8).0;
    let secrets = SecretStore::new(server.registry().chaz_peer().clone()).await;
    open_session_picker(&mut app);
    dispatch_picker_selection(
        id.0.clone(),
        &mut app,
        &server,
        &backend,
        &approval,
        &notify,
    );
    settle(&mut app).await;
    assert!(app.active().live.worker_observer);
    assert!(!server.is_watching_session(&id.0).await);
    assert!(server.runtime_owner_of(&id.0).is_none());
    for size in [(80, 24), (40, 12)] {
        let screen = frame(&mut app, &server, &backend, size.0, size.1);
        assert!(screen.contains("Worker transcript"), "{screen}");
        assert!(
            screen.contains("original") && screen.contains("Worker assignment"),
            "{screen}"
        );
        assert!(
            !screen.contains(" > "),
            "inspector has a composer: {screen}"
        );
    }
    for code in [KeyCode::Char('x'), KeyCode::Enter, KeyCode::Char('/')] {
        assert!(input::handle_chat_key(&mut app, key(code)).is_none());
    }
    assert_eq!(
        app.input, "/",
        "observer accepts only a navigation command, not message text"
    );
    input::handle_chat_key(&mut app, key(KeyCode::Esc));
    assert!(app.input.is_empty());
    for action in [
        ChatAction::SendMessage("must not execute".into()),
        ChatAction::Dispatch(Command::Stop),
        ChatAction::Dispatch(Command::RetryInterrupted("unknown".into())),
        ChatAction::OpenSettings(SettingsScope::Session),
    ] {
        handle_chat_action(
            action, &mut app, &server, &backend, &secrets, &approval, &notify, &models,
        );
        assert!(!app.operations.is_pending());
    }
    assert_eq!(child.snapshot().await.unwrap(), before);
    app.close_tab_at(app.active_tab);
    handle_chat_action(
        ChatAction::Dispatch(Command::SwitchSession(id.0.clone())),
        &mut app,
        &server,
        &backend,
        &secrets,
        &approval,
        &notify,
        &models,
    );
    settle(&mut app).await;
    assert_eq!(app.active().session_db_id, id.0);
    assert!(app.active().live.worker_observer);
    assert!(!server.is_watching_session(&id.0).await);
    assert!(server.runtime_owner_of(&id.0).is_none());
    assert_eq!(child.snapshot().await.unwrap(), before);
    app.set_active_tab(0);
    assert_eq!(app.active().session_db_id, parent);
    assert_eq!(app.input, "retained parent draft");
}

#[tokio::test]
async fn worker_parent_observer_rebind_never_installs_an_ordinary_session_watcher() {
    let (_instance, server, backend, mut app) = fixture().await;
    let id = app.active().session_db_id.clone();
    let before = app.active().session_db.snapshot().await.unwrap();
    app.active_mut().live.worker_observer = true; // Ordinary parent opened by navigation.
    app.active_mut().live.rebind_needed = true;
    assert!(
        !server.is_watching_session(&id).await,
        "positive unregistered control"
    );
    let (approval, notify) = channels();
    let (tx, mut rx) = mpsc::channel(8);
    super::super::reconnect::request_tabs(&mut app, &server, &backend, &approval, &notify, &tx);
    let super::super::reconnect::ResultMessage::Tab { ticket, reopened } = rx.recv().await.unwrap()
    else {
        panic!("expected rebind");
    };
    super::super::reconnect::apply_retry(&mut app, ticket, *reopened);
    assert!(app.active().live.observation.is_some());
    assert!(!app.active().live.rebind_needed);
    assert!(
        !server.is_watching_session(&id).await,
        "inspection-only parent acquired an ordinary watcher during rebind"
    );
    assert!(server.runtime_owner_of(&id).is_none());
    assert_eq!(app.active().session_db.snapshot().await.unwrap(), before);
}

#[tokio::test]
async fn worker_inspector_navigation_errors_and_unavailable_anchor_are_visible() {
    let (_instance, server, backend, mut app) = fixture().await;
    app.active_mut().live.worker_observer = true;
    app.operations.notice = Some("navigation denied; read failed; cached data retained".into());
    let screen = frame(&mut app, &server, &backend, 140, 24);
    assert!(
        screen.contains("navigation denied"),
        "operation indicator must show current refusal: {screen}"
    );
    app.operations.notice = None;
    app.active_mut().live.input_feedback = "Parent opened; exact spawning item unavailable".into();
    let screen = frame(&mut app, &server, &backend, 140, 24);
    assert!(
        screen.contains("exact spawning item unavailable"),
        "fallback navigation feedback is hidden: {screen}"
    );
}
