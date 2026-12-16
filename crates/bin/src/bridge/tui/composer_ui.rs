//! Focus-owned projection and local-only shortcut dispatch. No model submission.
use super::*;
use chaz_core::extension::composer::ComposerView;
use crossterm::event::KeyEventKind;
use std::sync::atomic::AtomicBool;

const NOT_APPLIED: &str = "Composer shortcut not applied; retry";
const BUSY: &str = "Composer shortcut busy; retry after it finishes";
const UNCONFIRMED: &str = "Composer shortcut outcome unknown; check state before using it again";

#[derive(PartialEq, Eq)]
struct Target {
    root: String,
    observation: u64,
    agent: String,
}

impl Target {
    fn current(app: &App) -> Option<Self> {
        let tab = app.current()?;
        (app.mode == TuiMode::Chat
            && app.backend_available
            && !app.should_quit
            && unobstructed(app)
            && !tab.live.unbound
            && !tab.live.rebind_needed
            && tab.job.is_none()
            && !tab.live.worker_observer
            && tab.live.branch.is_none())
        .then_some(())?;
        Some(Self {
            root: tab.session_db_id.clone(),
            observation: tab.live.observation.as_ref()?.id,
            agent: tab.current_agent.clone(),
        })
    }
}

fn unobstructed(app: &App) -> bool {
    app.overlay.is_none()
        && app.completion.is_none()
        && app.field_sheet.is_none()
        && !app.has_pending_approval()
        && !app.operations.is_pending()
        && app
            .current()
            .is_some_and(|tab| tab.live.error.is_none() && !tab.live.snapshot_overdue)
}

fn chord(key: KeyEvent) -> Option<u8> {
    match key.code {
        KeyCode::F(n @ 3..=12) if key.kind == KeyEventKind::Press && key.modifiers.is_empty() => {
            Some(n)
        }
        _ => None,
    }
}

enum Work {
    Read(supervised::Task<Result<ComposerView, String>>),
    Action(
        supervised::Task<ActionOutcome>,
        Arc<AtomicBool>,
        &'static str,
    ),
}

pub(super) enum ActionOutcome {
    Finished(Result<(), String>),
    Unconfirmed,
}

pub(super) enum Loaded {
    View(Result<ComposerView, String>),
    Action(ActionOutcome),
}

#[derive(Default)]
pub(super) struct Controller {
    target: Option<Target>,
    dirty: bool,
    work: Option<Work>,
}

impl Controller {
    pub(super) fn reconcile(
        &mut self,
        app: &mut App,
        available: bool,
        refresh_requested: bool,
    ) -> bool {
        let target = if available {
            Target::current(app)
        } else {
            None
        };
        if self.target == target {
            // Many watches can fire during one read. Publish its result for
            // this focus and schedule at most one follow-up, not a restart.
            self.dirty |= refresh_requested;
            return false;
        }
        self.retire_action();
        // Drop only the waiter, not admitted work. The new focus must not
        // wait for the old read or write to return before it can project.
        self.work = None;
        self.target = target;
        self.retry();
        let cleared_notice = clear_notice(app);
        (std::mem::take(&mut app.composer_view) != ComposerView::default()) || cleared_notice
    }

    pub(super) fn retry(&mut self) {
        self.dirty = true;
    }

    fn retire_action(&self) {
        if let Some(Work::Action(_, current, _)) = &self.work {
            current.store(false, Ordering::Release);
        }
    }

    pub(super) fn refresh(
        &mut self,
        app: &App,
        server: &Arc<Server>,
        source: &presentation::Sender,
    ) {
        if !self.dirty || self.work.is_some() || self.target.is_none() {
            return;
        }
        let tab = app.active();
        let db = tab.session_db.clone();
        let agent = tab.current_agent.clone();
        let server = server.clone();
        self.start_read(source, async move {
            server
                .composer_view(&db, &agent)
                .await
                .map_err(|e| e.to_string())
        });
    }

    fn start_read(
        &mut self,
        source: &presentation::Sender,
        read: impl Future<Output = Result<ComposerView, String>> + Send + 'static,
    ) {
        let pool = source.composer_reads.clone();
        self.dirty = false;
        self.work = Some(Work::Read(supervised::Task(tokio::spawn(async move {
            tokio::time::timeout(supervised::READ_TIMEOUT, pool.prepare(read))
                .await
                .map_err(|_| "Composer projection timed out".to_string())?
        }))));
    }

    pub(super) fn route_chat_key(
        &mut self,
        app: &mut App,
        server: &Arc<Server>,
        source: &presentation::Sender,
        key: KeyEvent,
    ) -> Option<ChatAction> {
        let action = input::handle_chat_key(app, key);
        if action.is_none() {
            self.handle_key(app, server, source, key);
        }
        action
    }

    fn handle_key(
        &mut self,
        app: &mut App,
        server: &Arc<Server>,
        source: &presentation::Sender,
        key: KeyEvent,
    ) {
        let Some(key) = chord(key) else {
            return;
        };
        if self.target.is_none() || self.target != Target::current(app) {
            return;
        }
        let Some(&owner) = app.composer_view.shortcuts.get(&key) else {
            return;
        };
        if matches!(self.work, Some(Work::Action(..))) {
            show_busy(app);
            return;
        }
        // Supersede a routine projection. Its admitted native read may still
        // drain, but it cannot publish over the action or its follow-up read.
        let tab = app.active();
        let db = tab.session_db.clone();
        let agent = tab.current_agent.clone();
        let server = server.clone();
        self.start_action(app, source, owner, move |guard| async move {
            server
                .apply_composer_key(&db, &agent, owner, key, || guard.load(Ordering::Acquire))
                .await
                .map_err(|e| e.to_string())
        });
    }

    fn start_action<F>(
        &mut self,
        app: &mut App,
        source: &presentation::Sender,
        owner: &'static str,
        action: impl FnOnce(Arc<AtomicBool>) -> F,
    ) where
        F: Future<Output = Result<(), String>> + Send + 'static,
    {
        let deadline = tokio::time::Instant::now() + supervised::READ_TIMEOUT;
        let current = Arc::new(AtomicBool::new(true));
        let guard = current.clone();
        // Never queue a second action behind a commit whose waiter retired.
        let Ok(admitted) = source
            .composer_writes
            .clone()
            .try_prepare(action(guard.clone()))
        else {
            show_busy(app);
            return;
        };
        clear_notice(app);
        self.work = Some(Work::Action(
            supervised::Task(tokio::spawn(async move {
                // Time out the waiter, not the commit. Retire the precommit
                // guard even if input/drawing delays consuming the outcome.
                let outcome = tokio::select! {
                    biased;
                    _ = tokio::time::sleep_until(deadline) => ActionOutcome::Unconfirmed,
                    result = admitted => ActionOutcome::Finished(result),
                };
                guard.store(false, Ordering::Release);
                outcome
            })),
            current,
            owner,
        ));
    }

    pub(super) async fn receive(&mut self) -> Loaded {
        match self.work.as_mut() {
            Some(Work::Read(task)) => {
                Loaded::View((&mut task.0).await.unwrap_or_else(|e| Err(e.to_string())))
            }
            Some(Work::Action(task, _, _)) => {
                Loaded::Action((&mut task.0).await.unwrap_or(ActionOutcome::Unconfirmed))
            }
            None => std::future::pending().await,
        }
    }

    pub(super) fn apply(&mut self, app: &mut App, loaded: Loaded) {
        let work = self.work.take();
        match loaded {
            Loaded::Action(outcome) => {
                let Some(Work::Action(_, current, owner)) = work else {
                    return;
                };
                current.store(false, Ordering::Release);
                if self.target.is_none() || self.target != Target::current(app) {
                    return;
                }
                let notice = match outcome {
                    ActionOutcome::Finished(Ok(())) => None,
                    ActionOutcome::Finished(Err(error)) => {
                        tracing::debug!(%error, "Composer shortcut not applied");
                        Some(NOT_APPLIED)
                    }
                    ActionOutcome::Unconfirmed => Some(UNCONFIRMED),
                };
                if let Some(notice) = notice {
                    app.operations.notice = Some(notice.into());
                    app.composer_view.rows.remove(owner);
                    app.composer_view
                        .shortcuts
                        .retain(|_, claim| *claim != owner);
                }
                self.retry();
            }
            Loaded::View(_)
                if !matches!(work, Some(Work::Read(_)))
                    || self.target.is_none()
                    || self.target != Target::current(app) => {}
            Loaded::View(result) => {
                let view = result.unwrap_or_else(|error| {
                    tracing::debug!(%error, "Composer projection unavailable");
                    ComposerView::default()
                });
                for diagnostic in &view.diagnostics {
                    if !app.composer_view.diagnostics.contains(diagnostic) {
                        tracing::warn!(%diagnostic, "Composer shortcut rejected");
                    }
                }
                app.composer_view = view;
            }
        }
    }
}

fn clear_notice(app: &mut App) -> bool {
    if matches!(
        app.operations.notice.as_deref(),
        Some(NOT_APPLIED | BUSY | UNCONFIRMED)
    ) {
        app.operations.notice = None;
        return true;
    }
    false
}

fn show_busy(app: &mut App) {
    if app.operations.notice.as_deref() != Some(UNCONFIRMED) {
        app.operations.notice = Some(BUSY.into());
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.retire_action();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn counter_view(count: u8) -> ComposerView {
        ComposerView {
            rows: BTreeMap::from([(
                "counter",
                chaz_core::extension::composer::ComposerText {
                    above: Some(format!("Count: {count}")),
                    below: Some("F4: increment".into()),
                },
            )]),
            shortcuts: BTreeMap::from([(4, "counter")]),
            ..Default::default()
        }
    }

    fn pending_read() -> Work {
        Work::Read(supervised::Task(tokio::spawn(std::future::pending())))
    }

    #[tokio::test]
    async fn composer_refresh_keeps_view_and_publishes_under_continuous_updates() {
        let (_instance, server, _, mut app) = view::list_tests::fixture().await;
        let (source, _) = presentation::channel();
        observe(&mut app, &source).await;
        let mut controller = Controller::default();
        controller.reconcile(&mut app, true, false);
        app.composer_view = counter_view(1);
        controller.refresh(&app, &server, &source);

        for _ in 0..3 {
            assert!(!controller.reconcile(&mut app, true, true));
            controller.refresh(&app, &server, &source);
            assert_eq!(app.composer_view, counter_view(1));
        }
        controller.apply(&mut app, Loaded::View(Ok(counter_view(2))));
        assert_eq!(app.composer_view, counter_view(2));
        assert!(controller.dirty, "overlap requests a follow-up read");
        controller.refresh(&app, &server, &source);
        assert!(matches!(controller.work, Some(Work::Read(_))));
        assert!(!controller.dirty, "refresh signals coalesce");
        controller.apply(&mut app, Loaded::View(Err("read failed".into())));
        assert_eq!(app.composer_view, ComposerView::default());

        controller.retry();
        controller.refresh(&app, &server, &source);
        controller.apply(&mut app, Loaded::View(Ok(counter_view(2))));
        assert_eq!(app.composer_view, counter_view(2));
        drop(app);
        source.drain().await;
    }

    async fn observe(app: &mut App, source: &presentation::Sender) {
        let tab = app.active_mut();
        tab.live.observation = Some(Observation {
            id: presentation::next_id(),
            watch: presentation::SessionWatch::open(&tab.session_db, source.clone(), false)
                .await
                .unwrap(),
            _forwarder: None,
        });
    }

    async fn assert_setup_available(source: &presentation::Sender) {
        let other = source.clone();
        tokio::time::timeout(
            supervised::READ_TIMEOUT,
            source.prepare(async move { other.prepare(async { Ok(()) }).await }),
        )
        .await
        .expect("stalled composer work consumed setup capacity")
        .unwrap();
    }

    #[tokio::test]
    async fn composer_chat_key_routing_respects_modal_and_host_keys() {
        let (_instance, server, _, mut app) = view::list_tests::fixture().await;
        let (source, _) = presentation::channel();
        observe(&mut app, &source).await;
        let mut controller = Controller::default();
        controller.reconcile(&mut app, true, false);
        app.composer_view = counter_view(1);
        let f4 = KeyEvent::new(KeyCode::F(4), KeyModifiers::NONE);

        app.overlay = Some(Overlay::Help { scroll: 0 });
        assert!(matches!(
            input::handle_overlay_key(&mut app, f4),
            input::OverlayKey::Consumed
        ));
        assert!(
            controller
                .route_chat_key(&mut app, &server, &source, f4)
                .is_none()
        );
        assert!(controller.work.is_none());
        app.overlay = None;

        let letter = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
        assert!(
            controller
                .route_chat_key(&mut app, &server, &source, letter)
                .is_none()
        );
        assert_eq!(app.input, "x");
        assert!(controller.work.is_none());
        controller.work = Some(pending_read());
        assert!(
            controller
                .route_chat_key(&mut app, &server, &source, f4)
                .is_none()
        );
        let Some(Work::Action(task, current, "counter")) = &mut controller.work else {
            panic!("displayed F4 did not supersede a routine read");
        };
        // No await after dispatch: the spawned action must not reach the real
        // account lock. The core fixture separately executes the mutation.
        task.0.abort();
        assert!(matches!((&mut task.0).await, Err(e) if e.is_cancelled()));
        let current = current.clone();
        controller.route_chat_key(&mut app, &server, &source, f4);
        assert_eq!(app.operations.notice.as_deref(), Some(BUSY));
        controller.reconcile(&mut app, true, true);
        assert!(current.load(Ordering::Acquire));
        assert_eq!(app.composer_view, counter_view(1));
        controller.apply(&mut app, Loaded::Action(ActionOutcome::Finished(Ok(()))));
        assert_eq!(app.operations.notice.as_deref(), Some(BUSY));
        assert!(controller.dirty);
        controller.refresh(&app, &server, &source);
        controller.apply(&mut app, Loaded::View(Ok(counter_view(2))));
        assert_eq!(app.composer_view, counter_view(2));
        assert_eq!(app.input, "x");

        controller.route_chat_key(&mut app, &server, &source, f4);
        let Some(Work::Action(task, _, "counter")) = &mut controller.work else {
            panic!("retry did not dispatch F4");
        };
        task.0.abort();
        assert!(matches!((&mut task.0).await, Err(e) if e.is_cancelled()));
        assert!(app.operations.notice.is_none());
        controller.reconcile(&mut app, true, true);
        controller.apply(
            &mut app,
            Loaded::Action(ActionOutcome::Finished(Err("lock busy".into()))),
        );
        controller.reconcile(&mut app, true, true);
        assert_eq!(app.operations.notice.as_deref(), Some(NOT_APPLIED));
        assert!(app.composer_view.rows.is_empty());
        assert!(app.composer_view.shortcuts.is_empty());
        drop(app);
        source.drain().await;
    }

    #[tokio::test]
    async fn composer_switch_retires_action_and_discards_old_projection() {
        let (_instance, server, _, mut app) = view::list_tests::fixture().await;
        let (tx, _) = presentation::channel();
        observe(&mut app, &tx).await;
        let (_, db) = server.registry().create_session(None).await.unwrap();
        app.push_tab(refresh::tests::tab("second", db));
        observe(&mut app, &tx).await;
        let mut controller = Controller::default();
        controller.reconcile(&mut app, true, false);

        let current = Arc::new(AtomicBool::new(true));
        controller.work = Some(Work::Action(
            supervised::Task(tokio::spawn(std::future::pending())),
            current.clone(),
            "old-owner",
        ));
        app.set_active_tab(0);
        controller.reconcile(&mut app, true, false);
        assert!(!current.load(Ordering::Acquire));

        assert!(controller.work.is_none());
        assert!(app.operations.notice.is_none());

        controller.work = Some(pending_read());
        app.set_active_tab(1);
        controller.reconcile(&mut app, true, false);
        controller.apply(&mut app, Loaded::View(Ok(counter_view(1))));
        assert_eq!(app.composer_view, ComposerView::default());

        let current = Arc::new(AtomicBool::new(true));
        controller.work = Some(Work::Action(
            supervised::Task(tokio::spawn(std::future::pending())),
            current.clone(),
            "counter",
        ));
        app.composer_view = counter_view(2);
        app.overlay = Some(Overlay::Help { scroll: 0 });
        controller.reconcile(&mut app, true, false);
        assert!(!current.load(Ordering::Acquire));
        assert_eq!(app.composer_view, ComposerView::default());
        assert!(controller.work.is_none());
        assert!(app.operations.notice.is_none());

        app.overlay = None;
        controller.reconcile(&mut app, true, false);
        controller.work = Some(pending_read());
        app.active_mut().live.snapshot_overdue = true;
        controller.reconcile(&mut app, true, false);
        app.active_mut().live.snapshot_overdue = false;
        controller.reconcile(&mut app, true, false);
        controller.apply(&mut app, Loaded::View(Ok(counter_view(1))));
        assert_eq!(app.composer_view, ComposerView::default());
        assert!(controller.dirty);
        // A fresh read after recovery can publish normally.
        controller.refresh(&app, &server, &tx);
        controller.apply(&mut app, Loaded::View(Ok(counter_view(2))));
        assert_eq!(app.composer_view, counter_view(2));
        drop(app);
        tx.drain().await;
    }

    #[tokio::test(start_paused = true)]
    async fn composer_stalled_action_times_out_and_switch_does_not_wait_for_commit() {
        let (_instance, server, _, mut app) = view::list_tests::fixture().await;
        let (source, _) = presentation::channel();
        observe(&mut app, &source).await;
        let (_, db) = server.registry().create_session(None).await.unwrap();
        app.push_tab(refresh::tests::tab("second", db));
        observe(&mut app, &source).await;
        let mut controller = Controller::default();
        controller.reconcile(&mut app, true, false);

        for switch in [false, true] {
            app.composer_view = counter_view(1);
            let (started, entered) = tokio::sync::oneshot::channel();
            let (release, stalled) = tokio::sync::oneshot::channel();
            let (completed, finished) = tokio::sync::oneshot::channel();
            controller.start_action(&mut app, &source, "counter", |guard| async move {
                assert!(guard.load(Ordering::Acquire));
                started.send(guard).unwrap();
                // Simulate a commit past the last focus check, holding its
                // admission slot until the operation finishes.
                stalled.await.unwrap();
                completed.send(()).unwrap();
                Err("late commit result".into())
            });
            let guard = entered.await.unwrap();
            if switch {
                app.set_active_tab(0);
                controller.reconcile(&mut app, true, false);
                assert!(controller.work.is_none());
                assert!(app.operations.notice.is_none());
            } else {
                let loaded =
                    tokio::time::timeout(supervised::READ_TIMEOUT * 2, controller.receive())
                        .await
                        .expect("controller still waiting for the stalled action");
                assert!(matches!(loaded, Loaded::Action(ActionOutcome::Unconfirmed)));
                assert!(
                    !guard.load(Ordering::Acquire),
                    "timeout must retire before apply"
                );
                controller.apply(&mut app, loaded);
                assert_eq!(app.operations.notice.as_deref(), Some(UNCONFIRMED));
            }
            assert!(!guard.load(Ordering::Acquire));
            assert_setup_available(&source).await;

            controller.refresh(&app, &server, &source);
            let loaded = controller.receive().await;
            assert!(matches!(loaded, Loaded::View(Ok(_))));
            controller.apply(&mut app, loaded);
            controller.start_action(&mut app, &source, "counter", |_| async {
                panic!("second action admitted behind stalled commit")
            });
            assert!(controller.work.is_none(), "action must not queue");
            let notice = Some(if switch { BUSY } else { UNCONFIRMED });
            assert_eq!(app.operations.notice.as_deref(), notice);

            let drain = source.drain();
            tokio::pin!(drain);
            if switch {
                assert!(
                    futures::poll!(&mut drain).is_pending(),
                    "shutdown must drain the commit"
                );
            }
            release.send(()).expect("admitted commit was cancelled");
            finished.await.expect("admitted commit did not finish");
            if switch {
                drain.await;
            }
            assert!(
                controller.work.is_none(),
                "stale completion reached controller"
            );
            assert_eq!(app.operations.notice.as_deref(), notice);
        }
        drop(app);
        source.drain().await;
    }

    #[tokio::test(start_paused = true)]
    async fn composer_timed_out_and_superseded_reads_leave_setup_available() {
        let (_instance, server, _, mut app) = view::list_tests::fixture().await;
        let (source, _) = presentation::channel();
        observe(&mut app, &source).await;
        let (_, db) = server.registry().create_session(None).await.unwrap();
        app.push_tab(refresh::tests::tab("second", db));
        observe(&mut app, &source).await;
        let mut controller = Controller::default();
        controller.reconcile(&mut app, true, false);

        let mut releases = Vec::new();
        for switch in [false, true] {
            let (started, entered) = tokio::sync::oneshot::channel();
            let (release, stalled) = tokio::sync::oneshot::channel();
            releases.push(release);
            controller.start_read(&source, async move {
                started.send(()).unwrap();
                stalled.await.unwrap();
                Ok(counter_view(1))
            });
            entered.await.unwrap();
            if switch {
                app.set_active_tab(0);
                controller.reconcile(&mut app, true, false);
                assert!(controller.work.is_none());
            } else {
                let loaded = controller.receive().await;
                assert!(matches!(loaded, Loaded::View(Err(ref e)) if e.contains("timed out")));
                controller.apply(&mut app, loaded);
            }
        }
        // Repeated retries cannot create new native reads with both slots
        // occupied. Their deadline includes waiting for admission.
        let extra_reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for _ in 0..3 {
            let polled = extra_reads.clone();
            controller.start_read(&source, async move {
                polled.fetch_add(1, Ordering::Relaxed);
                Ok(counter_view(2))
            });
            let loaded = controller.receive().await;
            assert!(matches!(loaded, Loaded::View(Err(ref e)) if e.contains("timed out")));
            controller.apply(&mut app, loaded);
        }
        assert_eq!(extra_reads.load(Ordering::Relaxed), 0);
        assert_setup_available(&source).await;

        for release in releases {
            release.send(()).expect("admitted projection was cancelled");
        }
        controller.start_read(&source, async { Ok(counter_view(3)) });
        let loaded = controller.receive().await;
        controller.apply(&mut app, loaded);
        assert_eq!(app.composer_view, counter_view(3));
        assert_eq!(extra_reads.load(Ordering::Relaxed), 0);
        drop(app);
        source.drain().await;
    }

    #[test]
    fn composer_accepts_only_bare_free_function_key_presses() {
        assert_eq!(
            chord(KeyEvent::new(KeyCode::F(4), KeyModifiers::NONE)),
            Some(4)
        );
        for key in [
            KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::F(4), KeyModifiers::SHIFT),
            KeyEvent::new_with_kind(KeyCode::F(4), KeyModifiers::NONE, KeyEventKind::Repeat),
            KeyEvent::new_with_kind(KeyCode::F(4), KeyModifiers::NONE, KeyEventKind::Release),
        ] {
            assert_eq!(chord(key), None);
        }
    }
}
