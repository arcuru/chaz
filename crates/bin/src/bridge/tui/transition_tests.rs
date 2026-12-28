//! Ordered UI transitions against disposable, non-executing backend state.
use super::*;
use chaz_core::server::{BuildOptions, BuiltServer, McpReadiness};
use eidetica::{Instance, NewAccount, backend::database::InMemory};
use tokio::sync::oneshot;

fn steering_backend(port: u16) -> Vec<chaz_core::config::Backend> {
    serde_yaml::from_str(&format!("- type: openaicompatible\n  api_base: http://127.0.0.1:{port}/v1\n  api_key: offline-fixture\n  models: [{{name: stub}}]\n  max_retries: 0\n  request_timeout: 15\n")).unwrap()
}

pub(super) async fn runtime(dir: &std::path::Path) -> BuiltServer {
    runtime_with_stub(dir, None).await
}

async fn runtime_with_stub(dir: &std::path::Path, stub_port: Option<u16>) -> BuiltServer {
    let (instance, mut user) = Instance::create_backend(
        Box::new(InMemory::new()),
        NewAccount::with_password("ui-transitions", "test-password"),
    )
    .await
    .unwrap();
    for name in ["a", "b", "c"] {
        chaz_core::agent_db::ensure_agent_db(&mut user, name)
            .await
            .unwrap();
    }
    let mut config: Config = serde_yaml::from_str(&format!(
        r#"execution: client
state_dir: {0}
eidetica:
  connection: sqlite://{0}/unused.db
  login:
    username: ui-transitions
    password: test-password
default_agents: [a, b]
"#,
        dir.display()
    ))
    .unwrap();
    if let Some(port) = stub_port {
        config.execution = Some(chaz_core::config::ExecutionRole::Executor);
        config.backends = Some(steering_backend(port));
    }
    chaz_core::server::build(
        &mut config,
        instance,
        user,
        BuildOptions {
            config_path: dir.join("config.yaml"),
            run_routine_engine: false,
            run_agent_loop: stub_port.is_some(),
            extra_auto_approved_tools: Vec::new(),
            mcp_readiness: McpReadiness::Deferred,
            targeted_session: None,
            strict_targeted_session_name: false,
        },
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn queued_defaults_add_then_delete_and_move_preserve_identity_and_order() {
    let dir = tempfile::tempdir().unwrap();
    let built = runtime(dir.path()).await;
    let server = &built.server;
    let backend = BackendManager::new(&None, built.secret_store.clone());
    let (approval, _) = mpsc::channel(8);
    let (notify, _) = presentation::channel();
    let (models, _) = mpsc::channel(4);
    let mut observations = Vec::new();
    for reorder in [false, true] {
        server.set_default_agents(vec!["a".into(), "b".into()]);
        let mut app = App::hub(HashSet::new());
        app.open_settings(SettingsScope::Peer, TuiMode::SessionPicker);
        app.peer_settings_index = PeerSettingsCategory::ALL
            .iter()
            .position(|c| matches!(c, PeerSettingsCategory::Defaults))
            .unwrap();
        app.peer_defaults = server.default_agents();
        let (release, gate) = oneshot::channel();
        operations::submit(&mut app, true, None, async move {
            gate.await.unwrap();
            Ok(operations::Effect::Sent)
        });
        handle_settings_outcome(
            input::SettingsKey::PromptSubmit {
                intent: SettingsPromptIntent::AddPeerDefault,
                value: "c".into(),
            },
            &mut app,
            server,
            &backend,
            &built.secret_store,
            &approval,
            &notify,
            &models,
        );
        // Accept the next action before the earlier add can update worker state.
        app.peer_defaults_cursor = usize::from(reorder);
        let key = if reorder {
            KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL)
        } else {
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE)
        };
        let outcome = input::handle_settings_key(&mut app, key, SettingsScope::Peer);
        handle_settings_outcome(
            outcome,
            &mut app,
            server,
            &backend,
            &built.secret_store,
            &approval,
            &notify,
            &models,
        );
        assert_eq!(
            server.default_agents(),
            ["a", "b"],
            "test did not hold worker pending"
        );
        release.send(()).unwrap();
        for _ in 0..3 {
            let result = app.operations.recv().await.unwrap();
            operations::apply(&mut app, result);
        }
        let expected = if reorder {
            vec!["b", "a", "c"]
        } else {
            vec!["b", "c"]
        };
        let persisted = server.registry().load_peer_default_agents().await.unwrap();
        observations.push((server.default_agents(), persisted, expected));
    }
    built.shutdown().await;
    for (worker, persisted, expected) in observations {
        assert_eq!(worker, expected, "later delete/move lost accepted add-c");
        assert_eq!(persisted, expected);
    }
}

#[tokio::test]
async fn queued_old_catalog_cannot_clear_or_abort_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let built = runtime(dir.path()).await;
    let mut app = App::hub(HashSet::new());
    let (tx, mut rx) = mpsc::channel(4);
    spawn_catalog_load(
        &mut app,
        BackendManager::new(&None, built.secret_store.clone()),
        tx,
    );
    // Completion A has already left its task, so aborting A cannot retract it.
    let old = rx.recv().await.unwrap();
    reconnect::disconnect(&mut app, "Backend disconnected");
    app.backend_available = true;
    let (release, gate) = oneshot::channel::<()>();
    let (tx, mut new_rx) = mpsc::channel(4);
    start_catalog_load(&mut app, tx, async move {
        gate.await.unwrap();
        Ok(vec![ModelInfo {
            id: "replacement-B".into(),
            ..Default::default()
        }])
    });
    tokio::task::yield_now().await;
    apply_model_catalog(&mut app, old);
    assert!(app.model_picker_loading, "stale A cleared B loading state");
    assert!(
        app.model_catalog_task.is_some(),
        "stale A dropped B task ownership"
    );
    assert!(!release.is_closed(), "stale A aborted B");
    assert!(
        app.session_catalog.is_none(),
        "stale A installed its catalog"
    );
    release.send(()).unwrap();
    apply_model_catalog(&mut app, new_rx.recv().await.unwrap());
    assert!(!app.model_picker_loading && app.model_catalog_task.is_none());
    assert_eq!(app.session_catalog.as_ref().unwrap()[0].id, "replacement-B");
    built.shutdown().await;
}

// Use the real tab builder so close/draw/exit cases start with the same view ownership.
async fn session_app(built: &BuiltServer, backend: &BackendManager) -> App {
    let (_, db) = built.registry.create_session(Some("tui")).await.unwrap();
    let id = db.root_id().to_string();
    App::new(
        HashSet::new(),
        build_tab(&built.server, backend, db, id).await.unwrap(),
    )
}

fn replace_picker_catalog(app: &mut App, ids: &[&str]) {
    let catalog = ids
        .iter()
        .map(|id| ModelInfo {
            id: (*id).into(),
            ..Default::default()
        })
        .collect();
    app.model_catalog_ticket += 1;
    app.model_picker_loading = true;
    apply_model_catalog(
        app,
        ModelCatalog {
            ticket: app.model_catalog_ticket,
            result: Ok(catalog),
        },
    );
}

fn picker_key(app: &mut App, code: KeyCode) -> input::ModelPickerKey {
    input::handle_model_picker_key(app, KeyEvent::new(code, KeyModifiers::NONE))
}

async fn assert_picker_pin(
    app: &mut App,
    built: &BuiltServer,
    backend: &BackendManager,
    model: String,
    expected: &str,
) {
    let db = app.current().unwrap().session_db.clone();
    let (approval, _) = mpsc::channel(1);
    let (notify, _) = presentation::channel();
    dispatch_model_selection(
        model,
        app,
        &built.server,
        backend,
        &built.secret_store,
        &approval,
        &notify,
    );
    let result = app.operations.recv().await.unwrap();
    operations::apply(app, result);
    let meta = chaz_core::session::try_read_meta_from_db(&db)
        .await
        .unwrap();
    assert_eq!(meta.model, None, "picker wrote the session-wide pin");
    assert_eq!(meta.agent_models, [("a".into(), expected.into())].into());
}

#[tokio::test]
async fn model_picker_catalog_enter_preserves_identity_before_draw() {
    let dir = tempfile::tempdir().unwrap();
    let built = runtime(dir.path()).await;
    let backend = BackendManager::new(&None, built.secret_store.clone());
    for query in ["", "fixture"] {
        for pin in [None, Some("fixture/c")] {
            let mut app = session_app(&built, &backend).await;
            app.seed_model_picker(&backend, None, ModelPickerScope::Agent("a".into()));
            app.mode = TuiMode::ModelPicker;
            replace_picker_catalog(&mut app, &["fixture/c", "fixture/b", "other"]);
            input::handle_paste(&mut app, query.into());
            while app.model_picker_selection().as_deref() != Some("fixture/c") {
                let before = app.model_picker_selection();
                picker_key(&mut app, KeyCode::Down);
                assert_ne!(before, app.model_picker_selection());
            }
            // Cover sort-only replacement as well as insertion. Also float
            // the highlighted model to the top if the active pin changed.
            replace_picker_catalog(&mut app, &["other", "fixture/b", "fixture/c"]);
            assert_eq!(app.model_picker_selection().as_deref(), Some("fixture/c"));
            app.model_picker_current_pin = pin.map(str::to_string);
            replace_picker_catalog(&mut app, &["fixture/c", "other", "fixture/b", "fixture/a"]);
            let input::ModelPickerKey::Select(model) = picker_key(&mut app, KeyCode::Enter) else {
                panic!("highlighted model was lost");
            };
            assert_picker_pin(&mut app, &built, &backend, model, "fixture/c").await;
        }
    }
    built.shutdown().await;
}

#[tokio::test]
async fn model_picker_catalog_removal_requires_fresh_selection() {
    let dir = tempfile::tempdir().unwrap();
    let built = runtime(dir.path()).await;
    let backend = BackendManager::new(&None, built.secret_store.clone());
    let mut app = session_app(&built, &backend).await;
    app.seed_model_picker(&backend, None, ModelPickerScope::Agent("a".into()));
    app.mode = TuiMode::ModelPicker;
    replace_picker_catalog(&mut app, &["b", "c"]);
    picker_key(&mut app, KeyCode::End);
    let stale_ticket = app.model_catalog_ticket - 1;
    apply_model_catalog(
        &mut app,
        ModelCatalog {
            ticket: stale_ticket,
            result: Ok(Vec::new()),
        },
    );
    assert!(
        matches!(picker_key(&mut app, KeyCode::Enter), input::ModelPickerKey::Select(id) if id == "c")
    );
    replace_picker_catalog(&mut app, &["b", "d"]);
    for catalog in [&[][..], &["b", "d"][..]] {
        assert!(matches!(
            picker_key(&mut app, KeyCode::Enter),
            input::ModelPickerKey::None
        ));
        assert!(!app.operations.is_pending());
        replace_picker_catalog(&mut app, catalog);
    }
    assert!(matches!(
        picker_key(&mut app, KeyCode::Enter),
        input::ModelPickerKey::None
    ));
    picker_key(&mut app, KeyCode::Down);
    let input::ModelPickerKey::Select(model) = picker_key(&mut app, KeyCode::Enter) else {
        panic!("navigation did not recover selection");
    };
    assert_picker_pin(&mut app, &built, &backend, model, "b").await;
    built.shutdown().await;
}

#[tokio::test]
async fn model_picker_catalog_mouse_rejects_replaced_row_before_draw() {
    use crossterm::event::{MouseButton, MouseEventKind};
    let dir = tempfile::tempdir().unwrap();
    let built = runtime(dir.path()).await;
    let backend = BackendManager::new(&None, built.secret_store.clone());
    let mut app = session_app(&built, &backend).await;
    app.seed_model_picker(&backend, None, ModelPickerScope::Agent("a".into()));
    app.mode = TuiMode::ModelPicker;
    replace_picker_catalog(&mut app, &["b", "c"]);
    picker_key(&mut app, KeyCode::End);
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
    let mut draw = |app: &mut App| {
        terminal.draw(|frame| view::ui(frame, app, &built.server, &backend, &Config::default()))?;
        Ok(())
    };
    draw(&mut app).unwrap();
    let hit = app
        .click_regions
        .iter()
        .filter(|r| matches!(r.target, ClickTarget::ModelPickerSelect(..)))
        .nth(1)
        .unwrap();
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: hit.x,
        row: hit.y,
        modifiers: KeyModifiers::NONE,
    };
    replace_picker_catalog(&mut app, &["a", "b", "c"]);
    assert!(
        bridge_impl::dispatch_mouse(&mut app, click, true, &mut draw)
            .unwrap()
            .is_none()
    );
    assert_eq!(app.model_picker_selection().as_deref(), Some("c"));
    // The same model is now one row lower. Only the newly painted hit
    // region should allow it to be committed.
    let click = MouseEvent {
        row: click.row + 1,
        ..click
    };
    assert!(matches!(
        bridge_impl::dispatch_mouse(&mut app, click, false, &mut draw).unwrap(),
        Some(input::MouseOutcome::ModelPickerOpenSelected)
    ));
    let model = app.model_picker_selection().unwrap();
    assert_picker_pin(&mut app, &built, &backend, model, "c").await;
    built.shutdown().await;
}

async fn close_then_next_event(event: Event) {
    let dir = tempfile::tempdir().unwrap();
    let built = runtime(dir.path()).await;
    let backend = BackendManager::new(&None, built.secret_store.clone());
    let mut app = session_app(&built, &backend).await;
    let (approval, _) = mpsc::channel(8);
    let (notify, _) = presentation::channel();
    let (models, _) = mpsc::channel(4);
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
    terminal
        .draw(|f| view::ui(f, &mut app, &built.server, &backend, &Config::default()))
        .unwrap();
    // Reproduce the next already-ready event before the batch-end ensure_view.
    app.close_tab_at(0);
    match event {
        Event::Key(key) if key.modifiers.contains(KeyModifiers::CONTROL) => {
            match app.mode {
                TuiMode::Chat => handle_chat_action(
                    ChatAction::OpenSettings(SettingsScope::Session),
                    &mut app,
                    &built.server,
                    &backend,
                    &built.secret_store,
                    &approval,
                    &notify,
                    &models,
                ),
                TuiMode::SessionPicker => {
                    app.open_settings(SettingsScope::Peer, TuiMode::SessionPicker)
                }
                _ => panic!("unexpected close destination"),
            }
            assert_eq!(app.mode, TuiMode::Settings(SettingsScope::Peer));
        }
        Event::Key(key) => {
            if app.mode == TuiMode::Chat {
                input::handle_chat_key(&mut app, key);
            } else {
                input::handle_picker_key(&mut app, key);
            }
            assert_eq!(app.mode, TuiMode::SessionPicker);
        }
        Event::Mouse(mouse) => {
            // Real loop draws BEFORE dispatching a click when the batch changed.
            terminal
                .draw(|f| view::ui(f, &mut app, &built.server, &backend, &Config::default()))
                .unwrap();
            input::handle_mouse(&mut app, mouse);
        }
        _ => unreachable!(),
    }
    terminal
        .draw(|f| view::ui(f, &mut app, &built.server, &backend, &Config::default()))
        .unwrap();
    built.shutdown().await;
}
#[tokio::test]
async fn last_tab_close_then_pageup_in_same_batch() {
    close_then_next_event(Event::Key(KeyEvent::new(
        KeyCode::PageUp,
        KeyModifiers::NONE,
    )))
    .await;
}
#[tokio::test]
async fn last_tab_close_then_settings_in_same_batch() {
    close_then_next_event(Event::Key(KeyEvent::new(
        KeyCode::Char('s'),
        KeyModifiers::CONTROL,
    )))
    .await;
}
#[tokio::test]
async fn last_tab_close_then_preclick_draw_in_same_batch() {
    close_then_next_event(Event::Mouse(MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: 119,
        row: 38,
        modifiers: KeyModifiers::NONE,
    }))
    .await;
}

#[tokio::test]
async fn queued_palette_enter_opens_session_hub() {
    let dir = tempfile::tempdir().unwrap();
    let built = runtime(dir.path()).await;
    let mut server = built.server.clone();
    let backend = BackendManager::new(&None, built.secret_store.clone());
    let mut bridge = TuiBridge {
        config: Config::default(),
        secrets: built.secret_store.clone(),
    };
    let (approval_tx, mut approval_rx) = mpsc::channel(4);
    let (notify_tx, notify_rx) = presentation::channel();
    let (_, db) = server.registry().create_session(None).await.unwrap();
    let tab = open_live_tab(
        server.clone(),
        backend,
        db,
        approval_tx.clone(),
        notify_tx.clone(),
    )
    .await
    .unwrap();
    let app = App::new(HashSet::new(), tab);
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
    let (mut events, tx, _) = TerminalInput::controlled();
    let send = |code, modifiers| {
        tx.try_send(Ok(TerminalEvent::Event(Event::Key(KeyEvent::new(
            code, modifiers,
        )))))
        .unwrap();
    };
    send(KeyCode::Char('p'), KeyModifiers::CONTROL);
    send(KeyCode::Enter, KeyModifiers::NONE);
    let (connection_tx, mut connection_rx) = mpsc::channel(1);
    let (mut retained, mut probe, mut rebuild) = (None, None, None);
    let mut components = components::Watches::new();
    {
        let mut run = Box::pin(tokio::task::unconstrained(bridge.run_terminal(
            &mut server,
            &mut retained,
            dir.path().join("config.yaml"),
            &connection_tx,
            &mut connection_rx,
            &mut probe,
            &mut rebuild,
            &mut terminal,
            &mut events,
            app,
            &approval_tx,
            &mut approval_rx,
            &notify_tx,
            &notify_rx,
            &mut components,
        )));
        assert!(futures::poll!(&mut run).is_pending());
        // Quit after the loop has drawn the resulting view.
        send(KeyCode::Char('c'), KeyModifiers::CONTROL);
        run.await.unwrap();
    }
    components.shutdown().await;
    notify_tx.drain().await;
    built.shutdown().await;
    let screen = terminal.backend().to_string();
    assert!(screen.contains("+ New session"), "{screen}");
    assert!(!screen.contains("Command palette"), "{screen}");
}

#[tokio::test]
async fn buffered_settings_input_obeys_resized_geometry() {
    use chaz_core::agent::Agent;
    use chaz_core::agent_db::{AgentDbConfig, WorkerDbConfig};
    use crossterm::event::MouseEventKind;
    use ratatui::backend::{Backend, ClearType, TestBackend, WindowSize};
    use ratatui::buffer::Cell;
    use ratatui::layout::{Position, Rect, Size};
    use std::cell::RefCell;
    use std::convert::Infallible;
    use std::time::Duration;

    // Change the real backend size and inspect the frames while the loop owns
    // the Terminal, just as a terminal emulator can resize asynchronously.
    struct Resizable<'a>(&'a RefCell<TestBackend>);
    impl Backend for Resizable<'_> {
        type Error = Infallible;

        fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
        where
            I: Iterator<Item = (u16, u16, &'a Cell)>,
        {
            self.0.borrow_mut().draw(content)
        }
        fn hide_cursor(&mut self) -> Result<(), Self::Error> {
            self.0.borrow_mut().hide_cursor()
        }
        fn show_cursor(&mut self) -> Result<(), Self::Error> {
            self.0.borrow_mut().show_cursor()
        }
        fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
            self.0.borrow_mut().get_cursor_position()
        }
        fn set_cursor_position<P: Into<Position>>(
            &mut self,
            position: P,
        ) -> Result<(), Self::Error> {
            self.0.borrow_mut().set_cursor_position(position)
        }
        fn clear(&mut self) -> Result<(), Self::Error> {
            self.0.borrow_mut().clear()
        }
        fn clear_region(&mut self, clear_type: ClearType) -> Result<(), Self::Error> {
            self.0.borrow_mut().clear_region(clear_type)
        }
        fn size(&self) -> Result<Size, Self::Error> {
            self.0.borrow().size()
        }
        fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
            self.0.borrow_mut().window_size()
        }
        fn flush(&mut self) -> Result<(), Self::Error> {
            self.0.borrow_mut().flush()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let built = runtime(dir.path()).await;
    let mut server = built.server.clone();
    server.agents().upsert(Agent::from_db_config(
        "a",
        &AgentDbConfig {
            workers: (0..10)
                .map(|i| WorkerDbConfig {
                    name: format!("worker-{i}"),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        },
    ));
    let backend = BackendManager::new(&None, built.secret_store.clone());
    let mut bridge = TuiBridge {
        config: Config::default(),
        secrets: built.secret_store.clone(),
    };
    let (approval_tx, mut approval_rx) = mpsc::channel(4);
    let (notify_tx, notify_rx) = presentation::channel();
    let (_, db) = server.registry().create_session(None).await.unwrap();
    let tab = open_live_tab(
        server.clone(),
        backend.clone(),
        db,
        approval_tx.clone(),
        notify_tx.clone(),
    )
    .await
    .unwrap();
    let mut app = App::new(HashSet::new(), tab);
    app.open_settings(SettingsScope::Peer, TuiMode::Chat);
    app.settings_focus = SettingsFocus::Content;

    let screen = RefCell::new(TestBackend::new(80, 24));
    let mut terminal = Terminal::new(Resizable(&screen)).unwrap();
    terminal
        .draw(|f| view::ui(f, &mut app, &server, &backend, &bridge.config))
        .unwrap();
    let reader = app.settings_reader.viewport.unwrap();
    assert!(app.settings_reader.max_offset >= 3);
    let reader_text = |area: Rect| {
        let backend = screen.borrow();
        area.rows()
            .map(|row| {
                (row.left()..row.right())
                    .map(|x| backend.buffer()[(x, row.y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
    };
    let wheel = Event::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: reader.x,
        row: reader.y,
        modifiers: KeyModifiers::NONE,
    });
    let (mut events, tx, _) = TerminalInput::controlled();
    let send = |event| tx.try_send(Ok(TerminalEvent::Event(event))).unwrap();
    let key = |code| send(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    let resize = |width, height| {
        screen.borrow_mut().resize(width, height);
        send(Event::Resize(width, height));
    };
    let screen_text = || screen.borrow().to_string();
    let (connection_tx, mut connection_rx) = mpsc::channel(1);
    let (mut retained, mut probe, mut rebuild) = (None, None, None);
    let mut components = components::Watches::new();
    let mut run = Box::pin(tokio::task::unconstrained(bridge.run_terminal(
        &mut server,
        &mut retained,
        dir.path().join("config.yaml"),
        &connection_tx,
        &mut connection_rx,
        &mut probe,
        &mut rebuild,
        &mut terminal,
        &mut events,
        app,
        &approval_tx,
        &mut approval_rx,
        &notify_tx,
        &notify_rx,
        &mut components,
    )));
    assert!(futures::poll!(&mut run).is_pending());
    let at_zero = reader_text(reader);
    send(wheel.clone());
    assert!(futures::poll!(&mut run).is_pending());
    let at_three = reader_text(reader);
    assert_ne!(at_three, at_zero, "visible wheel must scroll the reader");
    key(KeyCode::Home);
    assert!(futures::poll!(&mut run).is_pending());
    assert_eq!(reader_text(reader), at_zero);

    // The loop randomly selects between draining another event and ending a
    // batch. Repeat buffered pairs so a lucky early redraw can't mask the bug.
    let mut offset = 0;
    for _ in 0..16 {
        resize(39, 7);
        send(wheel.clone());
        assert!(futures::poll!(&mut run).is_pending());
        assert!(screen_text().contains("Too small: need 40×8"));
        resize(80, 24);
        assert!(futures::poll!(&mut run).is_pending());
        let actual = reader_text(reader);
        if actual != at_zero {
            assert_eq!(actual, at_three, "unexpected reader movement");
            offset = 3;
            break;
        }
    }

    // A normal queued chord takes us from the reader to the Defaults draft.
    for c in ['3', 'a', 'c'] {
        key(KeyCode::Char(c));
    }
    assert!(futures::poll!(&mut run).is_pending());
    let draft_visible = || screen_text().contains("add default agent: c");
    assert!(draft_visible(), "{}", screen_text());

    let mut hidden_submit = false;
    for _ in 0..16 {
        resize(39, 7);
        key(KeyCode::Enter);
        assert!(futures::poll!(&mut run).is_pending());
        assert!(screen_text().contains("Too small: need 40×8"));
        resize(80, 24);
        assert!(futures::poll!(&mut run).is_pending());
        if !draft_visible() {
            hidden_submit = true;
            break;
        }
    }
    let registry = built.server.registry();
    if hidden_submit {
        // Let a wrongly accepted operation finish, to report persisted writes
        // rather than inferring that a vanished editor means a command ran.
        tokio::time::timeout(Duration::from_secs(2), async {
            while built.server.default_agents() != ["a", "b", "c"] {
                tokio::task::yield_now().await;
                assert!(futures::poll!(&mut run).is_pending());
            }
        })
        .await
        .unwrap();
    }
    let hidden_defaults = registry.load_peer_default_agents().await;
    assert_eq!(
        (offset, hidden_submit, hidden_defaults),
        (0, false, None),
        "hidden Settings input: (reader offset, editor consumed, persisted defaults)"
    );

    key(KeyCode::Enter);
    tokio::time::timeout(Duration::from_secs(2), async {
        while !screen_text().contains("Added 'c' to defaults") {
            assert!(futures::poll!(&mut run).is_pending());
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!draft_visible());
    assert_eq!(
        registry.load_peer_default_agents().await.unwrap(),
        ["a", "b", "c"]
    );
    send(Event::Key(KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL,
    )));
    assert!(run.await.unwrap().is_none());
    components.shutdown().await;
    notify_tx.drain().await;
    built.shutdown().await;
}

#[tokio::test]
async fn approval_requires_matching_post_draw_input_fence() {
    use chaz_core::bridge::ApprovalDecision;
    use crossterm::event::{MouseButton, MouseEventKind};
    use std::sync::atomic::Ordering;
    use tokio::sync::oneshot::error::TryRecvError;

    fn request(name: &str) -> (ApprovalExchange, oneshot::Receiver<ApprovalDecision>) {
        let (decision_tx, rx) = oneshot::channel();
        let exchange = ApprovalExchange {
            info: chaz_core::tool::ToolApprovalInfo {
                name: name.into(),
                arguments_display: "fixture arguments".into(),
                risk_level: chaz_core::tool::RiskLevel::High,
            },
            decision_tx,
        };
        (exchange, rx)
    }

    let dir = tempfile::tempdir().unwrap();
    let built = runtime(dir.path()).await;
    let mut server = built.server.clone();
    let backend = BackendManager::new(&None, built.secret_store.clone());
    let mut bridge = TuiBridge {
        config: Config::default(),
        secrets: built.secret_store.clone(),
    };
    let (approval_tx, mut approval_rx) = mpsc::channel(4);
    let (notify_tx, notify_rx) = presentation::channel();
    let (id, db) = server.registry().create_session(None).await.unwrap();
    let tab = open_live_tab(
        server.clone(),
        backend.clone(),
        db,
        approval_tx.clone(),
        notify_tx.clone(),
    )
    .await
    .unwrap();
    let observation = tab.live.observation.as_ref().unwrap().id;
    let mut app = App::new(HashSet::new(), tab);
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();

    // Locate the approve button using the real layout, then start the loop
    // without the sample request or its hit regions.
    app.install_approval(0, request("sample").0);
    terminal
        .draw(|f| view::ui(f, &mut app, &server, &backend, &bridge.config))
        .unwrap();
    let hit = app
        .click_regions
        .iter()
        .find(|r| r.target == ClickTarget::ApprovalApprove)
        .unwrap();
    let click = Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: hit.x,
        row: hit.y,
        modifiers: KeyModifiers::NONE,
    });
    app.active_mut().pending_approval = None;
    app.click_regions.clear();
    terminal.clear().unwrap();

    let (mut events, tx, requested) = TerminalInput::controlled();
    let send = |input| tx.try_send(Ok(input)).unwrap();
    let key =
        |c, modifiers| TerminalEvent::Event(Event::Key(KeyEvent::new(KeyCode::Char(c), modifiers)));
    let (connection_tx, mut connection_rx) = mpsc::channel(1);
    let (mut retained, mut probe, mut rebuild) = (None, None, None);
    let mut components = components::Watches::new();
    // Poll the real loop to quiescence on this thread between injections.
    // No timing assumptions about the terminal reader or background tasks.
    let mut run = Box::pin(tokio::task::unconstrained(bridge.run_terminal(
        &mut server,
        &mut retained,
        dir.path().join("config.yaml"),
        &connection_tx,
        &mut connection_rx,
        &mut probe,
        &mut rebuild,
        &mut terminal,
        &mut events,
        app,
        &approval_tx,
        &mut approval_rx,
        &notify_tx,
        &notify_rx,
        &mut components,
    )));
    assert!(futures::poll!(&mut run).is_pending());
    assert_eq!(requested.load(Ordering::Acquire), 0);

    let (first, mut first_rx) = request("first");
    approval_tx
        .try_send((id.to_string(), observation, first))
        .unwrap();
    assert!(futures::poll!(&mut run).is_pending());
    let first_fence = requested.load(Ordering::Acquire);
    assert_ne!(first_fence, 0, "visible approval did not request a drain");
    send(key('y', KeyModifiers::NONE));
    send(TerminalEvent::Event(click.clone()));
    assert!(futures::poll!(&mut run).is_pending());
    assert_eq!(
        first_rx.try_recv(),
        Err(TryRecvError::Empty),
        "buffered key or click decided the first request"
    );

    let (replacement, mut replacement_rx) = request("replacement");
    approval_tx
        .try_send((id.to_string(), observation, replacement))
        .unwrap();
    assert!(futures::poll!(&mut run).is_pending());
    assert_eq!(first_rx.try_recv(), Err(TryRecvError::Closed));
    let replacement_fence = requested.load(Ordering::Acquire);
    assert!(replacement_fence > first_fence);
    send(TerminalEvent::Drained(first_fence));
    send(key('y', KeyModifiers::NONE));
    send(TerminalEvent::Event(click.clone()));
    assert!(futures::poll!(&mut run).is_pending());
    assert_eq!(
        replacement_rx.try_recv(),
        Err(TryRecvError::Empty),
        "stale drain armed the replacement"
    );

    send(TerminalEvent::Drained(replacement_fence));
    // The palette never interrupts an approval. Use Jobs to hide the live
    // controls, then return to the same tab with a new fence.
    send(key('g', KeyModifiers::CONTROL));
    assert!(futures::poll!(&mut run).is_pending());
    send(TerminalEvent::Event(click.clone()));
    assert!(futures::poll!(&mut run).is_pending());
    assert_eq!(replacement_rx.try_recv(), Err(TryRecvError::Empty));
    send(key('g', KeyModifiers::CONTROL));
    assert!(futures::poll!(&mut run).is_pending());
    let revealed = requested.load(Ordering::Acquire);
    assert!(revealed > replacement_fence);
    send(TerminalEvent::Event(click.clone()));
    assert!(futures::poll!(&mut run).is_pending());
    assert_eq!(replacement_rx.try_recv(), Err(TryRecvError::Empty));
    send(TerminalEvent::Drained(revealed));
    // Reuse the exact buffered click to prove that it hit a real control.
    send(TerminalEvent::Event(click));
    assert!(futures::poll!(&mut run).is_pending());
    assert_eq!(replacement_rx.try_recv(), Ok(ApprovalDecision::Approve));
    send(key('c', KeyModifiers::CONTROL));
    run.await.unwrap();
    components.shutdown().await;
    notify_tx.drain().await;
    built.shutdown().await;
}

#[tokio::test]
async fn sessionless_jobs_escape_and_pending_exit_preserve_batch_view_contract() {
    let dir = tempfile::tempdir().unwrap();
    let built = runtime(dir.path()).await;
    let backend = BackendManager::new(&None, built.secret_store.clone());
    let (notify, _) = presentation::channel();
    let (jobs_tx, _) = mpsc::channel(1);
    let mut app = App::hub(HashSet::new());
    app.mode = TuiMode::Jobs;
    jobs::handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        &built.server,
        &backend,
        &notify,
        &jobs_tx,
    );
    assert_eq!(app.mode, TuiMode::SessionPicker);
    // Real pre-click draw follows Esc in the same event batch, before ensure_view.
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|f| view::ui(f, &mut app, &built.server, &backend, &Config::default()))
        .unwrap();
    app.mode = TuiMode::Jobs;
    operations::submit(
        &mut app,
        true,
        Some("accepted steering".into()),
        std::future::pending(),
    );
    assert!(!app.operations.request_exit());
    terminal
        .draw(|f| view::ui(f, &mut app, &built.server, &backend, &Config::default()))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let text: String = buffer.content.iter().map(|c| c.symbol()).collect();
    assert!(
        text.contains("Quit again"),
        "Jobs concealed pending exit confirmation"
    );
    assert!(app.operations.request_exit());
    assert!(
        app.operations
            .exit_report()
            .unwrap()
            .contains("accepted steering")
    );
    drop(app);
    built.shutdown().await;
}

#[tokio::test]
async fn jobs_latest_accepted_open_wins_focus() {
    use bridge_impl::Navigation;
    use chaz_core::{server::JobMonitorNode, session::jobs::JobState};
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let built = runtime(dir.path()).await;
    let server = &built.server;
    let backend = BackendManager::new(&None, built.secret_store.clone());
    let (parent, _) = server.registry().create_session(Some("tui")).await.unwrap();
    // Only stage/publish to the in-memory catalog. No executor or model runs.
    let a = server
        .submit_agent_job(&parent.0, "a", "Observer A")
        .await
        .unwrap();
    let b = server
        .submit_agent_job(&parent.0, "b", "Observer B")
        .await
        .unwrap();

    for case in [
        "single",
        "cursor",
        "full",
        "escape",
        "sequential",
        "warm",
        "cold",
    ] {
        let (notify, _) = presentation::channel();
        let (jobs_tx, _) = mpsc::channel(1);
        let mut app = session_app(&built, &backend).await;
        let origin = app.active().session_db_id.clone();
        let warm = case == "warm" || case == "sequential";
        if warm {
            app.insert_tab(
                jobs::open_tab(server, &backend, &b, notify.clone())
                    .await
                    .unwrap(),
            );
            app.drafts
                .insert(b.clone(), ("B draft".into(), 7, Default::default()));
        }
        app.input = "origin draft".into();
        app.cursor = app.input.len();
        app.mode = TuiMode::Jobs;
        app.jobs.data.nodes = [&a, &b]
            .map(|id| JobMonitorNode {
                session_db_id: id.clone(),
                parent_id: Some(parent.0.clone()),
                agent: "a".into(),
                executor: String::new(),
                claimed: false,
                state: Some(JobState::Pending),
                artifact: None,
                unavailable: None,
                task: "Observer fixture".into(),
                waits: vec![],
                preview: vec![],
            })
            .into();
        let key = |app: &mut App, code| {
            let navigation = Navigation::capture(app);
            jobs::handle_key(
                app,
                KeyEvent::new(code, KeyModifiers::NONE),
                server,
                &backend,
                &notify,
                &jobs_tx,
            );
            navigation.finish(app);
        };
        let gate = notify.hold_preparations().await;
        key(&mut app, KeyCode::Enter);
        assert!(app.operations.indicator().contains("1 action(s) pending"));
        assert!(app.operations.notice.is_none());
        assert_eq!(app.mode, TuiMode::Jobs);
        let a_navigation = app.navigation_generation;

        if case == "full" {
            while app.operations.has_capacity() {
                assert!(
                    operations::submit(&mut app, false, None, async {
                        Ok(operations::Effect::Sent)
                    })
                    .is_some()
                );
            }
        }
        if matches!(case, "cursor" | "full" | "warm" | "cold") {
            key(&mut app, KeyCode::Down);
            assert_eq!(app.jobs.selected, 1);
            assert_eq!(
                app.navigation_generation, a_navigation,
                "cursor move superseded A"
            );
        }
        if matches!(case, "full" | "warm" | "cold") {
            key(&mut app, KeyCode::Enter);
            if case == "full" {
                assert!(
                    app.operations
                        .notice
                        .as_deref()
                        .unwrap()
                        .contains("not accepted")
                );
                assert_eq!(app.navigation_generation, a_navigation);
            } else {
                assert!(app.operations.notice.is_none());
                if case == "warm" {
                    assert_eq!(app.mode, TuiMode::Chat);
                    assert_eq!(app.active().session_db_id, b);
                    assert!(app.operations.indicator().contains("1 action(s) pending"));
                } else {
                    assert_eq!(app.mode, TuiMode::Jobs);
                    assert!(app.operations.indicator().contains("2 action(s) pending"));
                }
            }
        } else if case == "escape" {
            key(&mut app, KeyCode::Esc);
            assert!(app.navigation_generation > a_navigation);
        }
        let after_keys = app.navigation_generation;
        drop(gate);

        let mut opens = Vec::new();
        let ordered = if case == "cold" {
            vec![a.as_str(), b.as_str()]
        } else {
            vec![a.as_str()]
        };
        while app.operations.is_pending() {
            let completion = tokio::time::timeout(Duration::from_secs(10), app.operations.recv())
                .await
                .unwrap()
                .unwrap();
            if let Some(id) = completion.opened_session_id() {
                opens.push(if id == a {
                    "A"
                } else if id == b {
                    "B"
                } else {
                    "unknown"
                });
                assert_eq!(
                    Some(&id),
                    ordered.get(opens.len() - 1),
                    "{case}: FIFO open order"
                );
            }
            let navigation = Navigation::capture(&app);
            operations::apply(&mut app, completion);
            navigation.finish(&mut app);
        }
        assert_eq!(
            opens.len(),
            ordered.len(),
            "{case}: opens {opens:?}, notice {:?}",
            app.operations.notice
        );

        if case == "sequential" {
            assert_eq!(app.mode, TuiMode::Chat);
            assert_eq!(app.active().session_db_id, a);
            let navigation = Navigation::capture(&app);
            app.mode = TuiMode::Jobs;
            navigation.finish(&mut app);
            key(&mut app, KeyCode::Down);
            key(&mut app, KeyCode::Enter);
            assert!(!app.operations.is_pending());
        }

        let label = |id: &str| {
            if id == a {
                "A"
            } else if id == b {
                "B"
            } else if id == origin {
                "origin"
            } else {
                "unknown"
            }
        };
        let tabs: Vec<_> = app
            .tabs
            .iter()
            .map(|tab| label(&tab.session_db_id))
            .collect();
        let focused = label(&app.active().session_db_id);
        println!(
            "{case}: nav {a_navigation} -> {after_keys} -> {}, opens {opens:?}, {:?}/{focused}, tabs {tabs:?}, draft {:?}, notice {:?}",
            app.navigation_generation, app.mode, app.input, app.operations.notice
        );
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|f| view::ui(f, &mut app, server, &backend, &Config::default()))
            .unwrap();
        let (expected, expected_tabs) = match case {
            "warm" => ("B", vec!["origin", "B"]),
            "cold" => ("B", vec!["origin", "B"]),
            "sequential" => ("B", vec!["origin", "B", "A"]),
            "escape" => ("origin", vec!["origin"]),
            _ => ("A", vec!["origin", "A"]),
        };
        assert_eq!(app.mode, TuiMode::Chat, "{case}");
        assert_eq!(focused, expected, "{case}");
        assert_eq!(tabs, expected_tabs, "{case}");
        assert_eq!(
            app.input,
            match case {
                "escape" => "origin draft",
                "warm" | "sequential" => "B draft",
                _ => "",
            },
            "{case}"
        );
        if case != "escape" {
            assert_eq!(app.drafts.get(&origin).unwrap().0, "origin draft", "{case}");
        }
        if matches!(case, "warm" | "escape") {
            assert!(
                app.operations
                    .notice
                    .as_deref()
                    .unwrap()
                    .contains("current view unchanged"),
                "{case}"
            );
        } else {
            assert!(
                app.operations.notice.is_none(),
                "{case}: {:?}",
                app.operations.notice
            );
        }
        drop(app);
        notify.drain().await;
    }
    built.shutdown().await;
}

#[tokio::test]
async fn uncertain_job_publication_identity_survives_close_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let built = runtime(dir.path()).await;
    let backend = BackendManager::new(&None, built.secret_store.clone());
    let (_, db) = built.registry.create_session(Some("tui")).await.unwrap();
    let id = db.root_id().to_string();
    let mut app = App::hub(HashSet::new());
    let retry = Arc::new(tokio::sync::Mutex::new(Some(
        chaz_core::session::steering::JobInputRequest::new(
            "attempt".into(),
            "accepted text".into(),
        ),
    )));
    for opening in 0..2 {
        let mut tab = build_tab(&built.server, &backend, db.clone(), id.clone())
            .await
            .unwrap();
        tab.job = Some(jobs::JobTab {
            state: None,
            details: false,
        });
        app.push_tab(tab);
        if opening == 0 {
            *app.active().live.input_retry.lock().await = retry.lock().await.clone();
        }
        assert_eq!(
            app.active()
                .live
                .input_retry
                .lock()
                .await
                .as_ref()
                .unwrap()
                .id,
            retry.lock().await.as_ref().unwrap().id
        );
        app.close_tab_at(0);
    }
    built.shutdown().await;
}

#[tokio::test]
async fn pending_exit_banner_wins_in_all_modes_without_consuming_edits() {
    let dir = tempfile::tempdir().unwrap();
    let built = runtime(dir.path()).await;
    let backend = BackendManager::new(&None, built.secret_store.clone());
    let mut app = session_app(&built, &backend).await;
    app.input = "composer-draft".into();
    operations::submit(
        &mut app,
        true,
        Some("accepted-write".into()),
        std::future::pending(),
    );
    assert!(!app.operations.request_exit());
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
    for mode in [
        TuiMode::Chat,
        TuiMode::Jobs,
        TuiMode::SessionPicker,
        TuiMode::Settings(SettingsScope::Peer),
        TuiMode::Settings(SettingsScope::Session),
        TuiMode::ModelPicker,
    ] {
        app.mode = mode;
        app.settings_prompt = Some(SettingsPrompt {
            label: "edit".into(),
            input: "inline-draft".into(),
            cursor: 12,
            intent: SettingsPromptIntent::AddPeerDefault,
        });
        app.model_search = "model-draft".into();
        // Later transient notices cannot conceal the armed decision either.
        app.operations.notice = Some("another notice".into());
        for overlay in [
            None,
            Some(Overlay::Help { scroll: 0 }),
            Some(Overlay::RenamePrompt {
                session_db_id: "rename-target".into(),
                title: "Rename".into(),
                input: "rename-draft".into(),
                cursor: 12,
            }),
        ] {
            app.overlay = overlay;
            terminal
                .draw(|f| view::ui(f, &mut app, &built.server, &backend, &Config::default()))
                .unwrap();
            let text: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|c| c.symbol())
                .collect();
            assert!(text.contains("Quit again"), "armed quit hidden in {mode:?}");
            assert_eq!(app.input, "composer-draft");
            assert_eq!(app.settings_prompt.as_ref().unwrap().input, "inline-draft");
            assert_eq!(app.model_search, "model-draft");
            assert!(app.operations.is_pending());
        }
    }
    assert!(app.operations.request_exit());
    assert!(
        app.operations
            .exit_report()
            .unwrap()
            .contains("accepted-write")
    );
    drop(app);
    built.shutdown().await;
}

#[tokio::test]
async fn pending_exit_banner_survives_undersized_settings() {
    let dir = tempfile::tempdir().unwrap();
    let built = runtime(dir.path()).await;
    let backend = BackendManager::new(&None, built.secret_store.clone());
    let mut bridge = TuiBridge {
        config: Config::default(),
        secrets: built.secret_store.clone(),
    };
    for (width, height) in [(39, 8), (40, 7), (40, 0)] {
        for scope in [SettingsScope::Peer, SettingsScope::Session] {
            for picker in [false, true] {
                let mut app = session_app(&built, &backend).await;
                app.mode = TuiMode::Settings(scope);
                app.settings_prompt = Some(SettingsPrompt {
                    label: "edit".into(),
                    input: "inline-draft".into(),
                    cursor: 12,
                    intent: SettingsPromptIntent::AddPeerDefault,
                });
                if picker {
                    app.model_picker_caller = app.mode;
                    app.mode = TuiMode::ModelPicker;
                    app.model_list.push(ModelInfo {
                        id: "model-draft".into(),
                        ..ModelInfo::default()
                    });
                    app.model_search = "model-draft".into();
                    app.recompute_model_filter();
                    assert_eq!(app.model_picker_selection().as_deref(), Some("model-draft"));
                }
                app.backend_notice = Some("unrelated backend status".into());
                let mut terminal =
                    Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
                terminal
                    .draw(|f| view::ui(f, &mut app, &built.server, &backend, &bridge.config))
                    .unwrap();
                let screen = terminal.backend().to_string();
                assert!(!screen.contains("Quit again"), "{screen}");
                assert!(!screen.contains("unrelated backend status"), "{screen}");
                assert!(app.click_regions.is_empty());

                let (started, writing) = oneshot::channel();
                operations::submit(&mut app, true, Some("started-write".into()), async move {
                    started.send(()).unwrap();
                    std::future::pending().await
                });
                writing.await.unwrap();
                operations::submit(&mut app, true, Some("queued-write".into()), async {
                    panic!("queued write must not start while the first write is held")
                });

                let mut server = built.server.clone();
                let (approval_tx, mut approval_rx) = mpsc::channel(4);
                let (notify_tx, notify_rx) = presentation::channel();
                let (connection_tx, mut connection_rx) = mpsc::channel(1);
                let (mut retained, mut probe, mut rebuild) = (None, None, None);
                let mut components = components::Watches::new();
                let (mut events, tx, _) = TerminalInput::controlled();
                let send = |code, modifiers| {
                    tx.try_send(Ok(TerminalEvent::Event(Event::Key(KeyEvent::new(
                        code, modifiers,
                    )))))
                    .unwrap();
                };
                let mut run = Box::pin(tokio::task::unconstrained(bridge.run_terminal(
                    &mut server,
                    &mut retained,
                    dir.path().join("config.yaml"),
                    &connection_tx,
                    &mut connection_rx,
                    &mut probe,
                    &mut rebuild,
                    &mut terminal,
                    &mut events,
                    app,
                    &approval_tx,
                    &mut approval_rx,
                    &notify_tx,
                    &notify_rx,
                    &mut components,
                )));
                send(KeyCode::Char('c'), KeyModifiers::CONTROL);
                // Give the loop a chance to paint before the second Ctrl+C.
                assert!(futures::poll!(&mut run).is_pending());
                send(KeyCode::Enter, KeyModifiers::NONE);
                assert!(futures::poll!(&mut run).is_pending());
                send(KeyCode::Char('c'), KeyModifiers::CONTROL);
                let report = tokio::time::timeout(std::time::Duration::from_secs(2), run)
                    .await
                    .expect("second quit should exit; Enter must not submit")
                    .unwrap()
                    .unwrap();
                components.shutdown().await;
                notify_tx.drain().await;

                let screen = terminal.backend().to_string();
                if height != 0 {
                    assert!(
                        screen.contains("Quit again to exit: 1 queued"),
                        "warning hidden at {width}×{height}, {scope:?}, picker={picker}:\n{screen}"
                    );
                    assert!(screen.contains("Too small: need 40×8"), "{screen}");
                    let title = match scope {
                        SettingsScope::Peer => "Peer Settings",
                        SettingsScope::Session => "Session Settings",
                    };
                    assert!(screen.contains(title), "{screen}");
                    assert!(screen.contains("Resize or Esc back"), "{screen}");
                }
                assert!(report.contains("queued actions were cancelled before starting"));
                assert!(report.contains("a started write may already have committed"));
                assert!(report.contains("started-write\n---\nqueued-write"));
                assert!(!report.contains("inline-draft"));
            }
        }
    }
    built.shutdown().await;
}

#[tokio::test]
async fn ordinary_open_candidates_do_not_register_before_view_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let built = runtime(dir.path()).await;
    let backend = BackendManager::new(&None, built.secret_store.clone());
    let (_, db) = built.registry.create_session(Some("tui")).await.unwrap();
    let id = db.root_id().to_string();
    let (approval, _) = mpsc::channel(8);
    let (notify, _) = presentation::channel();
    let mut app = App::hub(HashSet::new());
    dispatch_picker_selection(
        id.clone(),
        &mut app,
        &built.server,
        &backend,
        &approval,
        &notify,
    );
    let result = app.operations.recv().await.unwrap();
    assert!(
        !built.server.is_session_open(&id).await,
        "candidate registered before ownership"
    );
    app.navigation_generation += 1; // Discard after newer navigation.
    operations::apply(&mut app, result);
    assert!(app.tabs.is_empty());
    assert!(
        !built.server.is_session_open(&id).await,
        "discarded open installed a receiver"
    );

    let ctx = operation_context(
        &built.server,
        &backend,
        &built.secret_store,
        &approval,
        &notify,
    );
    operations::submit(
        &mut app,
        true,
        None,
        ctx.command(Command::SwitchSession(id.clone()), None, None),
    );
    let following_server = built.server.clone();
    let following_id = id.clone();
    operations::submit(
        &mut app,
        true,
        Some("following action".into()),
        async move {
            assert!(
                following_server.is_session_open(&following_id).await,
                "later action ran before open registration completed"
            );
            Ok(operations::Effect::Sent)
        },
    );
    let result = app.operations.recv().await.unwrap();
    operations::apply(&mut app, result);
    assert!(
        app.operations
            .exit_report()
            .unwrap()
            .contains("following action")
    );
    assert!(
        app.tabs.is_empty(),
        "view exposed before observation installation"
    );
    let result = app.operations.recv().await.unwrap();
    operations::apply(&mut app, result);
    assert_eq!(app.active().session_db_id, id);
    assert!(built.server.is_session_open(&id).await);
    let result = app.operations.recv().await.unwrap();
    operations::apply(&mut app, result);
    assert!(!app.operations.is_pending());
    let observation = app.active().live.observation.as_ref().unwrap().id;
    let incarnation = app.active().live.incarnation;
    app.input = "retained-draft".into();
    for stale in [false, true] {
        let ctx = operation_context(
            &built.server,
            &backend,
            &built.secret_store,
            &approval,
            &notify,
        );
        operations::submit(
            &mut app,
            true,
            None,
            ctx.command(Command::SwitchSession(id.clone()), None, None),
        );
        let result = app.operations.recv().await.unwrap();
        if stale {
            app.navigation_generation += 1;
        }
        operations::apply(&mut app, result);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.active().live.incarnation, incarnation);
        assert_eq!(
            app.active().live.observation.as_ref().unwrap().id,
            observation
        );
        assert_eq!(app.input, "retained-draft");
    }
    drop(app);
    built.shutdown().await;
}

/// Two bounded HTTP calls, both recorded and held before responding. No
/// fallback/provider exists; an extra request fails by closing the listener.
struct SteeringStub {
    port: u16,
    calls: Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    started: [Arc<tokio::sync::Semaphore>; 2],
    release: [Arc<tokio::sync::Semaphore>; 2],
    task: supervised::Task<()>,
}

async fn steering_http_stub() -> SteeringStub {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let started = std::array::from_fn::<_, 2, _>(|_| Arc::new(tokio::sync::Semaphore::new(0)));
    let release = std::array::from_fn::<_, 2, _>(|_| Arc::new(tokio::sync::Semaphore::new(0)));
    let task = tokio::spawn({
        let calls = calls.clone();
        let started = started.clone();
        let release = release.clone();
        async move {
            let mut i = 0;
            for _ in 0..8 {
                if i == 2 {
                    break;
                }
                let (mut stream, _) =
                    tokio::time::timeout(std::time::Duration::from_secs(20), listener.accept())
                        .await
                        .unwrap()
                        .unwrap();
                let mut request = Vec::new();
                let body = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    loop {
                        let mut buf = [0; 4096];
                        let n = stream.read(&mut buf).await.unwrap();
                        assert!(n > 0);
                        request.extend_from_slice(&buf[..n]);
                        if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                            let header =
                                std::str::from_utf8(&request[..end]).unwrap().to_lowercase();
                            if header.starts_with("get /v1/models ") {
                                break serde_json::Value::Null;
                            }
                            assert!(
                                header.starts_with("post /v1/chat/completions "),
                                "unexpected fixture route: {header}"
                            );
                            let length: usize = header
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length: "))
                                .unwrap()
                                .parse()
                                .unwrap();
                            if request.len() >= end + 4 + length {
                                break serde_json::from_slice::<serde_json::Value>(
                                    &request[end + 4..end + 4 + length],
                                )
                                .unwrap();
                            }
                        }
                    }
                })
                .await
                .unwrap();
                if body.is_null() {
                    let catalog =
                        serde_json::json!({"data":[{"id":"stub","context_length":32768}]})
                            .to_string();
                    stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{catalog}", catalog.len()).as_bytes()).await.unwrap();
                    continue;
                }
                calls.lock().unwrap().push(body);
                started[i].add_permits(1);
                tokio::time::timeout(std::time::Duration::from_secs(20), release[i].acquire())
                    .await
                    .unwrap()
                    .unwrap()
                    .forget();
                let response = serde_json::json!({"id":format!("stub-{i}"), "object":"chat.completion", "model":"stub", "choices":[{"index":0, "finish_reason":"stop", "message":{"role":"assistant", "content":if i == 0 {"frame provisional"} else {"frame continued"}}}]}).to_string();
                stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).as_bytes()).await.unwrap();
                i += 1;
            }
            assert_eq!(i, 2, "stub catalog traffic exceeded its bound");
        }
    });
    SteeringStub {
        port,
        calls,
        started,
        release,
        task: supervised::Task(task),
    }
}

fn steering_frame(app: &mut App, markers: &[&str], gray: bool) -> String {
    use ratatui::{Terminal, backend::TestBackend};
    let mut terminal = Terminal::new(TestBackend::new(110, 40)).unwrap();
    terminal.draw(|f| view::ui_chat(f, app, &[])).unwrap();
    let buffer = terminal.backend().buffer();
    let rows: Vec<String> = (0..40)
        .map(|y| (0..110).map(|x| buffer[(x, y)].symbol()).collect())
        .collect();
    for marker in markers {
        let (x, y) = rows
            .iter()
            .enumerate()
            .find_map(|(y, row)| {
                row.find(marker)
                    .map(|x| (row[..x].chars().count() as u16, y as u16))
            })
            .unwrap_or_else(|| panic!("missing {marker}: {}", rows.join("\n")));
        assert_eq!(
            rows.iter()
                .map(|row| row.matches(marker).count())
                .sum::<usize>(),
            1,
            "input body must appear once"
        );
        for i in 0..marker.len() as u16 {
            if gray {
                assert_eq!(buffer[(x + i, y)].fg, theme::palette().subtle);
            } else {
                assert_ne!(buffer[(x + i, y)].fg, theme::palette().subtle);
            }
        }
    }
    rows.join("\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shared_steering_chat_frames_promote_before_response_refresh_and_reopen() {
    steering_promotion_refresh_and_reopen(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shared_steering_job_frames_promote_before_response_refresh_and_reopen() {
    steering_promotion_refresh_and_reopen(true).await;
}

async fn steering_promotion_refresh_and_reopen(is_job: bool) {
    use chaz_core::session::jobs::JobState;
    use std::time::Duration;
    let mut stub = steering_http_stub().await;
    let port = stub.port;
    let calls = stub.calls.clone();
    let started = stub.started.clone();
    let release = stub.release.clone();
    let dir = tempfile::tempdir().unwrap();
    let built = runtime_with_stub(dir.path(), Some(port)).await;
    let server = &built.server;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !server.is_startup_ready() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let backend = BackendManager::new(&Some(steering_backend(port)), built.secret_store.clone());
    let (parent, parent_db) = server.registry().create_session(Some("tui")).await.unwrap();
    let agent = server.agent_index().find_by_name("a").unwrap();
    server
        .registry()
        .attach_agent_to_session(&parent.0, &agent)
        .await
        .unwrap();
    let (id, db) = if is_job {
        let id = server
            .submit_agent_job(&parent.0, "a", "frame original")
            .await
            .unwrap();
        let (_, db) = server.registry().open_job_session(&id).await.unwrap();
        (id, db)
    } else {
        server
            .register_session(&parent_db, backend.clone(), Some("a".into()), None)
            .await
            .unwrap();
        let mut session = Session::new(parent.clone(), parent_db.clone()).await;
        session
            .add_entry(SessionEntry {
                sender: "user".into(),
                content: "frame original".into(),
                timestamp: chrono::Utc::now(),
                entry_type: EntryType::Message,
                metadata: None,
                routing: None,
            })
            .await
            .unwrap();
        (parent.0, parent_db)
    };
    tokio::time::timeout(Duration::from_secs(10), started[0].acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let (notify, _) = presentation::channel();
    let tab = if is_job {
        jobs::open_tab(server, &backend, &id, notify.clone())
            .await
            .unwrap()
    } else {
        build_tab(server, &backend, db.clone(), id.clone())
            .await
            .unwrap()
    };
    let mut app = App::new(HashSet::from(["a".into()]), tab);
    let (approval, _) = mpsc::channel(8);
    let (models, _) = mpsc::channel(4);
    app.input = "frame steering one".into();
    app.cursor = app.input.len();
    assert!(
        input::handle_chat_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT))
            .is_none()
    );
    app.input.push_str("frame steering two");
    app.cursor = app.input.len();
    let action =
        input::handle_chat_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
    handle_chat_action(
        action,
        &mut app,
        server,
        &backend,
        &built.secret_store,
        &approval,
        &notify,
        &models,
    );
    let result = tokio::time::timeout(Duration::from_secs(10), app.operations.recv())
        .await
        .unwrap()
        .unwrap();
    operations::apply(&mut app, result);
    let mut pending = build_tab(server, &backend, db.clone(), id.clone())
        .await
        .unwrap();
    if is_job {
        pending.job = Some(jobs::JobTab {
            state: Some(JobState::StartedUnknown {
                attempt_id: Session::steering_attempts(&db)
                    .await
                    .unwrap()
                    .pop()
                    .unwrap(),
                activity_recent: true,
            }),
            details: false,
        });
    }
    app.tabs[0] = pending;
    assert_eq!(app.tabs[0].live.telemetry.as_ref().unwrap().totals.calls, 1);
    steering_frame(
        &mut app,
        &["frame steering one", "frame steering two"],
        true,
    );
    assert_eq!(calls.lock().unwrap().len(), 1);
    release[0].add_permits(1);
    tokio::time::timeout(Duration::from_secs(10), started[1].acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    // The pinned read updates telemetry before close/reopen through each real opener.
    refresh::fixture_reload(&mut app, |_, _| refresh::Resolved {
        effective_model: "stub".into(),
        context_budget: 32_000,
        roster: vec![],
    })
    .await;
    assert_eq!(app.tabs[0].live.telemetry.as_ref().unwrap().totals.calls, 2);
    assert!(app.tabs[0].live.telemetry.as_ref().unwrap().last_calls["a"].context_estimated);
    let screen = steering_frame(
        &mut app,
        &[
            "frame provisional",
            "frame steering one",
            "frame steering two",
        ],
        false,
    );
    assert!(screen.find("frame provisional") < screen.find("frame steering one"));
    assert!(
        !screen.contains("frame continued"),
        "promotion cannot wait for response"
    );
    app.close_tab_at(0);
    let reopened = if is_job {
        jobs::open_tab(server, &backend, &id, notify).await.unwrap()
    } else {
        build_tab(server, &backend, db.clone(), id.clone())
            .await
            .unwrap()
    };
    app.push_tab(reopened);
    assert_eq!(app.tabs[0].live.telemetry.as_ref().unwrap().totals.calls, 2);
    steering_frame(
        &mut app,
        &[
            "frame provisional",
            "frame steering one",
            "frame steering two",
        ],
        false,
    );
    let requests = calls.lock().unwrap().clone();
    assert!(
        !requests[0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["content"]
                .as_str()
                .is_some_and(|t| t.contains("frame steering")))
    );
    let messages = requests[1]["messages"].as_array().unwrap();
    assert_eq!(messages[messages.len() - 2]["content"], "frame provisional");
    assert_eq!(
        messages[messages.len() - 1]["content"],
        "frame steering one\nframe steering two"
    );
    release[1].add_permits(1);
    (&mut stub.task.0).await.unwrap();
    if is_job {
        assert!(
            server
                .wait_job(&id, Duration::from_secs(10))
                .await
                .unwrap()
                .state
                .is_terminal()
        );
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if Session::steering_attempts(&db).await.unwrap().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let mut final_tab = build_tab(server, &backend, db, id.clone()).await.unwrap();
    if is_job {
        final_tab.job = Some(jobs::JobTab {
            state: Some(JobState::Succeeded {
                text: Some("frame continued".into()),
            }),
            details: false,
        });
    }
    app.tabs[0] = final_tab;
    assert_eq!(
        app.tabs[0].live.telemetry.as_ref().unwrap().totals.calls,
        2,
        "steering display and terminal settlement cannot duplicate usage"
    );
    let screen = steering_frame(
        &mut app,
        &["frame provisional", "frame steering one", "frame continued"],
        false,
    );
    assert!(screen.find("frame steering one") < screen.find("frame continued"));
    assert_eq!(calls.lock().unwrap().len(), 2);
    built.shutdown().await;
}

#[tokio::test]
async fn busy_steering_publication_after_close_or_retry_is_not_an_idle_turn() {
    let dir = tempfile::tempdir().unwrap();
    let built = runtime(dir.path()).await;
    let (id, db) = built
        .server
        .registry()
        .create_session(Some("tui"))
        .await
        .unwrap();
    let mut session = Session::new(id, db.clone()).await;
    let request = session
        .add_entry(SessionEntry {
            sender: "user".into(),
            content: "original".into(),
            timestamp: chrono::Utc::now(),
            entry_type: EntryType::Message,
            metadata: None,
            routing: None,
        })
        .await
        .unwrap();
    let attempt = session.start_turn_attempt(request.clone()).await.unwrap();
    session.complete_turn_attempt(&attempt, None).await.unwrap();
    let retry = Arc::new(tokio::sync::Mutex::new(None));
    let error = jobs::send(
        db.clone(),
        retry.clone(),
        "recover this text".into(),
        false,
        Some(attempt.attempt_id.clone()),
        true,
    )
    .await
    .err()
    .unwrap();
    assert!(error.contains("refused before publication"), "{error}");
    assert!(
        retry.lock().await.is_none(),
        "definite refusal cannot trap the recovered draft behind an uncertain ID"
    );
    assert!(session.turn_inputs().await.unwrap().is_empty());
    let newer = session.start_turn_attempt(request).await.unwrap();
    assert!(
        jobs::send(
            db.clone(),
            retry.clone(),
            "stale steering".into(),
            false,
            Some(attempt.attempt_id),
            true
        )
        .await
        .is_err()
    );
    assert!(
        session.turn_inputs().await.unwrap().is_empty(),
        "old intent cannot silently target a newer attempt"
    );
    session.complete_turn_attempt(&newer, None).await.unwrap();
    assert_eq!(
        Session::new(session.conversation_id.clone(), db.clone())
            .await
            .entries()
            .len(),
        1
    );
    assert!(matches!(
        jobs::send(
            db.clone(),
            retry,
            "explicit new idle input".into(),
            false,
            None,
            false
        )
        .await
        .unwrap(),
        operations::Effect::Sent
    ));
    assert_eq!(
        Session::new(session.conversation_id, db)
            .await
            .entries()
            .len(),
        2,
        "only a later explicit idle action starts a new turn"
    );
    built.shutdown().await;
}

#[tokio::test]
async fn opened_tab_applies_latest_projection_after_insertion() {
    let dir = tempfile::tempdir().unwrap();
    let built = runtime(dir.path()).await;
    let server = built.server.clone();
    let backend = BackendManager::new(&None, built.secret_store.clone());
    let (_, db) = server.registry().create_session(Some("tui")).await.unwrap();
    let id = db.root_id().to_string();
    let (approval, _approvals) = mpsc::channel(8);
    let (notify, wake) = presentation::channel();
    let (ready, prepared) = oneshot::channel();
    let (release, gate) = oneshot::channel();
    let mut app = App::hub(HashSet::new());
    let opening = db.clone();
    let render_backend = backend.clone();
    operations::submit(&mut app, false, None, async move {
        let tab = open_live_tab(server, backend, opening, approval, notify).await?;
        ready.send(()).unwrap();
        gate.await.unwrap();
        Ok(operations::Effect::Opened(Box::new(tab)))
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), prepared)
        .await
        .unwrap()
        .unwrap();
    chaz_core::session::update_meta_on_db(&db, |m| m.name = Some("written while opening".into()))
        .await
        .unwrap();
    release.send(()).unwrap();
    let completion = app.operations.recv().await.unwrap();
    operations::apply(&mut app, completion);
    assert_eq!(app.active().session_db_id, id);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !presentation::apply_latest(&mut app, |app, idx| {
            refresh::derive_tab(app, &built.server, &render_backend, idx);
        }) {
            wake.notified().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        app.active().session_name.as_deref(),
        Some("written while opening")
    );
    drop(app);
    built.shutdown().await;
}

#[tokio::test]
async fn nested_tool_initial_and_reopened_tab_preserve_evidence_not_expansion() {
    use chaz_core::session::{
        TurnCallIdentity, TurnRequestId, TurnTranscriptMessage, TurnTranscriptRecord,
    };
    let dir = tempfile::tempdir().unwrap();
    let built = runtime(dir.path()).await;
    let backend = BackendManager::new(&None, built.secret_store.clone());
    let (_, db) = built.registry.create_session(Some("tui")).await.unwrap();
    let id = db.root_id().to_string();
    let session = Session::new(chaz_core::types::ConversationId(id.clone()), db.clone()).await;
    let attempt = session
        .start_turn_attempt(TurnRequestId::parse("request"))
        .await
        .unwrap();
    let call = chaz_core::runtime::ToolCallRequest {
        id: "call".into(),
        name: "query".into(),
        arguments: "{}".into(),
    };
    session
        .append_turn_transcript(
            TurnTranscriptRecord {
                request_id: attempt.request_id,
                attempt_id: attempt.attempt_id,
                sequence: 0,
                timestamp: chrono::Utc::now(),
                identity: Some(TurnCallIdentity {
                    agent: "chaz".into(),
                    requested_model: "fixture".into(),
                    execution_id: None,
                }),
                message: TurnTranscriptMessage::ModelResponse {
                    model_sequence: 0,
                    content: None,
                    tool_calls: vec![call],
                    provider_extra: Default::default(),
                    metadata: None,
                    terminal: false,
                },
            },
            vec![SessionEntry {
                sender: "chaz".into(),
                content: "query({})".into(),
                timestamp: chrono::Utc::now(),
                entry_type: EntryType::ToolCall,
                metadata: None,
                routing: None,
            }],
        )
        .await
        .unwrap();
    for _ in 0..2 {
        let mut tab = build_tab(&built.server, &backend, db.clone(), id.clone())
            .await
            .unwrap();
        assert_eq!(tab.live.tool_activity.items.len(), 1);
        assert_eq!(tab.live.entry_ids.len(), tab.entries.len());
        assert!(tab.live.tool_activity.runs[0].active);
        assert!(tab.live.expanded_runs.is_empty());
        assert!(tab.live.expanded_tools.is_empty());
        tab.live
            .expanded_runs
            .insert(tab.live.tool_activity.runs[0].key.clone());
        tab.live
            .expanded_tools
            .insert(tab.live.tool_activity.items[0].key.clone());
        // Closing this tab drops choices, never the persisted call.
    }
    built.shutdown().await;
}
