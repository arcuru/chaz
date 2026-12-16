//! Focus-owned projection and local-only shortcut dispatch. No model submission.
use super::*;
use chaz_core::extension::composer::ComposerView;
use crossterm::event::KeyEventKind;
use std::sync::atomic::AtomicBool;

const NOT_APPLIED: &str = "Composer shortcut not applied; retry";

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
        supervised::Task<Result<(), String>>,
        Arc<AtomicBool>,
        &'static str,
    ),
}

pub(super) enum Loaded {
    View(Result<ComposerView, String>),
    Action(Result<(), String>),
}

#[derive(Default)]
pub(super) struct Controller {
    target: Option<Target>,
    dirty: bool,
    stale_read: bool,
    work: Option<Work>,
}

impl Controller {
    pub(super) fn reconcile(&mut self, app: &mut App, available: bool, changed: bool) -> bool {
        let target = if available {
            Target::current(app)
        } else {
            None
        };
        let replaced = self.target != target;
        if replaced || changed || !unobstructed(app) || app.should_quit {
            self.retire_action();
        }
        if replaced || changed {
            self.target = target;
            self.stale_read |= matches!(self.work, Some(Work::Read(_)));
            self.retry();
            clear_notice(app);
            return std::mem::take(&mut app.composer_view) != ComposerView::default();
        }
        false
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
        let source = source.clone();
        self.dirty = false;
        self.stale_read = false;
        self.work = Some(Work::Read(supervised::Task(tokio::spawn(async move {
            tokio::time::timeout(
                supervised::READ_TIMEOUT,
                source.prepare(async move {
                    server
                        .composer_view(&db, &agent)
                        .await
                        .map_err(|e| e.to_string())
                }),
            )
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
        app: &App,
        server: &Arc<Server>,
        source: &presentation::Sender,
        key: KeyEvent,
    ) {
        let Some(key) = chord(key) else {
            return;
        };
        if self.work.is_some()
            || !unobstructed(app)
            || self.target.is_none()
            || self.target != Target::current(app)
        {
            return;
        }
        let Some(&owner) = app.composer_view.shortcuts.get(&key) else {
            return;
        };
        let tab = app.active();
        let db = tab.session_db.clone();
        let agent = tab.current_agent.clone();
        let server = server.clone();
        let source = source.clone();
        let current = Arc::new(AtomicBool::new(true));
        let guard = current.clone();
        self.work = Some(Work::Action(
            supervised::Task(tokio::spawn(async move {
                // Like tab hydration, admitted native work is drained on exit.
                // The focus guard cancels work which has not reached commit.
                source
                    .prepare(async move {
                        server
                            .apply_composer_key(&db, &agent, owner, key, || {
                                guard.load(Ordering::Acquire)
                            })
                            .await
                            .map_err(|e| e.to_string())
                    })
                    .await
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
                Loaded::Action((&mut task.0).await.unwrap_or_else(|e| Err(e.to_string())))
            }
            None => std::future::pending().await,
        }
    }

    pub(super) fn apply(&mut self, app: &mut App, loaded: Loaded) {
        let work = self.work.take();
        match loaded {
            Loaded::Action(result) => {
                if let Err(ref error) = result {
                    tracing::debug!(%error, "Composer shortcut not applied");
                }
                if let Some(Work::Action(_, current, owner)) = work
                    && current.load(Ordering::Acquire)
                {
                    if result.is_err() {
                        app.operations.notice = Some(NOT_APPLIED.into());
                        app.composer_view.rows.remove(owner);
                        app.composer_view
                            .shortcuts
                            .retain(|_, claim| *claim != owner);
                    } else {
                        clear_notice(app);
                    }
                }
                self.retry();
            }
            Loaded::View(_) if self.stale_read || self.target != Target::current(app) => (),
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

fn clear_notice(app: &mut App) {
    if app.operations.notice.as_deref() == Some(NOT_APPLIED) {
        app.operations.notice = None;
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

    #[tokio::test]
    async fn composer_chat_key_routing_respects_modal_and_host_keys() {
        let (_instance, server, _, mut app) = view::list_tests::fixture().await;
        let (source, _) = presentation::channel();
        let tab = app.active_mut();
        tab.live.observation = Some(Observation {
            id: presentation::next_id(),
            watch: presentation::SessionWatch::open(&tab.session_db, source.clone(), false)
                .await
                .unwrap(),
            _forwarder: None,
        });
        let mut controller = Controller::default();
        controller.reconcile(&mut app, true, false);
        app.composer_view.shortcuts.insert(4, "counter");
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
        assert!(
            controller
                .route_chat_key(&mut app, &server, &source, f4)
                .is_none()
        );
        let Some(Work::Action(task, _, "counter")) = controller.work.take() else {
            panic!("open composer did not dispatch F4");
        };
        assert_eq!(app.input, "x");
        // This test verifies which event actually schedules work; the core
        // service fixture exercises the mutation without touching user state.
        task.0.abort();
        drop(app);
        source.drain().await;
    }

    #[tokio::test]
    async fn composer_switch_retires_action_and_discards_old_projection() {
        let (_instance, mut user, _) = activity_backend::counting_eidetica().await;
        let key = user.get_default_key().unwrap();
        let (tx, _) = presentation::channel();
        let mut app = App::hub(HashSet::new());
        for name in ["first", "second"] {
            let db = user
                .create_database(eidetica::crdt::Doc::new(), &key)
                .await
                .unwrap();
            let mut tab = refresh::tests::tab(name, db);
            tab.live.observation = Some(Observation {
                id: presentation::next_id(),
                watch: presentation::SessionWatch::open(&tab.session_db, tx.clone(), false)
                    .await
                    .unwrap(),
                _forwarder: None,
            });
            app.push_tab(tab);
        }
        app.mode = TuiMode::Chat;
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

        controller.work = Some(Work::Read(supervised::Task(tokio::spawn(
            std::future::pending(),
        ))));
        app.set_active_tab(1);
        controller.reconcile(&mut app, true, false);
        let mut stale = ComposerView::default();
        stale.shortcuts.insert(4, "old-owner");
        controller.apply(&mut app, Loaded::View(Ok(stale)));
        assert!(app.composer_view.shortcuts.is_empty());
        drop(app);
        tx.drain().await;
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
