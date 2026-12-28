//! Ready-state TUI loop and owned runtime teardown.
//!
//! Child module of `tui` so the impl retains access to `TuiBridge`/`App`
//! private state and the module-level render/terminal helpers via
//! `use super::*`.

use super::*;
use crossterm::event::{MouseButton, MouseEventKind};

/// Upper bound on actions handled between two frames, so a flood of input
/// still repaints regularly.
const MAX_ACTIONS_PER_FRAME: usize = 64;

#[derive(PartialEq, Eq)]
pub(super) struct Navigation(TuiMode, Option<u64>, usize, usize, usize);

impl Navigation {
    pub(super) fn capture(app: &App) -> Self {
        Self(
            app.mode,
            app.focused_incarnation(),
            app.peer_settings_index,
            app.session_settings_index,
            app.peer_agents_cursor,
        )
    }

    pub(super) fn finish(self, app: &mut App) {
        if self != Self::capture(app) {
            app.navigation_generation += 1;
            // A background operation can replace the overlay's caller.
            if matches!(
                app.overlay,
                Some(
                    Overlay::ContextHelp(_)
                        | Overlay::SessionPreview(_)
                        | Overlay::Branches { .. }
                        | Overlay::CommandPalette(_)
                )
            ) {
                app.overlay = None;
            }
        }
    }
}

pub(super) fn dispatch_mouse(
    app: &mut App,
    event: MouseEvent,
    needs_draw: bool,
    draw: impl FnOnce(&mut App) -> anyhow::Result<()>,
) -> anyhow::Result<Option<input::MouseOutcome>> {
    let approval_at = |app: &App| match input::click_target_at(app, event.column, event.row) {
        target @ Some(
            ClickTarget::ApprovalApprove
            | ClickTarget::ApprovalDeny
            | ClickTarget::ApprovalApproveAll,
        ) => target,
        _ => None,
    };
    let is_click = event.kind == MouseEventKind::Down(MouseButton::Left);
    let prior_target =
        if is_click && app.approval_input.is_some() && app.approval_input == app.approval_context()
        {
            approval_at(app)
        } else {
            None
        };
    let model_row_at = |app: &App| match input::click_target_at(app, event.column, event.row) {
        target @ Some(ClickTarget::ModelPickerSelect(..)) => target,
        _ => None,
    };
    let prior_model_row = if is_click { model_row_at(app) } else { None };
    // Draw first if earlier events in this batch moved the hit regions.
    if needs_draw
        && matches!(
            event.kind,
            MouseEventKind::Down(_) | MouseEventKind::Drag(_) | MouseEventKind::Up(_)
        )
    {
        draw(app)?;
    }
    // A queued click may now land on an approval that wasn't under the
    // pointer in the previous frame. Never treat that as a decision.
    if is_click && approval_at(app).is_some_and(|target| Some(target) != prior_target) {
        return Ok(None);
    }
    // Drawing for a queued click must not reinterpret an old model row
    // against the replacement catalog (even if that row is highlighted now).
    if is_click && model_row_at(app).is_some_and(|target| Some(target) != prior_model_row) {
        return Ok(None);
    }
    Ok(input::handle_mouse(app, event))
}

impl TuiBridge {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_ready(
        mut self,
        built: chaz_core::server::BuiltServer,
        runtime_path: std::path::PathBuf,
        terminal: &mut Terminal<ratatui::backend::CrosstermBackend<io::Stdout>>,
        mut terminal_io: supervised::TerminalIo,
        app: App,
        approval_tx: mpsc::Sender<TaggedApproval>,
        mut approval_rx: mpsc::Receiver<TaggedApproval>,
        notify_tx: presentation::Sender,
        notify_rx: Arc<tokio::sync::Notify>,
    ) -> anyhow::Result<()> {
        let mut server = built.server.clone();
        let mut runtime = Some(built);
        let mut components = components::Watches::new();
        let (connection_tx, mut connection_rx) = mpsc::channel(1);
        let mut probe_task: Option<supervised::Task<()>> = None;
        let mut runtime_task: Option<supervised::Task<()>> = None;
        let result = self
            .run_terminal(
                &mut server,
                &mut runtime,
                runtime_path,
                &connection_tx,
                &mut connection_rx,
                &mut probe_task,
                &mut runtime_task,
                terminal,
                &mut terminal_io.events,
                app,
                &approval_tx,
                &mut approval_rx,
                &notify_tx,
                &notify_rx,
                &mut components,
            )
            .await;
        drop(terminal_io);
        if let Ok(Some(report)) = &result {
            eprintln!("{report}");
        }
        // The terminal state has retired its registrations. A native read
        // that began verification must still publish before it can be dropped.
        components.shutdown().await;
        notify_tx.drain().await;
        if let Some(mut task) = probe_task.take() {
            task.0.abort();
            let _ = (&mut task.0).await;
        }
        // Reconstruction may include writes: joining it is not cancellation or
        // rollback. The terminal has already been restored on all exit paths.
        if let Some(mut task) = runtime_task.take() {
            // Drain the bounded result channel while joining; otherwise a
            // completed worker could block shutdown sending its owned result.
            loop {
                tokio::select! {
                    _ = &mut task.0 => break,
                    Some(message) = connection_rx.recv() => {
                        if let reconnect::ResultMessage::Rebuilt(Ok(replacement)) = message {
                            replacement.shutdown().await;
                        }
                    }
                }
            }
        }
        while let Ok(message) = connection_rx.try_recv() {
            if let reconnect::ResultMessage::Rebuilt(Ok(replacement)) = message {
                replacement.shutdown().await;
            }
        }
        if let Some(built) = runtime {
            built.shutdown().await;
        }
        result.map(|_| ())
    }
}

impl TuiBridge {
    /// Own the live terminal separately from the joined runtime shutdown.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_terminal<B: ratatui::backend::Backend>(
        &mut self,
        server: &mut Arc<Server>,
        runtime: &mut Option<chaz_core::server::BuiltServer>,
        runtime_path: std::path::PathBuf,
        connection_tx: &mpsc::Sender<reconnect::ResultMessage>,
        connection_rx: &mut mpsc::Receiver<reconnect::ResultMessage>,
        probe_task: &mut Option<supervised::Task<()>>,
        runtime_task: &mut Option<supervised::Task<()>>,
        terminal: &mut Terminal<B>,
        events: &mut TerminalInput,
        app: App,
        approval_tx: &mpsc::Sender<TaggedApproval>,
        approval_rx: &mut mpsc::Receiver<TaggedApproval>,
        notify_tx: &presentation::Sender,
        notify_rx: &tokio::sync::Notify,
        components: &mut components::Watches,
    ) -> anyhow::Result<Option<String>>
    where
        B::Error: Into<anyhow::Error>,
    {
        let mut reconnect_allowed = true;
        let mut reconnect_attempt = 0u32;
        let mut retry_at = None;
        let mut missed_probe = false;
        let mut app = app;
        let mut backend = BackendManager::new(&self.config.backends, self.secrets.clone());
        refresh::derive_models(&mut app, server, &backend);
        // One-shot-style delivery of background model catalog fetches.
        // Buffered so a force-refresh kicked off mid-render doesn't block.
        let (models_tx, mut models_rx) = mpsc::channel::<ModelCatalog>(4);
        let (workers_tx, mut workers_rx) = mpsc::channel(8);
        let (peer_pages_tx, mut peer_pages_rx) = mpsc::channel(1);
        let (session_pages_tx, mut session_pages_rx) = mpsc::channel(1);
        let (jobs_tx, mut jobs_rx) = mpsc::channel::<jobs::Loaded>(1);

        // An ordinary launch opens the hub — even on an empty install — and
        // creates nothing. The catalog loads in the background.
        if app.tabs.is_empty() {
            open_session_picker(&mut app);
        }

        let mut activity_tick = tokio::time::interval(reconnect::PROBE_INTERVAL);
        activity_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut first_ready_frame = true;
        let mut needs_draw = true;
        let mut draining_approval = None;
        'run: loop {
            needs_draw |= components.apply_latest(&mut app, server, &backend);
            needs_draw |= presentation::apply_latest(&mut app, |app, idx| {
                refresh::derive_tab(app, server, &backend, idx);
                app.update_picker_pin(server);
            });
            operations::cancel_closed_reads(&mut app);
            workers::update(&mut app, server, &workers_tx);
            app.ensure_view();
            peer_pages::update(&mut app, server, &peer_pages_tx);
            session_pages::update(&mut app, server, &backend, &session_pages_tx);
            input::sync_files(&mut app, false);
            if !app.backend_available
                && reconnect_allowed
                && retry_at.is_none()
                && runtime_task.is_none()
                && !app.operations.is_pending()
            {
                *runtime_task = Some(reconnect::spawn_rebuild(
                    runtime.take(),
                    self.config.clone(),
                    runtime_path.clone(),
                    connection_tx,
                ));
            }
            if needs_draw {
                terminal
                    .draw(|f| {
                        theme::paint_canvas(f);
                        view::ui(f, &mut app, server, &backend, &self.config);
                    })
                    .map_err(Into::into)?;
                let visible = app.reconcile_approval_frame();
                draining_approval = match visible {
                    Some(context) if app.approval_input.is_none() => draining_approval
                        .filter(|(previous, _)| *previous == context)
                        .or_else(|| Some((context, events.fence()))),
                    _ => None,
                };
                if first_ready_frame {
                    tracing::info!("TUI ready frame drawn");
                    first_ready_frame = false;
                }
                needs_draw = false;
            }
            components.sync_picker(&mut app, server);
            components.sync_agents(&mut app, server);

            if app.mode == TuiMode::Jobs
                && app.jobs.data.observed_at.is_none()
                && app.jobs.error.is_none()
            {
                jobs::refresh(&mut app, server, &jobs_tx);
            }
            // Block for one action, then drain whatever else is already
            // queued (bounded) before drawing again, so a burst of keys,
            // wheel notches or session writes costs one frame, not one each.
            // Inputs and operation results remain separate from projections.
            for batch_slot in 0..MAX_ACTIONS_PER_FRAME {
                let overdue = presentation::next_overdue(&app);
                let tool_status = app
                    .tabs
                    .get_mut(app.active_tab)
                    .and_then(|tab| tab.live.observation.as_mut())
                    .and_then(|obs| obs.active_tool.as_mut());
                let action = tokio::select! {
                    event = events.next() => Action::Terminal(event?),
                    Ok(()) = async {
                        match tool_status {
                            Some(rx) => rx.changed().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        needs_draw = true;
                        break;
                    },
                    Some(msg) = connection_rx.recv() => Action::Connection(msg),
                    Some(msg) = app.operations.recv() => Action::Operation(msg),
                    _ = notify_rx.notified() => {
                        needs_draw = true;
                        break;
                    },
                    _ = components.changed() => break,
                    Some(msg) = approval_rx.recv() => Action::ApprovalRequest(msg),
                    result = app.files.receive() => Action::FilesIndexed(result),
                    Some(res) = models_rx.recv() => Action::ModelsFetched(res),
                    Some(loaded) = peer_pages_rx.recv() => Action::PeerPage(loaded),
                    Some(loaded) = session_pages_rx.recv() => Action::SessionPage(loaded),
                    result = session_preview::receive(&mut app.overlay) => Action::SessionPreview(result),
                    Some(loaded) = workers_rx.recv() => Action::WorkersLoaded(loaded),
                    Some(loaded) = jobs_rx.recv() => Action::JobsLoaded(loaded),
                    _ = activity_tick.tick() => {
                        needs_draw |= workers::age(&mut app);
                        // Don't feed periodic read retries into an overdue
                        // probe or a socket that has just missed a deadline.
                        if app.backend_available && probe_task.is_none() && !missed_probe {
                            if app.mode == TuiMode::Jobs {
                                jobs::refresh(&mut app, server, &jobs_tx);
                            }
                            reconnect::request_tabs(
                                &mut app, server, &backend, approval_tx, notify_tx, connection_tx,
                            );
                            let now = chrono::Utc::now();
                            needs_draw |= refresh::age_activity(&mut app, now);
                            needs_draw |= refresh::age_steering(&mut app, now);
                        }
                        if app.backend_available && probe_task.is_none()
                            && server.registry().instance().remote_connection().is_some()
                        {
                            *probe_task = Some(reconnect::spawn_probe(server, connection_tx));
                        }
                        needs_draw |= app.operations.warn_if_late();
                        continue;
                    },
                    _ = tokio::time::sleep_until(overdue.unwrap_or_else(tokio::time::Instant::now)), if overdue.is_some() => {
                        presentation::mark_overdue(&mut app, tokio::time::Instant::now());
                        needs_draw = true;
                        break;
                    },
                    _ = tokio::time::sleep_until(retry_at.unwrap_or_else(tokio::time::Instant::now)), if retry_at.is_some() => {
                        retry_at = None;
                        break;
                    },
                    // Nothing else is ready: end the batch and draw.
                    _ = std::future::ready(()), if batch_slot > 0 => break,
                };
                let action = match action {
                    Action::Terminal(TerminalEvent::Drained(fence)) => {
                        if let Some((context, expected)) = draining_approval
                            && fence == expected
                        {
                            app.approval_input =
                                (app.visible_approval() == Some(context)).then_some(context);
                            if app.approval_input.is_some() {
                                tracing::debug!(fence, "TUI approval input armed");
                            }
                            draining_approval = None;
                        }
                        continue;
                    }
                    Action::Terminal(TerminalEvent::Event(Event::Key(key))) => Action::Key(key),
                    Action::Terminal(TerminalEvent::Event(Event::Mouse(m)))
                        if input::mouse_is_actionable(&m) =>
                    {
                        Action::Mouse(m)
                    }
                    Action::Terminal(TerminalEvent::Event(Event::Resize(..))) => {
                        app.disarm_approval();
                        app.approval_scroll = Default::default();
                        if let Some(Overlay::CommandPalette(palette)) = app.overlay.as_mut() {
                            palette.invalidate_layout();
                        }
                        draining_approval = None;
                        needs_draw = true;
                        // Buffered keys and wheel events can use the previous
                        // Settings geometry unless we repaint before dispatch.
                        break;
                    }
                    Action::Terminal(TerminalEvent::Event(Event::Paste(text))) => {
                        Action::Paste(text)
                    }
                    Action::Terminal(_) => continue,
                    action => action,
                };
                let redraw_before_mouse = std::mem::replace(&mut needs_draw, true);

                let approval_before = app.approval_context();
                let confirming = app.approval_code.is_some();
                let navigation_before = Navigation::capture(&app);
                let mut palette_opened = false;
                match action {
                    Action::Terminal(_) => unreachable!(),
                    Action::Paste(text) => input::handle_paste(&mut app, text),
                    Action::FilesIndexed(result) => app.files.finish(result),
                    Action::Key(key) => {
                        app.selection.clear();
                        if key.code == KeyCode::Char('c')
                            && key.modifiers.contains(KeyModifiers::CONTROL)
                        {
                            app.should_quit = app.operations.request_exit();
                        } else if app.mode == TuiMode::NewSession {
                            creation::handle_key(&mut app, key);
                            if app.mode == TuiMode::SessionPicker {
                                open_session_picker(&mut app);
                            }
                        } else if app.settings_too_small() && key.code != KeyCode::Esc {
                            // Only safe cancellation and the existing quit path remain live.
                            continue;
                        } else if app.overlay.is_some() {
                            match input::handle_overlay_key(&mut app, key) {
                                input::OverlayKey::Palette(action) => {
                                    command_palette::dispatch(
                                        action,
                                        &mut app,
                                        server,
                                        &backend,
                                        &self.secrets,
                                        approval_tx,
                                        notify_tx,
                                        &models_tx,
                                    );
                                    if app.mode == TuiMode::Jobs {
                                        jobs::refresh(&mut app, server, &jobs_tx);
                                    }
                                }
                                input::OverlayKey::Chat(action) => {
                                    handle_chat_action(
                                        action,
                                        &mut app,
                                        server,
                                        &backend,
                                        &self.secrets,
                                        approval_tx,
                                        notify_tx,
                                        &models_tx,
                                    );
                                    if app.mode == TuiMode::Jobs {
                                        jobs::refresh(&mut app, server, &jobs_tx);
                                    }
                                }
                                input::OverlayKey::RenameSubmit {
                                    session_db_id,
                                    name,
                                } => {
                                    apply_picker_rename(&mut app, server, session_db_id, name);
                                }
                                _ => continue,
                            }
                        } else if app.field_sheet.is_some()
                            && key.modifiers.contains(KeyModifiers::CONTROL)
                        {
                            continue;
                        } else if key.code == KeyCode::Char('g')
                            && key.modifiers.contains(KeyModifiers::CONTROL)
                        {
                            app.mode = if app.mode == TuiMode::Jobs {
                                TuiMode::Chat
                            } else {
                                TuiMode::Jobs
                            };
                            app.ensure_view();
                            if app.mode == TuiMode::Jobs {
                                jobs::refresh(&mut app, server, &jobs_tx);
                            }
                        } else if key.code == KeyCode::F(2) {
                            if app.mode == TuiMode::Jobs {
                                app.jobs.details = !app.jobs.details;
                                app.jobs.detail_scroll = 0;
                            } else if app.mode == TuiMode::Chat {
                                jobs::toggle_tab_details(app.active_mut());
                            }
                        } else if key.code == KeyCode::Char('d')
                            && key.modifiers.contains(KeyModifiers::CONTROL)
                        {
                            app.debug_mode = !app.debug_mode;
                        } else if key.code == KeyCode::Char('w')
                            && key.modifiers.contains(KeyModifiers::CONTROL)
                        {
                            if app.mode == TuiMode::Chat {
                                app.close_tab_at(app.active_tab);
                            }
                        } else if key.code == KeyCode::Char('s')
                            && key.modifiers.contains(KeyModifiers::CONTROL)
                        {
                            // Ctrl+S opens Settings, picking scope from the
                            // current mode. Chat → Session (routed through
                            // ChatAction so the meta snapshot gets seeded);
                            // picker → Peer (no snapshot needed). Already in
                            // Settings or the model picker? No-op — Esc exits.
                            match app.mode {
                                TuiMode::Chat => {
                                    handle_chat_action(
                                        ChatAction::OpenSettings(SettingsScope::Session),
                                        &mut app,
                                        server,
                                        &backend,
                                        &self.secrets,
                                        approval_tx,
                                        notify_tx,
                                        &models_tx,
                                    );
                                }
                                TuiMode::SessionPicker => {
                                    app.open_settings(SettingsScope::Peer, TuiMode::SessionPicker);
                                }
                                TuiMode::NewSession
                                | TuiMode::Jobs
                                | TuiMode::ModelPicker
                                | TuiMode::Settings(_) => {}
                            }
                        } else if command_palette::handle_shortcut(&mut app, key) {
                            palette_opened =
                                matches!(app.overlay, Some(Overlay::CommandPalette(_)));
                        } else if key.code == KeyCode::Char('h')
                            && key.modifiers.contains(KeyModifiers::CONTROL)
                        {
                            cycle_tab(&mut app, -1);
                        } else if key.code == KeyCode::Char('l')
                            && key.modifiers.contains(KeyModifiers::CONTROL)
                        {
                            cycle_tab(&mut app, 1);
                        } else {
                            match app.mode {
                                TuiMode::NewSession => creation::handle_key(&mut app, key),
                                TuiMode::Jobs => jobs::handle_key(
                                    &mut app, key, server, &backend, notify_tx, &jobs_tx,
                                ),
                                TuiMode::Chat => {
                                    if let Some(chat_action) = input::handle_chat_key(&mut app, key)
                                    {
                                        handle_chat_action(
                                            chat_action,
                                            &mut app,
                                            server,
                                            &backend,
                                            &self.secrets,
                                            approval_tx,
                                            notify_tx,
                                            &models_tx,
                                        );
                                    }
                                }
                                TuiMode::SessionPicker => {
                                    if key.code == KeyCode::Char('i') && key.modifiers.is_empty() {
                                        session_preview::open(&mut app, server);
                                    } else if key.code == KeyCode::Char('o')
                                        && key.modifiers.is_empty()
                                    {
                                        components.toggle_picker_order(&mut app, server);
                                    } else if let Some(selected) =
                                        input::handle_picker_key(&mut app, key)
                                    {
                                        dispatch_picker_selection(
                                            selected,
                                            &mut app,
                                            server,
                                            &backend,
                                            approval_tx,
                                            notify_tx,
                                        );
                                    }
                                }
                                TuiMode::ModelPicker => {
                                    match input::handle_model_picker_key(&mut app, key) {
                                        input::ModelPickerKey::Select(model_id) => {
                                            dispatch_model_selection(
                                                model_id,
                                                &mut app,
                                                server,
                                                &backend,
                                                &self.secrets,
                                                approval_tx,
                                                notify_tx,
                                            );
                                        }
                                        input::ModelPickerKey::Refresh => {
                                            // Force a live re-pull: drop the
                                            // in-memory session catalog so the
                                            // fetch can't short-circuit.
                                            app.session_catalog = None;
                                            spawn_catalog_load(
                                                &mut app,
                                                backend.clone(),
                                                models_tx.clone(),
                                            );
                                        }
                                        input::ModelPickerKey::None => {}
                                    }
                                }
                                TuiMode::Settings(scope) => {
                                    let outcome = input::handle_settings_key(&mut app, key, scope);
                                    handle_settings_outcome(
                                        outcome,
                                        &mut app,
                                        server,
                                        &backend,
                                        &self.secrets,
                                        approval_tx,
                                        notify_tx,
                                        &models_tx,
                                    );
                                }
                            }
                        }
                    }
                    Action::Mouse(m) => {
                        if let Some(outcome) =
                            dispatch_mouse(&mut app, m, redraw_before_mouse, |app| {
                                terminal
                                    .draw(|f| {
                                        theme::paint_canvas(f);
                                        view::ui(f, app, server, &backend, &self.config);
                                    })
                                    .map_err(Into::into)?;
                                let visible = app.reconcile_approval_frame();
                                if draining_approval
                                    .is_some_and(|(context, _)| visible != Some(context))
                                {
                                    draining_approval = None;
                                }
                                Ok(())
                            })?
                        {
                            match outcome {
                                input::MouseOutcome::Chat(action) => handle_chat_action(
                                    action,
                                    &mut app,
                                    server,
                                    &backend,
                                    &self.secrets,
                                    approval_tx,
                                    notify_tx,
                                    &models_tx,
                                ),
                                input::MouseOutcome::Copy(text) => {
                                    selection::request_clipboard(&text);
                                }
                                input::MouseOutcome::PickerOpenSelected => {
                                    let selected = app.picker_selection();
                                    dispatch_picker_selection(
                                        selected,
                                        &mut app,
                                        server,
                                        &backend,
                                        approval_tx,
                                        notify_tx,
                                    );
                                }
                                input::MouseOutcome::TabActivate(i) => {
                                    if i < app.tabs.len() {
                                        app.set_active_tab(i);
                                    }
                                }
                                input::MouseOutcome::TabClose(i) => {
                                    app.close_tab_at(i);
                                }
                                input::MouseOutcome::ModelPickerOpenSelected => {
                                    if let Some(model_id) = app.model_picker_selection() {
                                        dispatch_model_selection(
                                            model_id,
                                            &mut app,
                                            server,
                                            &backend,
                                            &self.secrets,
                                            approval_tx,
                                            notify_tx,
                                        );
                                    }
                                }
                            }
                        }
                    }
                    Action::Connection(msg) => match msg {
                        reconnect::ResultMessage::Probe(result) => {
                            *probe_task = None;
                            use reconnect::ProbeFailure;
                            let reason = match result {
                                Ok(()) => {
                                    missed_probe = false;
                                    None
                                }
                                Err(ProbeFailure::Deadline) if missed_probe => {
                                    tracing::warn!(
                                        "TUI service unresponsive after two health-probe deadlines"
                                    );
                                    Some("Backend unresponsive")
                                }
                                Err(ProbeFailure::Deadline) => {
                                    missed_probe = true;
                                    tracing::warn!(
                                        "TUI service health probe timed out; confirming before reconnect"
                                    );
                                    None
                                }
                                Err(ProbeFailure::Disconnected(error)) => {
                                    tracing::warn!("TUI service disconnected: {error}");
                                    Some("Backend disconnected")
                                }
                                Err(ProbeFailure::Other(error)) => {
                                    missed_probe = false;
                                    tracing::warn!("Service health read failed: {error}");
                                    None
                                }
                            };
                            if let Some(reason) = reason {
                                missed_probe = false;
                                reconnect::disconnect(&mut app, reason);
                                components.disconnect();
                                if let Some(connection) =
                                    server.registry().instance().remote_connection()
                                {
                                    connection.retire();
                                }
                            }
                        }
                        reconnect::ResultMessage::Rebuilt(result) => {
                            *runtime_task = None;
                            match result {
                                Ok(replacement) => {
                                    reconnect_attempt = 0;
                                    *server = replacement.server.clone();
                                    self.secrets = replacement.secret_store.clone();
                                    backend = BackendManager::new(
                                        &self.config.backends,
                                        self.secrets.clone(),
                                    );
                                    reconnect::connected(&mut app);
                                    reconnect::request_tabs(
                                        &mut app,
                                        server,
                                        &backend,
                                        approval_tx,
                                        notify_tx,
                                        connection_tx,
                                    );
                                    if app.mode == TuiMode::Jobs {
                                        jobs::refresh(&mut app, server, &jobs_tx);
                                    }
                                    *runtime = Some(*replacement);
                                    if app.mode == TuiMode::SessionPicker {
                                        open_session_picker(&mut app);
                                    }
                                }
                                Err((error, transient)) => {
                                    reconnect_allowed = transient;
                                    tracing::warn!(%error, "TUI service reconnect failed");
                                    if transient {
                                        retry_at = Some(
                                            tokio::time::Instant::now()
                                                + reconnect::retry_delay(reconnect_attempt),
                                        );
                                        reconnect_attempt = reconnect_attempt.saturating_add(1);
                                    } else {
                                        app.backend_notice = Some(format!(
                                            "Reconnect stopped · cached data stale: {error}"
                                        ));
                                    }
                                }
                            }
                        }
                        reconnect::ResultMessage::Tab { ticket, reopened } => {
                            reconnect::apply_retry(&mut app, ticket, *reopened);
                        }
                    },
                    Action::Operation(msg) => {
                        let first_new = app.tabs.len();
                        operations::apply(&mut app, msg);
                        // A new tab can share an Agent DB that was already
                        // observed. Use that accepted config without waiting
                        // for a new write to either database.
                        for idx in first_new..app.tabs.len() {
                            refresh::derive_tab(&mut app, server, &backend, idx);
                        }
                    }
                    Action::ApprovalRequest((id, observation_id, exchange)) => {
                        if let Some(idx) = app.tab_index_for(&id).filter(|&i| {
                            app.tabs[i].live.branch.is_none()
                                && app.tabs[i]
                                    .live
                                    .observation
                                    .as_ref()
                                    .is_some_and(|o| o.id == observation_id)
                        }) {
                            if idx == app.active_tab {
                                draining_approval = None;
                            }
                            app.install_approval(idx, exchange);
                        }
                        // Otherwise the exchange drops: no tab can answer it.
                    }
                    Action::PeerPage(loaded) => peer_pages::apply(&mut app, loaded),
                    Action::SessionPage(loaded) => session_pages::apply(&mut app, loaded),
                    Action::SessionPreview(result) => {
                        if let Some(Overlay::SessionPreview(preview)) = app.overlay.as_mut() {
                            preview.finish(result);
                        }
                    }
                    Action::WorkersLoaded(loaded) => workers::apply(&mut app, loaded),
                    Action::JobsLoaded(loaded) => jobs::apply_loaded(&mut app, loaded),
                    Action::ModelsFetched(res) => {
                        apply_model_catalog(&mut app, res);
                    }
                }

                peer_pages::update(&mut app, server, &peer_pages_tx);
                session_pages::update(&mut app, server, &backend, &session_pages_tx);

                navigation_before.finish(&mut app);
                if approval_before != app.approval_context() {
                    app.disarm_approval();
                    app.approval_scroll = Default::default();
                    draining_approval = None;
                } else if confirming != app.approval_code.is_some() {
                    draining_approval = None;
                }

                components.retire_picker_if_hidden(&mut app);
                input::sync_files(&mut app, false);

                if app.should_quit {
                    break 'run;
                }
                // Enter requires laid-out palette rows. Paint the newly opened
                // overlay before consuming the next key in a buffered chord.
                if palette_opened {
                    break;
                }
            }

            app.ensure_view();
        }

        let exit_report = app.operations.exit_report();
        drop(app);
        Ok(exit_report)
    }
}
