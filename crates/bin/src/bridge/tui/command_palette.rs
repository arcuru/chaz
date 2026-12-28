//! Searchable local actions. The palette never edits the composer or submits text.

use super::*;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Matcher, Utf32Str};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Sessions,
    NewSession,
    ModelPicker,
    AgentPicker,
    Workers,
    Jobs,
    Branches,
    Tools,
    Debug,
    Theme,
    Settings(SettingsScope, Option<usize>),
}

struct Item {
    action: Action,
    label: String,
    hint: &'static str,
}

pub(in crate::bridge) struct Palette {
    items: Vec<Item>,
    matches: Vec<usize>,
    matcher: Box<Matcher>,
    query: String,
    cursor: usize,
    selected: usize,
    rows: Rect,
    first: usize,
    pub generation: u64,
}

pub(super) fn shortcut(key: KeyEvent) -> bool {
    key.modifiers == KeyModifiers::CONTROL && matches!(key.code, KeyCode::Char('p' | 'k'))
}

/// Handle the two aliases, retaining Ctrl+P's dismissal/retry in views
/// that already advertise those recovery paths.
pub(super) fn handle_shortcut(app: &mut App, key: KeyEvent) -> bool {
    if !shortcut(key) {
        return false;
    }
    match app.mode {
        TuiMode::ModelPicker if key.code == KeyCode::Char('p') => {
            app.mode = app.model_picker_caller;
        }
        TuiMode::SessionPicker
            if key.code == KeyCode::Char('p') && app.session_picker_error.is_some() =>
        {
            open_session_picker(app);
        }
        _ if app.overlay.is_none() && eligible(app) => open(app),
        _ => {}
    }
    true
}

pub(super) fn eligible(app: &App) -> bool {
    !app.has_pending_approval()
        && app.completion.is_none()
        && !app.files.is_open()
        && !app.settings_too_small()
        && app.settings_prompt.is_none()
        && app.settings_picker.is_none()
        && app.agent_diff.is_none()
        && app.field_sheet.is_none()
        && app.operations.exit_warning().is_none()
        && !matches!(app.mode, TuiMode::ModelPicker | TuiMode::NewSession)
}

fn catalog(app: &App) -> Vec<Item> {
    let mut items = Vec::new();
    let mut add = |action, label: &str, hint| {
        items.push(Item {
            action,
            label: label.into(),
            hint,
        });
    };
    let chat = app.mode == TuiMode::Chat;
    let path = chat && app.current().is_some_and(|tab| tab.live.branch.is_some());
    let writable_view = app.current().is_some_and(|tab| {
        !tab.live.worker_observer
            && !tab.live.pinned_observer
            && tab.job.is_none()
            && tab.live.branch.is_none()
    });
    if !matches!(app.mode, TuiMode::Settings(_)) {
        let sessions_label = if app.mode == TuiMode::SessionPicker {
            "Refresh sessions"
        } else {
            "Switch session"
        };
        add(Action::Sessions, sessions_label, "/sessions");
        if !chat || writable_view {
            add(Action::NewSession, "New session", "Ctrl+N");
        }
        if chat && writable_view {
            add(Action::ModelPicker, "Open model picker", "Session model");
            add(
                Action::AgentPicker,
                "Open agent picker",
                "Add session agent",
            );
        }
        if chat
            && !path
            && app
                .current()
                .is_some_and(|tab| tab.job.is_none() && !tab.live.pinned_observer)
        {
            add(Action::Workers, "Open workers", "Alt+W");
        }
        if app.mode != TuiMode::Jobs {
            add(Action::Jobs, "Open jobs", "Ctrl+G");
        }
        if path {
            add(Action::Branches, "Open branches", "/branch");
        }
        if let Some(tab) = app.current().filter(|_| chat) {
            let label = if tab.expand_all {
                "Collapse tools"
            } else {
                "Expand tools"
            };
            add(Action::Tools, label, "Ctrl+O");
        }
    }
    add(Action::Debug, "Toggle debug mode", "Ctrl+D");
    add(Action::Theme, "Cycle theme", "Dark / Light / ANSI");

    if (chat && writable_view) || app.mode == TuiMode::Settings(SettingsScope::Session) {
        add(
            Action::Settings(SettingsScope::Session, None),
            "Session Settings",
            "/settings",
        );
        for (index, page) in SessionSettingsCategory::ALL.iter().enumerate() {
            add(
                Action::Settings(SettingsScope::Session, Some(index)),
                &format!("Session Settings: {}", page.label()),
                "",
            );
        }
    }
    if (chat && writable_view)
        || matches!(
            app.mode,
            TuiMode::SessionPicker | TuiMode::Settings(SettingsScope::Peer)
        )
    {
        add(
            Action::Settings(SettingsScope::Peer, None),
            "Peer Settings",
            "Ctrl+S in hub",
        );
        for (index, page) in PeerSettingsCategory::ALL.iter().enumerate() {
            add(
                Action::Settings(SettingsScope::Peer, Some(index)),
                &format!("Peer Settings: {}", page.label()),
                "",
            );
        }
    }

    items
}

fn open(app: &mut App) {
    let items = catalog(app);
    app.overlay = Some(Overlay::CommandPalette(Box::new(Palette {
        matches: (0..items.len()).collect(),
        items,
        matcher: Box::new(Matcher::new(nucleo_matcher::Config::DEFAULT)),
        query: String::new(),
        cursor: 0,
        selected: 0,
        rows: Rect::default(),
        first: 0,
        generation: app.navigation_generation,
    })));
}

impl Palette {
    pub(super) fn invalidate_layout(&mut self) {
        self.rows = Rect::default();
    }

    fn filter(&mut self) {
        let pattern = Pattern::new(
            &self.query,
            CaseMatching::Ignore,
            Normalization::Smart,
            AtomKind::Fuzzy,
        );
        let mut scratch = Vec::new();
        let mut scored = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| {
                let text = format!("{} {}", item.label, item.hint);
                pattern
                    .score(Utf32Str::new(&text, &mut scratch), &mut self.matcher)
                    .map(|score| (i, score))
            })
            .collect::<Vec<_>>();
        scored.sort_by_key(|&(i, score)| (std::cmp::Reverse(score), i));
        self.matches = scored.into_iter().map(|(i, _)| i).collect();
        self.selected = 0;
    }

    pub(super) fn paste(&mut self, text: &str) {
        if !text.is_empty() {
            let end = text
                .floor_char_boundary(text.len().min(256_usize.saturating_sub(self.query.len())));
            self.query.insert_str(self.cursor, &text[..end]);
            self.cursor += end;
            self.filter();
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Option<Action> {
        match key.code {
            KeyCode::Enter
                if key.modifiers.is_empty() && self.rows.width > 0 && self.rows.height > 0 =>
            {
                return self
                    .matches
                    .get(self.selected)
                    .map(|&i| self.items[i].action);
            }
            KeyCode::Up => self.move_selection(false, 1),
            KeyCode::Down => self.move_selection(true, 1),
            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                self.query.clear();
                self.cursor = 0;
                self.filter();
            }
            _ if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                && key.code != KeyCode::Enter =>
            {
                if matches!(key.code, KeyCode::Char(_)) && self.query.len() >= 256 {
                    return None;
                }
                let before = self.query.len();
                input::edit_text(&mut self.query, &mut self.cursor, key);
                if before != self.query.len() {
                    self.filter();
                }
            }
            _ => {}
        }
        None
    }

    fn move_selection(&mut self, down: bool, step: usize) {
        self.selected = if down {
            (self.selected + step).min(self.matches.len().saturating_sub(1))
        } else {
            self.selected.saturating_sub(step)
        };
    }

    pub(super) fn mouse(&mut self, event: MouseEvent) {
        if !self.rows.contains((event.column, event.row).into()) {
            return;
        }
        match event.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                self.move_selection(event.kind == MouseEventKind::ScrollDown, 3);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let index = self.first + usize::from(event.row - self.rows.y);
                if index < self.matches.len() {
                    self.selected = index;
                }
            }
            _ => {}
        }
    }

    pub(super) fn draw(&mut self, f: &mut ratatui::Frame, approval_pending: bool) {
        let screen = f.area();
        let width = screen.width.min(68);
        let height = screen.height.min(13);
        let area = Rect::new(
            screen.x + (screen.width - width) / 2,
            screen.y + (screen.height - height) / 2,
            width,
            height,
        );
        theme::clear_surface(f, area);
        let block = Block::bordered()
            .title(" Command palette ")
            .style(theme::text_on_bar());
        let inner = block.inner(area);
        f.render_widget(block, area);
        let [query, rows, hint] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .areas(inner);
        widgets::inline_edit_prompt(f, query, "Search", &self.query, self.cursor);
        self.rows = rows;
        if self.matches.is_empty() {
            f.render_widget(
                Paragraph::new("  (no matches)").style(theme::dim_on_bar()),
                rows,
            );
        } else {
            let items = self.matches.iter().enumerate().map(|(index, &i)| {
                let item = &self.items[i];
                let marker = if index == self.selected { ">" } else { " " };
                let hint = if item.hint.is_empty() { "" } else { " · " };
                ListItem::new(format!(" {marker} {}{hint}{}", item.label, item.hint))
            });
            let mut state = ListState::default().with_selected(Some(self.selected));
            f.render_stateful_widget(
                List::new(items).highlight_style(theme::selected()),
                rows,
                &mut state,
            );
            self.first = state.offset();
        }
        let hint_text = if approval_pending {
            " Tool approval waiting · Esc close"
        } else {
            " ↑↓ select · Enter run · Ctrl+U clear · Esc close"
        };
        widgets::status_strip(f, hint, hint_text);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn dispatch(
    action: Action,
    app: &mut App,
    server: &Arc<Server>,
    backend: &BackendManager,
    secrets: &SecretStore,
    approval_tx: &mpsc::Sender<TaggedApproval>,
    notify_tx: &presentation::Sender,
    models_tx: &mpsc::Sender<ModelCatalog>,
) {
    if app.overlay.is_some()
        || !eligible(app)
        || !catalog(app).iter().any(|item| item.action == action)
    {
        return;
    }
    let chat_action = match action {
        Action::Sessions => return open_session_picker(app),
        Action::NewSession if app.mode != TuiMode::Chat => {
            dispatch_picker_selection(
                "__new__".into(),
                app,
                server,
                backend,
                approval_tx,
                notify_tx,
            );
            return;
        }
        Action::NewSession => ChatAction::Dispatch(Command::NewSession(None)),
        Action::ModelPicker => ChatAction::OpenModelPicker {
            scope: ModelPickerScope::Session,
        },
        Action::AgentPicker => {
            let page = SessionSettingsCategory::ALL
                .iter()
                .position(|&page| page == SessionSettingsCategory::Agents);
            settings(app, server, SettingsScope::Session, page);
            app.peer_agents_names = server.agents().names();
            app.peer_agents_names.sort();
            input::open_add_session_agent(app);
            return;
        }
        Action::Workers => ChatAction::OpenWorkers,
        Action::Jobs => ChatAction::OpenJobs,
        Action::Branches => ChatAction::OpenBranches,
        Action::Tools => return app.toggle_expand_all(),
        Action::Debug => return app.debug_mode = !app.debug_mode,
        Action::Theme => return theme::cycle(),
        Action::Settings(scope, page) => return settings(app, server, scope, page),
    };
    handle_chat_action(
        chat_action,
        app,
        server,
        backend,
        secrets,
        approval_tx,
        notify_tx,
        models_tx,
    );
}

fn settings(app: &mut App, server: &Arc<Server>, scope: SettingsScope, page: Option<usize>) {
    if scope == SettingsScope::Session && app.mode == TuiMode::Chat {
        seed_session_settings_snapshot(app, server);
    }
    app.open_settings(scope, app.mode);
    if let Some(page) = page {
        app.set_settings_index(scope, page);
        app.settings_focus = if scope == SettingsScope::Session
            && SessionSettingsCategory::ALL.get(page) == Some(&SessionSettingsCategory::Models)
        {
            SettingsFocus::List
        } else {
            SettingsFocus::Category
        };
    }
}
