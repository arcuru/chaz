//! Searchable local actions. The palette never edits the composer or submits text.

use super::*;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Matcher, Utf32Str};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph};

#[derive(Clone, Copy)]
pub(super) enum Action {
    Sessions,
    NewSession,
    ModelPicker,
    AgentPicker,
    Workers,
    Jobs,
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
        _ => open(app),
    }
    true
}

fn open(app: &mut App) {
    if app.overlay.is_some()
        || app.has_pending_approval()
        || app.completion.is_some()
        || app.settings_too_small()
        || app.settings_prompt.is_some()
        || app.settings_picker.is_some()
        || app.agent_diff.is_some()
        || app.field_sheet.is_some()
        || matches!(app.mode, TuiMode::ModelPicker | TuiMode::NewSession)
    {
        return;
    }

    let mut items = Vec::new();
    let mut add = |action, label: &str, hint| {
        items.push(Item {
            action,
            label: label.into(),
            hint,
        });
    };
    let chat = app.mode == TuiMode::Chat;
    let writable_view = app
        .current()
        .is_some_and(|tab| !tab.live.worker_observer && tab.job.is_none());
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
        if chat && app.current().is_some_and(|tab| tab.job.is_none()) {
            add(Action::Workers, "Open workers", "Alt+W");
        }
        if app.mode != TuiMode::Jobs {
            add(Action::Jobs, "Open jobs", "Ctrl+G");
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
    add(Action::Theme, "Toggle theme", "RGB / ANSI");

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
    if !matches!(app.mode, TuiMode::Settings(SettingsScope::Session)) {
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

    app.overlay = Some(Overlay::CommandPalette(Palette {
        matches: (0..items.len()).collect(),
        items,
        matcher: Box::new(Matcher::new(nucleo_matcher::Config::DEFAULT)),
        query: String::new(),
        cursor: 0,
        selected: 0,
        rows: Rect::default(),
        first: 0,
    }));
}

impl Palette {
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
            input::insert_text(&mut self.query, &mut self.cursor, text);
            self.filter();
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Option<Action> {
        match key.code {
            KeyCode::Enter if key.modifiers.is_empty() => {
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

    pub(super) fn draw(&mut self, f: &mut ratatui::Frame) {
        let screen = f.area();
        let width = screen.width.min(68);
        let height = screen.height.min(13);
        let area = Rect::new(
            screen.x + (screen.width - width) / 2,
            screen.y + (screen.height - height) / 2,
            width,
            height,
        );
        f.render_widget(Clear, area);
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
        widgets::status_strip(f, hint, " ↑↓ select · Enter run · Ctrl+U clear · Esc close");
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
    let chat_action = match action {
        Action::Sessions => ChatAction::OpenPicker,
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
        Action::Tools => return app.toggle_expand_all(),
        Action::Debug => return app.debug_mode = !app.debug_mode,
        Action::Theme => return app.ansi_theme = !app.ansi_theme,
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
    }
}
