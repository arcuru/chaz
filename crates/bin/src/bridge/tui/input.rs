//! Input handling: key events → `ChatAction`, slash-command parsing,
//! help text, session-picker navigation. No async, no side effects beyond
//! mutating the shared `App` state.

use chaz_core::bridge::ApprovalDecision;
use chaz_core::commands::Parsed;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use unicode_segmentation::UnicodeSegmentation;

use super::{
    AgentDiffMode, App, ChatAction, ClickTarget, Completion, DefaultsEdit, ModelPickerScope,
    Overlay, SettingsFocus, SettingsPicker, SettingsPickerIntent, SettingsPrompt,
    SettingsPromptIntent, SettingsScope, TuiMode, show_error, show_system_msg,
};

/// Grouped, ordered catalog of every built-in slash command. Single source of
/// truth shared by the help overlay (which renders the `#`-prefixed section
/// headers) and inline completion (which skips them). Templates ending in a
/// space take an argument; the help overlay and completion both insert the
/// template verbatim so the cursor lands ready for that argument.
///
/// This is the TUI's **presentation layer**, not a mirror of
/// [`chaz_core::commands::parse`]: it adds section grouping, human descriptions,
/// the view-local verbs `parse` deliberately omits (`/clear`, `/settings`, …),
/// and the extension verbs `parse` routes generically (`/memory …`). It is
/// therefore not deduplicated into the grammar. The one invariant that *must*
/// hold — every row claiming to be a shared built-in still resolves to one
/// rather than silently rotting into the `Command::Extension` fallback — is
/// pinned by the `catalog_rows_match_shared_grammar` test below.
pub(super) fn command_catalog() -> Vec<(&'static str, &'static str)> {
    vec![
        ("# Session", ""),
        ("/sessions", "open session picker"),
        (
            "/branch",
            "view a settled reply in this Session (path format)",
        ),
        ("/jobs", "open Jobs ancestry and wait monitor"),
        ("/workers", "inspect this session's linked Workers"),
        ("/parent", "open the parent reply or spawning call (Alt+P)"),
        ("/fork", "new chat from quoted dialogue through a reply"),
        ("/new", "create a new session [agent group] (Ctrl+N)"),
        ("/groups", "list configured agent groups"),
        ("/join ", "switch to session by name or DB ID"),
        ("/name ", "set (or clear) a session alias"),
        ("/rename ", "alias for /name"),
        (
            "/description ",
            "set (or clear) a browse-only session description",
        ),
        ("/info", "show current session info"),
        ("/costs", "aggregate LLM usage + cost across all sessions"),
        (
            "/context",
            "context-window usage; shared with the agent's next turn",
        ),
        ("/interrupted", "list turns requiring an explicit retry"),
        ("/retry ", "retry one interrupted request by stable id"),
        ("/channels", "list Matrix rooms attached to this session"),
        ("/share", "generate shareable ticket for current session"),
        ("/sync ", "sync a remote session via ticket"),
        ("/compact", "summarize and compact conversation history"),
        (
            "/autoname",
            "generate (or regenerate) name and description now",
        ),
        ("/print", "dump the transcript"),
        ("/stop", "stop the running turn (Esc while waiting)"),
        ("# Living Agents", ""),
        ("/agents", "list agents attached to this session"),
        ("/agent add ", "attach an agent (display name or DB ID)"),
        ("/agent remove ", "detach an agent"),
        (
            "/agent update-pin ",
            "update a pinned agent's session config",
        ),
        ("/agent host ", "set (or clear) the session's host agent"),
        (
            "/agent room",
            "chat-room status: roster, host, burst budget",
        ),
        ("/agent hosted", "list every Living Agent this peer hosts"),
        (
            "/agent new ",
            "create a Living Agent (see docs for k=v fields)",
        ),
        (
            "/agent set ",
            "edit an agent field; takes effect next message",
        ),
        (
            "/agent reload",
            "validate and replace settings/prompts from managed folders [ref]",
        ),
        (
            "/agent project",
            "retry DB-to-folder projection <ref>; imports nothing",
        ),
        ("/agent delete ", "unregister a Living Agent (DB preserved)"),
        ("/agent share ", "generate a share ticket for an agent's DB"),
        (
            "/agent import ",
            "request access to an agent DB via ticket [admin|write|read]",
        ),
        (
            "/agent invite ",
            "preseed another peer's pubkey (admin|write|read)",
        ),
        ("/agent revoke-peer ", "revoke a co-owner's access"),
        (
            "/agent rehost ",
            "reassign home peer [--agent] [--clear] <ref> [pubkey]",
        ),
        ("/agent home-status", "list home_pubkey per agent + session"),
        ("/pubkey", "show this peer's default pubkey"),
        ("# Memory banks", ""),
        ("/memory list", "list memory banks this peer hosts"),
        ("/memory new ", "create a new bank on this peer"),
        (
            "/memory new-for ",
            "create a bank with Write access for one agent: <agent> <name>",
        ),
        ("/memory delete ", "unregister a bank (DB preserved)"),
        (
            "/memory grant ",
            "grant an agent access to a bank (read|write)",
        ),
        ("/memory revoke ", "revoke an agent's access"),
        ("/memory share ", "generate a share ticket for a bank's DB"),
        (
            "/memory import ",
            "request access to a bank via ticket [admin|write|read]",
        ),
        ("# Sharing queue", ""),
        ("/sharing", "list databases this peer is sharing"),
        ("/sharing requests", "list pending bootstrap requests"),
        ("/sharing approve ", "approve a request by id"),
        ("/sharing reject ", "reject a request by id"),
        ("/unshare", "stop sharing the current session"),
        ("/agent unshare ", "stop sharing an agent DB"),
        ("/memory unshare ", "stop sharing a memory bank"),
        ("# Schedule", ""),
        ("/schedule list", "list an agent's schedules"),
        (
            "/schedule add ",
            "<id> <cron 6 fields> <agent> <task...> | interval <id> <seconds> <agent> <task...>",
        ),
        (
            "/schedule modify ",
            "<id> cron <6 fields> [agent] | interval <seconds> [agent]",
        ),
        ("/schedule remove ", "remove a schedule by id"),
        ("# LLM config", ""),
        ("/models", "open the Models settings page"),
        (
            "/model ",
            "show, or set <id> | <agent> <id> | <agent> clear",
        ),
        ("/role ", "show, select, or define a role"),
        ("/backend ", "add a custom backend (<name> <url> <key>)"),
        ("/backends", "list known backends and models"),
        ("# TUI", ""),
        (
            "/settings",
            "open Session Settings (Peer Settings from session list)",
        ),
        ("/clear", "clear display (entries still in DB)"),
        (
            "/copy",
            "copy the last command result in this tab as plain text",
        ),
        ("/raw", "dump raw entry data for debugging"),
        ("/debug", "toggle debug mode (Ctrl+D)"),
        ("/expand", "toggle expand/collapse tool calls (Ctrl+O)"),
        ("/help", "this help"),
        ("/quit", "exit"),
    ]
}

/// True when accepting `tpl` would extend `input` — i.e. `input` is a strict
/// (case-insensitive) prefix of `tpl`, so there's more command left to insert.
/// When this is false the command is either fully typed or the user is typing
/// its arguments, so Tab/Enter should leave the text alone.
fn command_extends(input: &str, tpl: &str) -> bool {
    let (il, tl) = (input.to_lowercase(), tpl.to_lowercase());
    tl.starts_with(&il) && tl.len() > il.len()
}

/// Commands to show in the popup for the current `input`. Two modes, so the
/// command + description stays visible while you type:
///
/// * **completion** — every catalog template that `input` is a prefix of
///   (you're still picking / extending a command). Returned as-is.
/// * **reference** — if nothing is left to complete, the single most-specific
///   template that is a prefix of `input` (you've typed the command and are
///   now filling in its arguments). Keeps that one row visible.
///
/// Empty only when `input` isn't a slash command, or matches nothing at all.
pub(super) fn matching_commands(input: &str) -> Vec<(&'static str, &'static str)> {
    if !input.starts_with('/') {
        return Vec::new();
    }
    let il = input.to_lowercase();
    let catalog = command_catalog();

    let completions: Vec<(&'static str, &'static str)> = catalog
        .iter()
        .filter(|(tpl, _)| !tpl.starts_with('#'))
        .filter(|(tpl, _)| tpl.to_lowercase().starts_with(&il))
        .copied()
        .collect();
    if !completions.is_empty() {
        return completions;
    }

    // No completion — keep the command being argument-filled on screen by
    // showing the longest template that is a prefix of the input.
    catalog
        .iter()
        .filter(|(tpl, _)| !tpl.starts_with('#'))
        .filter(|(tpl, _)| il.starts_with(&tpl.to_lowercase()))
        .max_by_key(|(tpl, _)| tpl.len())
        .map(|m| vec![*m])
        .unwrap_or_default()
}

/// Recompute `app.completion` from the current input. Opens the popup when the
/// input starts with `/` and at least one catalog command prefix-matches
/// (case-insensitively), unless the user dismissed it for this input. Selection
/// is preserved across recomputes when the highlighted template still matches,
/// otherwise it resets to the top.
pub(super) fn recompute_completion(app: &mut App) {
    if app.completion_dismissed || app.paste.literal() {
        app.completion = None;
        return;
    }
    let matches = matching_commands(app.input.as_str());
    if matches.is_empty() {
        app.completion = None;
        return;
    }
    let prev = app
        .completion
        .as_ref()
        .and_then(|c| c.matches.get(c.selected).map(|(t, _)| *t));
    let selected = prev
        .and_then(|t| matches.iter().position(|(m, _)| *m == t))
        .unwrap_or(0);
    app.completion = Some(Completion { matches, selected });
}

/// Insert the highlighted completion row into the input box (cursor to end)
/// and recompute — so accepting `/agent ` immediately reveals its subcommands.
/// No-op when the selected row wouldn't extend the input (it's a reference row
/// for a command whose arguments the user is already typing), so Tab there
/// doesn't wipe what they've written.
fn accept_completion(app: &mut App) {
    if app.has_pending_approval() {
        return;
    }
    let Some(tpl) = app
        .completion
        .as_ref()
        .and_then(|c| c.matches.get(c.selected).map(|(t, _)| *t))
    else {
        return;
    };
    if !command_extends(&app.input, tpl) {
        return;
    }
    app.input = tpl.to_string();
    app.paste = Default::default();
    app.cursor = app.input.len();
    recompute_completion(app);
}

/// Outcome of routing a key through the active overlay.
pub(super) enum OverlayKey {
    /// No overlay is open — let the mode handler see this key.
    NotConsumed,
    /// Overlay handled the key; nothing further to do.
    Consumed,
    Chat(ChatAction),
    Palette(super::command_palette::Action),
    /// The rename overlay was submitted. The main loop persists the change
    /// (passing `None` clears the alias) and refreshes the picker list.
    RenameSubmit {
        session_db_id: String,
        name: Option<String>,
    },
}

fn scroll_help(scroll: &mut u16, code: KeyCode) {
    match code {
        KeyCode::Up => *scroll = scroll.saturating_sub(1),
        KeyCode::Down => *scroll = scroll.saturating_add(1),
        KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
        KeyCode::PageDown => *scroll = scroll.saturating_add(10),
        KeyCode::Home => *scroll = 0,
        _ => {}
    }
}

/// Give the active overlay the whole key before the mode or global shortcuts.
pub(super) fn handle_overlay_key(app: &mut App, key: KeyEvent) -> OverlayKey {
    if app.settings_too_small() && key.code != KeyCode::Esc {
        return OverlayKey::Consumed;
    }
    let backend_ready = app.backend_ready();
    let palette_eligible = super::command_palette::eligible(app);
    let generation = app.navigation_generation;
    let chat_actions = app.mode == TuiMode::Chat
        && !app.has_pending_approval()
        && app.current().is_some_and(|tab| {
            !tab.live.worker_observer && !tab.live.pinned_observer && tab.job.is_none()
        });
    let Some(overlay) = app.overlay.as_mut() else {
        return OverlayKey::NotConsumed;
    };
    if key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(key.code, KeyCode::Char('n' | 't' | 'r' | 'o'))
    {
        return OverlayKey::Consumed;
    }
    match overlay {
        Overlay::CommandPalette(palette) => {
            if key.code == KeyCode::Esc || super::command_palette::shortcut(key) {
                app.overlay = None;
            } else if palette_eligible
                && palette.generation == generation
                && let Some(action) = palette.key(key)
            {
                app.overlay = None;
                return OverlayKey::Palette(action);
            } else if !palette_eligible && key.code != KeyCode::Enter {
                // An approval that arrives while typing must not reinterpret
                // those keys as decisions. Esc explicitly leaves the palette.
                palette.key(key);
            }
        }
        Overlay::Fork(picker) => {
            if key.code == KeyCode::Esc {
                app.overlay = None;
            } else if let Some(action) = picker.key(key.code) {
                if matches!(action, ChatAction::ConfirmFork(_)) {
                    app.overlay = None;
                }
                return OverlayKey::Chat(action);
            }
        }
        Overlay::Branches { cursor: index, at } => {
            let view = app
                .tabs
                .get(app.active_tab)
                .and_then(|tab| tab.live.branch.as_ref());
            let view = view.filter(|view| &view.displayed_at == at);
            let len = view.map_or(0, |view| view.replies.len());
            match key.code {
                KeyCode::Esc => app.overlay = None,
                KeyCode::Up => *index = index.saturating_sub(1),
                KeyCode::Down => *index = (*index + 1).min(len.saturating_sub(1)),
                KeyCode::Enter => {
                    let point = view
                        .and_then(|view| view.replies.get(*index))
                        .map(|reply| reply.point.clone());
                    if let Some(point) = point {
                        app.overlay = None;
                        return OverlayKey::Chat(ChatAction::SelectBranch(point));
                    }
                    if view.is_none() {
                        app.overlay = None;
                        app.operations.notice =
                            Some("Session changed; reopen /branch to reselect".into());
                    }
                }
                _ => {}
            }
        }
        Overlay::ContextHelp(page) => {
            use super::{HelpAction, HelpPage};

            if matches!(key.code, KeyCode::Esc | KeyCode::F(1))
                || matches!(page, HelpPage::Keys) && key.code == KeyCode::Enter
            {
                app.overlay = None;
            } else {
                match (page, key.code) {
                    (HelpPage::Keys, KeyCode::Tab) if chat_actions => {
                        app.overlay = Some(Overlay::ContextHelp(HelpPage::Actions(0)));
                    }
                    (HelpPage::Actions(_), KeyCode::Tab | KeyCode::BackTab)
                    | (HelpPage::Commands { .. }, KeyCode::Tab) => {
                        app.overlay = Some(Overlay::ContextHelp(HelpPage::Keys));
                    }
                    (HelpPage::Actions(row), KeyCode::Up) => *row = row.saturating_sub(1),
                    (HelpPage::Actions(row), KeyCode::Down) => {
                        *row = (*row + 1).min(HelpAction::ALL.len() - 1);
                    }
                    (HelpPage::Actions(row), KeyCode::Enter) if chat_actions => {
                        let action = match HelpAction::ALL[*row] {
                            HelpAction::Sessions => ChatAction::OpenPicker,
                            HelpAction::SessionSettings => {
                                ChatAction::OpenSettings(SettingsScope::Session)
                            }
                            HelpAction::Jobs => ChatAction::OpenJobs,
                            HelpAction::Commands => {
                                app.overlay =
                                    Some(Overlay::ContextHelp(HelpPage::Commands { scroll: 0 }));
                                return OverlayKey::Consumed;
                            }
                        };
                        app.overlay = None;
                        return OverlayKey::Chat(action);
                    }
                    (HelpPage::Commands { scroll }, code) => scroll_help(scroll, code),
                    _ => {}
                }
            }
        }
        Overlay::SessionPreview(preview) => {
            if key.code == KeyCode::Esc {
                app.overlay = None;
            } else {
                scroll_help(&mut preview.scroll, key.code);
            }
        }
        Overlay::Help { scroll } => match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                app.overlay = None;
            }
            code => scroll_help(scroll, code),
        },
        Overlay::RenamePrompt {
            session_db_id,
            input,
            cursor,
            ..
        } => match key.code {
            KeyCode::Esc => {
                app.overlay = None;
            }
            KeyCode::Enter => {
                if !backend_ready || !app.operations.has_capacity() {
                    app.operations.notice = Some(
                        "Backend unavailable or action queue full — rename not submitted".into(),
                    );
                    return OverlayKey::Consumed;
                }
                let trimmed = input.trim();
                let name = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                };
                let session_db_id = std::mem::take(session_db_id);
                app.overlay = None;
                return OverlayKey::RenameSubmit {
                    session_db_id,
                    name,
                };
            }
            KeyCode::Char(c) => {
                input.insert(*cursor, c);
                *cursor += c.len_utf8();
            }
            KeyCode::Backspace => {
                if *cursor > 0 {
                    let prev = input[..*cursor]
                        .char_indices()
                        .next_back()
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                    input.drain(prev..*cursor);
                    *cursor = prev;
                }
            }
            KeyCode::Left => {
                if *cursor > 0 {
                    *cursor = input[..*cursor]
                        .char_indices()
                        .next_back()
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                }
            }
            KeyCode::Right => {
                if *cursor < input.len() {
                    *cursor = input[*cursor..]
                        .char_indices()
                        .nth(1)
                        .map(|(i, _)| *cursor + i)
                        .unwrap_or(input.len());
                }
            }
            KeyCode::Home => *cursor = 0,
            KeyCode::End => *cursor = input.len(),
            _ => {}
        },
    }
    OverlayKey::Consumed
}

/// Actions the mouse handler wants the main loop to take that it can't do on
/// its own because they need cross-module context (command dispatch, session
/// switching, etc.). None for the common no-op path.
pub(super) enum MouseOutcome {
    Chat(ChatAction),
    Copy(String),
    /// Open the currently selected session picker row — equivalent to
    /// pressing Enter.
    PickerOpenSelected,
    /// Activate tab at the given index.
    TabActivate(usize),
    /// Close tab at the given index.
    TabClose(usize),
    /// Apply the currently selected model picker row — equivalent to
    /// pressing Enter in the model picker.
    ModelPickerOpenSelected,
}

/// Whether `handle_mouse` can do anything with `m`. The run loop drops every
/// other report before it costs a handler pass or a redraw. Left drags and
/// releases implement conversation selection; idle pointer motion stays ignored.
pub(super) fn mouse_is_actionable(m: &MouseEvent) -> bool {
    matches!(
        m.kind,
        MouseEventKind::ScrollUp
            | MouseEventKind::ScrollDown
            | MouseEventKind::Down(MouseButton::Left)
            | MouseEventKind::Drag(MouseButton::Left)
            | MouseEventKind::Up(MouseButton::Left)
    )
}

pub(super) fn click_target_at(app: &App, col: u16, row: u16) -> Option<ClickTarget> {
    // Regions are recorded outer-to-inner; prefer the most specific hit.
    app.click_regions
        .iter()
        .rev()
        .find(|r| r.hit(col, row))
        .map(|r| r.target)
}

pub(super) fn handle_mouse(app: &mut App, m: MouseEvent) -> Option<MouseOutcome> {
    if app.settings_too_small() {
        return None;
    }
    if let Some(Overlay::CommandPalette(palette)) = app.overlay.as_mut() {
        palette.mouse(m);
        return None;
    }
    let selectable = app.mode == TuiMode::Chat
        && app.overlay.is_none()
        && !app.has_pending_approval()
        && !app.files.is_open()
        && app.completion.is_none();
    if !selectable {
        app.selection.clear();
    } else if let Some(tab) = app.tabs.get(app.active_tab) {
        let text = &tab.live.render.copy_text;
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if app.selection.begin(text, m.column, m.row) {
                    return None;
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                app.selection.drag(text, m.column, m.row);
                return None;
            }
            MouseEventKind::Up(MouseButton::Left) => {
                return app
                    .selection
                    .finish(text, m.column, m.row)
                    .map(MouseOutcome::Copy);
            }
            _ => {}
        }
    }
    // Route the wheel to the visible cursor list; never scroll chat behind it.
    match m.kind {
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            let down = m.kind == MouseEventKind::ScrollDown;
            let overlay_scroll = match app.overlay.as_mut() {
                Some(
                    Overlay::Help { scroll }
                    | Overlay::ContextHelp(super::HelpPage::Commands { scroll }),
                ) => Some(scroll),
                Some(Overlay::SessionPreview(preview)) => Some(&mut preview.scroll),
                _ => None,
            };
            if let Some(scroll) = overlay_scroll {
                *scroll = if down {
                    scroll.saturating_add(3)
                } else {
                    scroll.saturating_sub(3)
                };
            } else if app.overlay.is_some() {
                // Modal overlays own the wheel even when they have no scroll.
            } else if app.has_pending_approval() {
                if app.approval_context().is_some()
                    && app.approval_scroll.body.contains((m.column, m.row).into())
                {
                    app.approval_scroll.wheel(down);
                }
            } else if files_eligible(app) && app.files.is_open() {
                app.files.step(down);
            } else if let Some(picker) = app.settings_picker.as_mut() {
                if picker
                    .viewport
                    .contains(ratatui::layout::Position::new(m.column, m.row))
                {
                    picker.selected = wheel_step(picker.selected, down, picker.filtered().len());
                }
            } else if app.mode == TuiMode::ModelPicker {
                let len = app.model_picker_filtered.len();
                if len != 0 {
                    app.model_picker_index = Some(
                        app.model_picker_index
                            .map_or(0, |i| wheel_step(i, down, len)),
                    );
                }
            } else if app.mode == TuiMode::Jobs {
                let selected = wheel_step(app.jobs.selected, down, app.jobs.data.nodes.len());
                super::jobs::select(&mut app.jobs, selected);
            } else if app.mode == TuiMode::SessionPicker {
                app.picker_index = wheel_step(app.picker_index, down, app.picker_len());
            } else if let TuiMode::Settings(scope) = app.mode {
                if app.agent_diff.is_some()
                    || app.settings_prompt.is_some()
                    || app.field_sheet.is_some()
                {
                    return None;
                }
                app.sync_settings_reader(scope);
                let point = ratatui::layout::Position::new(m.column, m.row);
                if app
                    .settings_reader
                    .viewport
                    .is_some_and(|r| r.contains(point))
                {
                    app.settings_reader.scroll(down, 3);
                } else if app.settings_list_area.is_some_and(|r| r.contains(point)) {
                    let cat = app.settings_index(scope);
                    if let Some(len) = settings_inner_list_len(app, scope, cat)
                        && let Some(cursor) = inner_cursor_mut(app, scope, cat)
                    {
                        *cursor = wheel_step(*cursor, down, len);
                    }
                    app.sync_settings_reader(scope);
                }
            } else if let Some(tab) = app.current_mut() {
                let off = &mut tab.scroll_offset;
                *off = if down {
                    off.saturating_sub(3)
                } else {
                    off.saturating_add(3)
                };
            }
            return None;
        }
        MouseEventKind::Down(MouseButton::Left) => {}
        _ => return None,
    }

    if matches!(
        app.overlay,
        Some(Overlay::ContextHelp(_) | Overlay::Fork(_))
    ) {
        return None;
    }

    // The filter picker has keyboard actions, not background list/category hits.
    if app.overlay.is_none() && app.settings_picker.is_some() && !app.has_pending_approval() {
        return None;
    }

    let target = click_target_at(app, m.column, m.row)?;
    if matches!(app.mode, TuiMode::Settings(_))
        && app.overlay.is_none()
        && (app.agent_diff.is_some()
            || app.field_sheet.is_some()
            || app.settings_prompt.is_some()
            || app.settings_picker.is_some()
            || app.has_pending_approval())
        && !(app.has_pending_approval()
            && matches!(
                target,
                ClickTarget::ApprovalApprove
                    | ClickTarget::ApprovalDeny
                    | ClickTarget::ApprovalApproveAll
            ))
    {
        return None;
    }
    match target {
        ClickTarget::OverlayDismiss => {
            app.overlay = None;
        }
        ClickTarget::HelpCommand(template) => {
            // Insert the template into the input box and close the overlay so
            // the user can edit and submit. Cursor goes to end.
            if app.mode == TuiMode::NewSession {
                if let Some(view) = app.creation.as_mut() {
                    view.input = template.to_string();
                    view.paste = Default::default();
                    view.cursor = view.input.len();
                }
                app.overlay = None;
                return None;
            }
            app.input = template.to_string();
            app.paste = Default::default();
            app.cursor = app.input.len();
            app.overlay = None;
            app.completion_dismissed = false;
            recompute_completion(app);
        }
        ClickTarget::FileSelect(i) => {
            if files_eligible(app) && i < app.files.rows().len() {
                app.files.selected = i;
                accept_file(app);
            }
        }
        ClickTarget::CompletionSelect(i) => {
            if app.has_pending_approval() {
                return None;
            }
            let n = app.completion.as_ref().map_or(0, |c| c.matches.len());
            if i < n {
                if let Some(c) = app.completion.as_mut() {
                    c.selected = i;
                }
                accept_completion(app);
            }
        }
        ClickTarget::ApprovalApprove
        | ClickTarget::ApprovalDeny
        | ClickTarget::ApprovalApproveAll => {
            if m.modifiers.is_empty() {
                answer_visible_approval(app, target);
            }
        }
        ClickTarget::PickerSelect(i) => {
            // Session row `i` is picker display index `i + 1` (row 0 is the
            // New session row). First click selects; second click on the
            // same row opens — mirrors the Up/Down then Enter keyboard flow.
            if i < app.session_list.len() {
                let display = i + 1;
                if app.picker_index == display {
                    return Some(MouseOutcome::PickerOpenSelected);
                }
                app.picker_index = display;
            }
        }
        ClickTarget::PickerNew => {
            if app.picker_index == 0 {
                return Some(MouseOutcome::PickerOpenSelected);
            }
            app.picker_index = 0;
        }
        ClickTarget::TabActivate(i) => return Some(MouseOutcome::TabActivate(i)),
        ClickTarget::TabClose(i) => return Some(MouseOutcome::TabClose(i)),
        ClickTarget::ToggleEntryExpanded(i) => {
            if let Some(tab) = app.current_mut() {
                let set = &mut tab.expanded_entries;
                if !set.remove(&i) {
                    set.insert(i);
                }
                tab.touch_transcript();
            }
        }
        ClickTarget::ToggleThinking(i) => {
            if let Some(tab) = app.current_mut()
                && let Some(Some(id)) = tab.live.entry_ids.get(i)
            {
                if !tab.live.expanded_thinking.remove(id) {
                    tab.live.expanded_thinking.insert(id.clone());
                }
                tab.touch_transcript();
            }
        }
        ClickTarget::OpenWorkers => return Some(MouseOutcome::Chat(ChatAction::OpenWorkers)),
        ClickTarget::OpenParent => return Some(MouseOutcome::Chat(ChatAction::OpenParent)),
        ClickTarget::OpenWorker(i) => return Some(MouseOutcome::Chat(ChatAction::OpenWorker(i))),
        ClickTarget::ToggleToolRun(i) => {
            if let Some(tab) = app.current_mut()
                && let Some(run) = tab.live.tool_activity.runs.get(i)
            {
                let key = run.key.clone();
                if !tab.live.expanded_runs.remove(&key) {
                    tab.live.expanded_runs.insert(key);
                }
                tab.touch_transcript();
            }
        }
        ClickTarget::ToggleToolItem(i) => {
            if let Some(tab) = app.current_mut()
                && let Some(item) = tab.live.tool_activity.items.get(i)
            {
                let key = item.key.clone();
                if !tab.live.expanded_tools.remove(&key) {
                    tab.live.expanded_tools.insert(key);
                }
                tab.touch_transcript();
            }
        }
        ClickTarget::ModelPickerSelect(i, revision) => {
            // Same dance as the session picker: first click selects, second
            // click on the same row commits. `i` indexes the filtered
            // (post-search) list — view sets it that way.
            if app.mode == TuiMode::ModelPicker
                && revision == app.model_picker_catalog_revision
                && i < app.model_picker_filtered.len()
            {
                if app.model_picker_index == Some(i) {
                    return Some(MouseOutcome::ModelPickerOpenSelected);
                }
                app.model_picker_index = Some(i);
            }
        }
        ClickTarget::SettingsSidebarItem(i) => {
            // Mouse-switch a Settings category. Pins focus to the sidebar
            // so the new category's arrow-key behavior is predictable.
            if let TuiMode::Settings(scope) = app.mode {
                let n = app.settings_category_count(scope);
                if i < n {
                    app.set_settings_index(scope, i);
                    app.settings_focus = SettingsFocus::Category;
                    app.settings_status = None;
                }
            }
        }
        ClickTarget::SettingsContent => {
            if matches!(app.mode, TuiMode::Settings(_)) && app.settings_reader.viewport.is_some() {
                app.settings_focus = SettingsFocus::Content;
                app.settings_status = None;
            }
        }
        ClickTarget::SettingsDetailRow(i) => {
            // Click inside the active category's inner list. Focuses the
            // detail pane and moves the appropriate per-category cursor.
            if let TuiMode::Settings(scope) = app.mode {
                let cat = app.settings_index(scope);
                set_settings_detail_cursor(app, scope, cat, i);
                app.settings_focus = SettingsFocus::List;
                app.sync_settings_reader(scope);
                app.settings_status = None;
            }
        }
    }
    None
}

/// Move the per-category inner cursor to `row`, clamped to the live list
/// length. Used by mouse clicks on detail rows; the keyboard path uses
/// `bump_inner_cursor` instead because it always moves by ±1.
fn set_settings_detail_cursor(app: &mut App, scope: SettingsScope, cat: usize, row: usize) {
    let Some(len) = settings_inner_list_len(app, scope, cat) else {
        return;
    };
    if len == 0 {
        return;
    }
    if let Some(cursor) = inner_cursor_mut(app, scope, cat) {
        *cursor = row.min(len - 1);
    }
}

/// The inner-list cursor owned by the active category, or `None` when the
/// category has no cursor list — the one place that maps a category to its
/// cursor field.
fn inner_cursor_mut(app: &mut App, scope: SettingsScope, cat: usize) -> Option<&mut usize> {
    use super::{PeerSettingsCategory, SessionSettingsCategory};
    match scope {
        SettingsScope::Peer => match PeerSettingsCategory::ALL.get(cat)? {
            PeerSettingsCategory::Agents => Some(&mut app.peer_agents_cursor),
            PeerSettingsCategory::Defaults => Some(&mut app.peer_defaults_cursor),
            PeerSettingsCategory::Mcp => Some(&mut app.peer_mcp_cursor),
            _ => None,
        },
        SettingsScope::Session => match SessionSettingsCategory::ALL.get(cat)? {
            SessionSettingsCategory::Agents => Some(&mut app.session_agents_cursor),
            SessionSettingsCategory::Models => Some(&mut app.session_models_cursor),
            _ => None,
        },
    }
}

/// One wheel notch moves a list cursor three rows, clamped to `len`.
fn wheel_step(cursor: usize, down: bool, len: usize) -> usize {
    if down {
        cursor.saturating_add(3).min(len.saturating_sub(1))
    } else {
        cursor.saturating_sub(3)
    }
}

fn apply_approval(app: &mut App, decision: ApprovalDecision) {
    app.disarm_approval();
    if let Some(exchange) = app
        .current_mut()
        .and_then(|tab| tab.pending_approval.take())
    {
        let _ = exchange.decision_tx.send(decision);
    }
}

fn armed_button(app: &App, target: ClickTarget) -> bool {
    app.approval_input.is_some()
        && app.approval_input == app.approval_context()
        && app.click_regions.iter().any(|r| r.target == target)
}

fn answer_visible_approval(app: &mut App, target: ClickTarget) {
    if !armed_button(app, target) {
        return;
    }
    let decision = match target {
        ClickTarget::ApprovalApprove => ApprovalDecision::Approve,
        ClickTarget::ApprovalDeny => ApprovalDecision::Deny,
        ClickTarget::ApprovalApproveAll => ApprovalDecision::ApproveAll,
        _ => unreachable!(),
    };
    apply_approval(app, decision);
}

fn handle_approval_key(app: &mut App, key: KeyEvent) -> bool {
    let Some(exchange) = app.current().and_then(|tab| tab.pending_approval.as_ref()) else {
        return false;
    };
    if exchange.decision_tx.is_closed() {
        // The executor already settled this approval (e.g. user stop).
        app.current_mut().unwrap().pending_approval = None;
        app.disarm_approval();
        return false;
    }
    if scroll_approval(app, key, false) {
        return true;
    }
    if key.kind != crossterm::event::KeyEventKind::Press
        || !key.modifiers.is_empty()
        || app.approval_input.is_none()
        || app.approval_input != app.visible_approval()
    {
        return true;
    }
    if key.code == KeyCode::Char('n') {
        answer_visible_approval(app, ClickTarget::ApprovalDeny);
    } else if let Some(code) = &mut app.approval_code {
        if key.code != KeyCode::Char(code.digits.as_bytes()[code.matched] as char) {
            app.disarm_approval();
        } else {
            code.matched += 1;
            if code.matched == code.digits.len() {
                let decision = if code.approve_all {
                    ApprovalDecision::ApproveAll
                } else {
                    ApprovalDecision::Approve
                };
                apply_approval(app, decision);
            }
        }
    } else if let KeyCode::Char(c @ ('y' | 'a')) = key.code {
        let choice = if c == 'y' {
            ClickTarget::ApprovalApprove
        } else {
            ClickTarget::ApprovalApproveAll
        };
        if armed_button(app, choice) {
            // Legacy terminals also report held keys and unmarked paste as
            // Press. Require a new, choice-specific response after another draw.
            let Ok(random) = getrandom::u32() else {
                show_error(app, "Could not generate an approval code".into());
                return true;
            };
            app.approval_input = None;
            app.approval_code = Some(super::ApprovalCode {
                approve_all: choice == ClickTarget::ApprovalApproveAll,
                digits: format!("{:04}", random % 10000),
                matched: 0,
            });
        }
    }
    true
}

fn scroll_approval(app: &mut App, key: KeyEvent, composing: bool) -> bool {
    key.modifiers.is_empty()
        && app.approval_code.is_none()
        && app.approval_context().is_some()
        && app.approval_scroll.key(key.code, composing)
}

pub(super) fn handle_chat_key(app: &mut App, key: KeyEvent) -> Option<ChatAction> {
    if app.active().live.pinned_observer {
        let delta = match key.code {
            KeyCode::Up => 3,
            KeyCode::Down => -3,
            KeyCode::PageUp => 20,
            KeyCode::PageDown => -20,
            KeyCode::Esc => return Some(ChatAction::OpenPicker),
            _ => return None,
        };
        let tab = app.active_mut();
        tab.scroll_offset = tab.scroll_offset.saturating_add_signed(delta);
        return None;
    }
    super::inference::reconcile(app);
    if key.modifiers.contains(KeyModifiers::ALT) {
        match key.code {
            KeyCode::Char('p') => return Some(ChatAction::OpenParent),
            KeyCode::Char('w') => return Some(ChatAction::OpenWorkers),
            _ => {}
        }
    }
    // Inspectors retain scrolling/expansion and global navigation, but never
    // admit editor, approval, stop or retry actions, even for an active child.
    if app.active().live.worker_observer {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('t') => {
                    app.active_mut().live.expand_thinking ^= true;
                    return None;
                }
                KeyCode::Char('n') => return None,
                _ => {}
            }
        }
        if key.code == KeyCode::Char('/') || app.input.starts_with('/') {
            match key.code {
                KeyCode::Char(c) if c.is_ascii_alphabetic() || c == '/' => {
                    app.input.push(c);
                    app.cursor = app.input.len();
                }
                KeyCode::Backspace => {
                    app.input.pop();
                    app.cursor = app.input.len();
                }
                KeyCode::Esc => {
                    app.input.clear();
                    app.cursor = 0;
                }
                KeyCode::Enter => {
                    let command = std::mem::take(&mut app.input);
                    app.cursor = 0;
                    return match command.as_str() {
                        "/parent" => Some(ChatAction::OpenParent),
                        "/workers" => Some(ChatAction::OpenWorkers),
                        "/sessions" => Some(ChatAction::OpenPicker),
                        _ => {
                            show_error(
                                app,
                                "Inspection-only: /parent, /workers or /sessions".into(),
                            );
                            None
                        }
                    };
                }
                _ => {}
            }
            return None;
        }
        match key.code {
            KeyCode::Up => {
                app.active_mut().scroll_offset = app.active().scroll_offset.saturating_add(3)
            }
            KeyCode::Down => {
                app.active_mut().scroll_offset = app.active().scroll_offset.saturating_sub(3)
            }
            KeyCode::PageUp => {
                app.active_mut().scroll_offset = app.active().scroll_offset.saturating_add(20)
            }
            KeyCode::PageDown => {
                app.active_mut().scroll_offset = app.active().scroll_offset.saturating_sub(20)
            }
            KeyCode::Char('o') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.toggle_expand_all()
            }
            KeyCode::Esc => return Some(ChatAction::OpenPicker),
            _ => {}
        }
        return None;
    }
    // Stop is a user event even during approval; don't turn Esc into a deny.
    if key.code == KeyCode::Esc {
        if files_eligible(app) && app.files.is_open() {
            app.files.dismiss();
        } else if app.completion.is_some() && !app.has_pending_approval() {
            app.completion = None;
            app.completion_dismissed = true;
        } else if app.active().job.is_none()
            && (app.active().active_turns > 0
                || app.active().active_tool().is_some()
                || app.has_pending_approval())
        {
            return Some(ChatAction::Dispatch(chaz_core::commands::Command::Stop));
        } else if !super::inference::cancel(app) {
            app.should_quit = app.operations.request_exit();
        }
        return None;
    }
    // Slash commands, especially /stop, stay available while approval waits.
    let composing = !app.input.is_empty() || key.code == KeyCode::Char('/');
    if composing && scroll_approval(app, key, true) {
        return None;
    }
    if composing && app.approval_code.is_some() {
        app.disarm_approval();
    }
    if !composing && handle_approval_key(app, key) {
        return None;
    }

    if key.modifiers.contains(KeyModifiers::CONTROL) {
        match key.code {
            KeyCode::Char('n') => {
                return Some(ChatAction::Dispatch(
                    chaz_core::commands::Command::NewSession(None),
                ));
            }
            KeyCode::Char('t') => {
                app.active_mut().live.expand_thinking ^= true;
                return None;
            }
            KeyCode::Char('o') => {
                app.toggle_expand_all();
                return None;
            }
            KeyCode::Char('r') => return None,
            _ => {}
        }
    }

    if edit_draft(app, key) {
        return None;
    }
    // A late approval can hide the popup between the last draw and Enter.
    // Never turn that completion keystroke into a message submission.
    if app.files.is_open() && app.has_pending_approval() && key.code == KeyCode::Enter {
        return None;
    }
    if files_eligible(app) && app.files.is_open() {
        match key.code {
            KeyCode::Enter | KeyCode::Tab => {
                accept_file(app);
                return None;
            }
            KeyCode::Up | KeyCode::BackTab | KeyCode::Down => {
                app.files.step(key.code == KeyCode::Down);
                return None;
            }
            _ => {}
        }
    }

    match key.code {
        KeyCode::Enter => {
            // With the popup open, Enter completes the highlighted command
            // while there's still more of it to type. Once it's fully typed
            // (or you're filling in arguments) it falls through and submits,
            // so a complete command still runs on one Enter.
            if let Some(c) = app.completion.as_ref()
                && let Some((tpl, _)) = c.matches.get(c.selected)
                && command_extends(&app.input, tpl)
            {
                // If approval has hidden the popup, this is still a
                // completion keystroke, not a request to send the draft.
                accept_completion(app);
                return None;
            }
            if !app.input.is_empty() {
                let text = std::mem::take(&mut app.input);
                let cursor = std::mem::take(&mut app.cursor);
                let completion = app.completion.take();
                let dismissed = std::mem::take(&mut app.completion_dismissed);
                let action = if app.paste.literal() {
                    Some(ChatAction::SendMessage(text.clone()))
                } else {
                    parse_chat_line(app, &text)
                };
                // Admission governs backend effects, not local navigation,
                // help/display commands or an explicit quit.
                let backend_action = match &action {
                    Some(ChatAction::Dispatch(chaz_core::commands::Command::Quit)) => false,
                    Some(ChatAction::Dispatch(_) | ChatAction::SendMessage(_)) => true,
                    _ => false,
                };
                let creation_pending = matches!(
                    &action,
                    Some(ChatAction::Dispatch(
                        chaz_core::commands::Command::NewSession(_)
                    ))
                ) && app.creation.is_some();
                let branch_rejection = matches!(action, Some(ChatAction::SendMessage(_)))
                    .then(|| super::branches::send_rejection(app))
                    .flatten();
                if backend_action
                    && (!app.backend_ready()
                        || !app.operations.has_capacity()
                        || creation_pending
                        || branch_rejection.is_some())
                {
                    app.input = text;
                    app.cursor = cursor;
                    app.completion = completion;
                    app.completion_dismissed = dismissed;
                    app.command_input = None;
                    app.operations.notice = Some(
                        if creation_pending {
                            "Session creation already pending or failed — draft not submitted"
                        } else if !app.backend_ready() {
                            "Backend unavailable — draft not submitted"
                        } else if !app.operations.has_capacity() {
                            "Action queue full — draft not submitted"
                        } else {
                            branch_rejection.expect("admission rejected by branch gate")
                        }
                        .into(),
                    );
                    return None;
                }
                app.paste = Default::default();
                if matches!(action, Some(ChatAction::SendMessage(_))) {
                    // This path still submits legacy text only. Never carry an
                    // unsubmitted inference choice over to the next draft.
                    app.inference.clear_pending();
                }
                app.command_input = matches!(action, Some(ChatAction::Dispatch(_))).then_some(text);
                return action;
            }
        }
        KeyCode::Tab if !app.has_pending_approval() => {
            // Open the popup if it isn't already (user typed `/agent ` then
            // paused), then insert the highlighted command. Selection is
            // moved with the arrow keys.
            if app.completion.is_none() {
                recompute_completion(app);
            }
            if app.completion.is_some() {
                accept_completion(app);
            }
        }
        KeyCode::BackTab if !app.has_pending_approval() => {
            // Shift+Tab moves the selection up, mirroring Up.
            if let Some(c) = app.completion.as_mut() {
                let n = c.matches.len();
                if n > 0 {
                    c.selected = (c.selected + n - 1) % n;
                }
            } else if !app.files.is_open()
                && matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT)
            {
                super::inference::cycle(app);
            }
        }
        KeyCode::Up if app.completion.is_none() || !app.has_pending_approval() => {
            // When the completion popup is open, arrows move the selection;
            // otherwise they scroll the chat history as before.
            if let Some(c) = app.completion.as_mut() {
                let n = c.matches.len();
                if n > 0 {
                    c.selected = (c.selected + n - 1) % n;
                }
            } else {
                let off = &mut app.active_mut().scroll_offset;
                *off = off.saturating_add(3);
            }
        }
        KeyCode::Down if app.completion.is_none() || !app.has_pending_approval() => {
            if let Some(c) = app.completion.as_mut() {
                let n = c.matches.len();
                if n > 0 {
                    c.selected = (c.selected + 1) % n;
                }
            } else {
                let off = &mut app.active_mut().scroll_offset;
                *off = off.saturating_sub(3);
            }
        }
        KeyCode::PageUp => {
            let off = &mut app.active_mut().scroll_offset;
            *off = off.saturating_add(20);
        }
        KeyCode::PageDown => {
            let off = &mut app.active_mut().scroll_offset;
            *off = off.saturating_sub(20);
        }
        KeyCode::F(1) if !app.has_pending_approval() => {
            app.overlay = Some(if app.active().job.is_some() {
                Overlay::Help { scroll: 0 }
            } else {
                Overlay::ContextHelp(super::HelpPage::Keys)
            });
            app.click_regions.clear();
        }
        _ => {}
    }
    None
}

/// Marked paste is text only. Never route it through keyboard shortcuts or submit handlers.
pub(super) fn handle_paste(app: &mut App, text: String) {
    let approval_owns_input = app.has_pending_approval()
        && match app.mode {
            TuiMode::Settings(_) => true,
            TuiMode::ModelPicker => matches!(app.model_picker_caller, TuiMode::Settings(_)),
            TuiMode::Chat => app.input.is_empty(),
            _ => false,
        };
    if app.settings_too_small() || approval_owns_input {
        // In chat, filling an empty composer would steal the next approval key.
        return;
    }
    if let Some(overlay) = app.overlay.as_mut() {
        match overlay {
            Overlay::RenamePrompt { input, cursor, .. } => {
                insert_paste(input, cursor, &paste_text(text, false))
            }
            Overlay::CommandPalette(palette) => palette.paste(&paste_text(text, false)),
            _ => {}
        }
        return;
    }
    match app.mode {
        TuiMode::Chat
            if app
                .current()
                .is_some_and(|tab| !tab.live.worker_observer && !tab.live.pinned_observer) =>
        {
            paste_draft(app, text);
        }
        TuiMode::NewSession => {
            if let Some(view) = app.creation.as_mut() {
                view.paste
                    .insert(&mut view.input, &mut view.cursor, &paste_text(text, true));
            }
        }
        TuiMode::ModelPicker => {
            let text = paste_text(text, false);
            if !text.is_empty() {
                app.model_search.push_str(&text);
                app.recompute_model_filter();
            }
        }
        TuiMode::Settings(_) if app.agent_diff.is_none() => {
            let text = paste_text(text, false);
            if text.is_empty() {
                return;
            }
            if let Some(sheet) = app.field_sheet.as_mut() {
                use super::field_sheet::{Draft, Mode};

                if !sheet.picking() && sheet.pending.is_none() {
                    match &mut sheet.mode {
                        Mode::Edit(Draft::Model { input, turn_model }) => {
                            *turn_model = false;
                            input.push_str(&text);
                        }
                        Mode::Edit(Draft::Number(input)) => input.push_str(&text),
                        _ => {}
                    }
                }
            } else if let Some(prompt) = app.settings_prompt.as_mut() {
                insert_paste(&mut prompt.input, &mut prompt.cursor, &text);
            } else if let Some(picker) = app.settings_picker.as_mut() {
                insert_paste(&mut picker.filter, &mut picker.cursor, &text);
                picker.selected = 0;
            }
        }
        _ => {}
    }
}

fn paste_text(mut text: String, multiline: bool) -> String {
    const LINE_WHITESPACE: [char; 4] = ['\n', '\t', '\u{2028}', '\u{2029}'];
    if text.contains('\r') {
        text = text.replace("\r\n", "\n").replace('\r', "\n");
    }
    text.retain(|c| !c.is_control() || matches!(c, '\n' | '\t'));
    // In single-line editors, don't concatenate values separated by a line break.
    if !multiline && text.contains(LINE_WHITESPACE) {
        text = text.replace(LINE_WHITESPACE, " ");
    }
    text
}

fn insert_paste(input: &mut String, cursor: &mut usize, text: &str) {
    input.insert_str(*cursor, text);
    *cursor += text.len();
}

pub(super) fn paste_draft(app: &mut App, text: String) {
    let text = paste_text(text, true);
    if !text.is_empty() {
        app.paste.insert(&mut app.input, &mut app.cursor, &text);
        app.completion_dismissed = false;
        recompute_completion(app);
        sync_files(app, true);
        super::inference::reconcile(app);
    }
}

/// Shared local editing before and after the launch has a database handle.
pub(super) fn edit_draft(app: &mut App, key: KeyEvent) -> bool {
    let changes_text = matches!(key.code, KeyCode::Char(_))
        || (key.code == KeyCode::Backspace && app.cursor > 0)
        || (key.code == KeyCode::Enter
            && key
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT));
    let edited = app.paste.edit(&mut app.input, &mut app.cursor, key);
    if changes_text {
        app.completion_dismissed = false;
        recompute_completion(app);
    }
    if edited {
        sync_files(app, changes_text);
        if changes_text {
            super::inference::reconcile(app);
        }
    }
    edited
}

pub(super) fn files_eligible(app: &App) -> bool {
    app.mode == TuiMode::Chat
        && app
            .current()
            .is_some_and(|tab| !tab.live.worker_observer && !tab.live.pinned_observer)
        && app.overlay.is_none()
        && !app.has_pending_approval()
        && app.completion.is_none()
}

pub(super) fn sync_files(app: &mut App, edited: bool) {
    if files_eligible(app) {
        app.files.update(&app.input, app.cursor, &app.paste, edited);
        app.files.drive();
    } else if app.mode == TuiMode::Chat && app.has_pending_approval() && app.files.is_open() {
        // Cancel discovery and discard results, retaining only token ownership.
        app.files.close();
        app.files.update(&app.input, app.cursor, &app.paste, edited);
    } else {
        app.files.reset();
    }
}

fn accept_file(app: &mut App) {
    app.files
        .accept(&mut app.input, &mut app.cursor, &mut app.paste);
}

/// Shared local editor for ready, startup and new-session composers.
pub(super) fn edit_text(input: &mut String, cursor: &mut usize, key: KeyEvent) -> bool {
    match key.code {
        // Hard line break. `Alt+Enter` is the portable binding: without the
        // keyboard-enhancement protocol a terminal sends bare `\r` for
        // `Shift+Enter`, so it is indistinguishable from send (same reason
        // there's no `Ctrl+M` binding). `Alt+Enter` arrives as `ESC \r`, which
        // does carry a modifier. `Shift+Enter` is still accepted for terminals
        // that do negotiate the enhanced protocol.
        KeyCode::Enter
            if key
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) =>
        {
            input.insert(*cursor, '\n');
            *cursor += 1;
        }
        KeyCode::Char(c) => {
            input.insert(*cursor, c);
            *cursor += c.len_utf8();
        }
        KeyCode::Backspace => {
            if *cursor > 0 {
                let prev = input[..*cursor]
                    .grapheme_indices(true)
                    .next_back()
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                input.drain(prev..*cursor);
                *cursor = prev;
            }
        }
        KeyCode::Left => {
            if *cursor > 0 {
                *cursor = input[..*cursor]
                    .grapheme_indices(true)
                    .next_back()
                    .map(|(i, _)| i)
                    .unwrap_or(0);
            }
        }
        KeyCode::Right => {
            if *cursor < input.len() {
                *cursor = input[*cursor..]
                    .grapheme_indices(true)
                    .nth(1)
                    .map(|(i, _)| *cursor + i)
                    .unwrap_or(input.len());
            }
        }
        KeyCode::Home => {
            *cursor = 0;
        }
        KeyCode::End => {
            *cursor = input.len();
        }
        _ => return false,
    }
    true
}

fn parse_chat_line(app: &mut App, text: &str) -> Option<ChatAction> {
    // View-local commands are intercepted before the shared parser. They
    // either have no `Command` equivalent or mean something richer in the TUI
    // (an interactive overlay or a local toggle rather than a one-shot session
    // op). Where a verb collides with a shared one — `/sessions` here vs.
    // `Command::ListSessions` — this first look shadows the shared mapping for
    // the TUI only.
    match text {
        "/branch" => return Some(ChatAction::OpenBranches),
        "/sessions" | "/s" => return Some(ChatAction::OpenPicker),
        "/jobs" => return Some(ChatAction::OpenJobs),
        "/workers" => return Some(ChatAction::OpenWorkers),
        "/parent" => return Some(ChatAction::OpenParent),
        "/fork" => return Some(ChatAction::OpenFork),
        "/models" => return Some(ChatAction::OpenModelsSettings),
        "/settings" => return Some(ChatAction::OpenSettings(SettingsScope::Session)),
        "/copy" => return Some(ChatAction::CopyCommandResult),
        "/clear" => {
            app.active_mut().clear_view();
            return None;
        }
        "/debug" => {
            app.debug_mode = !app.debug_mode;
            return None;
        }
        "/expand" => {
            app.toggle_expand_all();
            return None;
        }
        "/raw" => {
            let mut raw = String::new();
            for (i, entry) in app.active().entries.iter().enumerate() {
                let ts = if app.active().live.branch.is_some() {
                    "unknown".into()
                } else {
                    entry.timestamp.format("%H:%M:%S%.3f").to_string()
                };
                let typ = format!("{:?}", entry.entry_type);
                let t = chaz_core::util::truncate_chars(&entry.content, 80);
                let content_preview = if t.len() < entry.content.len() {
                    format!("{t}...")
                } else {
                    entry.content.replace('\n', "\\n")
                };
                raw.push_str(&format!(
                    "#{i:3} [{ts}] {typ:<12} {:<15} {content_preview}\n",
                    entry.sender
                ));
            }
            show_system_msg(app, raw);
            return None;
        }
        "/help" | "/?" => {
            app.overlay = Some(Overlay::Help { scroll: 0 });
            return None;
        }
        _ => {}
    }

    // Everything else routes through the shared, transport-neutral grammar.
    // `/memory …` and any other unknown `/foo` come back as
    // `Command::Extension`, which the dispatcher routes to the extension hub.
    match chaz_core::commands::parse(text) {
        Parsed::Command(cmd) => Some(ChatAction::Dispatch(cmd)),
        Parsed::Usage(msg) => {
            show_error(app, msg);
            None
        }
        Parsed::NotCommand => Some(ChatAction::SendMessage(text.to_string())),
    }
}

/// What a key in the model picker meant.
pub(super) enum ModelPickerKey {
    /// User confirmed a selection — caller switches to the chosen model.
    Select(String),
    /// User asked to refetch the catalog (skip cache).
    Refresh,
    /// Navigation / typing / dismiss / unhandled — nothing for the caller
    /// to do beyond the in-place mutations already applied to `app`.
    None,
}

/// Key handler for `TuiMode::ModelPicker`. Typing is fuzzy-search input;
/// arrow keys navigate the filtered list; Ctrl+R refreshes; Enter
/// commits; Esc dismisses. The picker is opened from chat mode via
/// the `/models` slash command (no global keybinding — Ctrl+M is
/// ambiguous with Enter on terminals without keyboard-enhancement
/// support, which makes a key binding unreliable through tmux + ssh).
pub(super) fn handle_model_picker_key(app: &mut App, key: KeyEvent) -> ModelPickerKey {
    if app.settings_too_small() && key.code != KeyCode::Esc {
        return ModelPickerKey::None;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    match key.code {
        // Refresh — Ctrl+R, disabled while a fetch is already running so
        // we don't pile up duplicate requests.
        KeyCode::Char('r') if ctrl && !app.model_picker_loading => ModelPickerKey::Refresh,
        // Clear search — Ctrl+U mirrors readline.
        KeyCode::Char('u') if ctrl => {
            app.model_search.clear();
            app.recompute_model_filter();
            ModelPickerKey::None
        }

        KeyCode::Up
        | KeyCode::Down
        | KeyCode::PageUp
        | KeyCode::PageDown
        | KeyCode::Home
        | KeyCode::End => {
            if let Some(last) = app.model_picker_filtered.len().checked_sub(1) {
                app.model_picker_index = Some(match key.code {
                    KeyCode::End => last,
                    _ => app.model_picker_index.map_or(0, |i| match key.code {
                        KeyCode::Up => i.saturating_sub(1),
                        KeyCode::Down => (i + 1).min(last),
                        KeyCode::PageUp => i.saturating_sub(10),
                        KeyCode::PageDown => (i + 10).min(last),
                        _ => 0, // Home
                    }),
                });
            }
            ModelPickerKey::None
        }

        KeyCode::Enter => app
            .model_picker_selection()
            .map(ModelPickerKey::Select)
            .unwrap_or(ModelPickerKey::None),
        KeyCode::Esc => {
            // Bounce back to whoever opened the picker — chat by default;
            // Session Settings when invoked from there.
            app.mode = app.model_picker_caller;
            ModelPickerKey::None
        }

        KeyCode::Backspace => {
            if app.model_search.pop().is_some() {
                app.recompute_model_filter();
            }
            ModelPickerKey::None
        }
        // Typed character — append to search query. Skip control/alt
        // modifiers so e.g. Ctrl+N doesn't smuggle an 'n' into the query.
        KeyCode::Char(c) if !ctrl && !alt => {
            app.model_search.push(c);
            app.recompute_model_filter();
            ModelPickerKey::None
        }

        _ => ModelPickerKey::None,
    }
}

/// Result of routing a key through the Settings page. Most operations
/// mutate `App` in place and return `None`; the variants here capture the
/// few actions that need a roundtrip through the main loop (async DB
/// reads, command dispatch).
pub(super) enum SettingsKey {
    None,
    /// User pressed Enter to open the model picker. When `None`, the
    /// main loop derives the scope from the cursor (Session→Models path).
    /// `Some(scope)` is used when the scope is known ahead of time
    /// (e.g. Peer→Agents → AgentGlobal).
    OpenModelPicker(Option<ModelPickerScope>),
    /// Dispatch a backend command on behalf of the Settings page. Used
    /// for direct-action keys like `[d]` remove on the session-agents
    /// list — no prompt, just fire and refresh.
    DispatchCommand(chaz_core::commands::Command),
    /// User submitted a bottom-strip prompt with the given intent and
    /// payload (already trimmed). Main loop turns this into the right
    /// `Command::…` and dispatches.
    PromptSubmit {
        intent: SettingsPromptIntent,
        value: String,
    },
    /// Open the managed-folder/DB comparison for one agent. Triggered by `[r]`
    /// on the Peer→Agents list. Payload is the agent display name; the main
    /// loop computes the diff server-side and seeds `App::agent_diff`.
    OpenAgentDiff {
        name: String,
    },
    /// Project from the DB for a named Peer Settings row.
    ProjectAgentFolder {
        name: String,
    },
    /// Confirmed full-scope managed-folder replacement.
    ReloadAgentFolder {
        db_id: eidetica::entry::ID,
    },
    /// An identity-based edit, evaluated against the ordered worker's latest
    /// defaults rather than replacing it with a possibly stale UI snapshot.
    EditPeerDefaults(DefaultsEdit),
    /// Load or edit declared extension preferences for the open field sheet.
    Field(super::field_sheet::Request),
}

/// Category/List/Content navigation. Content reads wrapped lines without
/// changing the selected entity; Tab / BackTab always return to Category.
pub(super) fn handle_settings_key(
    app: &mut App,
    key: KeyEvent,
    scope: SettingsScope,
) -> SettingsKey {
    super::inference::reconcile(app);
    if app.settings_too_small() {
        if key.code != KeyCode::Esc {
            return SettingsKey::None;
        }
        if app.has_pending_approval() && app.overlay.is_none() {
            apply_approval(app, ApprovalDecision::Deny);
            return SettingsKey::None;
        }
    }
    if app.overlay.is_some() || handle_approval_key(app, key) {
        return SettingsKey::None;
    }
    // Session shortcuts must not become text or plain-r settings actions.
    if key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(key.code, KeyCode::Char('n' | 't' | 'r' | 'o'))
    {
        return SettingsKey::None;
    }
    app.sync_settings_reader(scope);
    // The agent diff/merge modal owns all keys while open — arrows move its
    // row cursor, Esc closes it (not Settings), and r/R/a drive the merge.
    if app.agent_diff.is_some() {
        return handle_agent_diff_key(app, key);
    }
    if app.field_sheet.is_some() {
        return super::field_sheet::handle_key(&mut app.field_sheet, key)
            .map_or(SettingsKey::None, SettingsKey::Field);
    }
    // When a bottom-strip prompt is active, route keys to it instead of
    // category navigation. Submit returns a PromptSubmit; Esc cancels.
    if app.settings_prompt.is_some() {
        return handle_settings_prompt_key(app, key);
    }
    // Same gate for the picker — mutually exclusive with the prompt.
    if app.settings_picker.is_some() {
        return handle_settings_picker_key(app, key);
    }

    if key.code == KeyCode::F(1) {
        app.overlay = Some(Overlay::ContextHelp(super::HelpPage::Keys));
        app.click_regions.clear();
        return SettingsKey::None;
    }

    let n = app.settings_category_count(scope);
    if n == 0 {
        return SettingsKey::None;
    }
    let cur = app.settings_index(scope);
    let scoped_models = super::inference::scoped_models(app, scope, cur);
    let inner_list_len = settings_inner_list_len(app, scope, cur);

    // Per-category direct-action keys ([a]/[d] on the Session Agents
    // list, [r] on the Peer Agents list). Check before falling through
    // to general navigation so typing one of these doesn't move the
    // sidebar.
    if matches!(scope, SettingsScope::Session)
        && matches!(
            super::SessionSettingsCategory::ALL.get(cur),
            Some(super::SessionSettingsCategory::Agents)
        )
    {
        match key.code {
            KeyCode::Char('a') => {
                open_add_session_agent(app);
                return SettingsKey::None;
            }
            KeyCode::Char('d') => {
                if let Some(name) = app
                    .session_settings_snapshot
                    .as_ref()
                    .and_then(|s| s.agents.get(app.session_agents_cursor))
                    .map(|a| a.display_name.clone())
                {
                    return SettingsKey::DispatchCommand(
                        chaz_core::commands::Command::AgentRemove(name),
                    );
                }
                return SettingsKey::None;
            }
            _ => {}
        }
    }
    // Declared extension preferences: pick an agent, then its field sheet.
    if matches!(scope, SettingsScope::Peer)
        && matches!(
            super::PeerSettingsCategory::ALL.get(cur),
            Some(super::PeerSettingsCategory::Extensions)
        )
        && matches!(key.code, KeyCode::Enter | KeyCode::Char('e'))
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        if app.extension_agent_targets.is_empty() {
            app.settings_status = Some("No hosted agents to edit".into());
        } else {
            app.field_sheet = Some(super::field_sheet::Sheet::picker(
                app.extension_agent_targets.clone(),
            ));
        }
        return SettingsKey::None;
    }
    if matches!(scope, SettingsScope::Session)
        && matches!(
            super::SessionSettingsCategory::ALL.get(cur),
            Some(super::SessionSettingsCategory::Extensions)
        )
        && key.code == KeyCode::Enter
    {
        let Some(tab) = app.current() else {
            return SettingsKey::None;
        };
        let request = super::field_sheet::Request::SessionAgents {
            id: tab.session_db_id.clone(),
            incarnation: tab.live.incarnation,
        };
        app.field_sheet = Some(super::field_sheet::Sheet::picker(Vec::new()));
        return SettingsKey::Field(request);
    }
    // Session → Overview [g]: an explicit one-call action, separate from the
    // automatic-naming preference; nothing runs on open, save or reset.
    if matches!(scope, SettingsScope::Session)
        && matches!(
            super::SessionSettingsCategory::ALL.get(cur),
            Some(super::SessionSettingsCategory::Overview)
        )
        && key.code == KeyCode::Char('g')
        && key.modifiers.is_empty()
    {
        if !app.backend_ready() || !app.operations.has_capacity() {
            app.operations.notice =
                Some("Backend unavailable or action queue full — generation not submitted".into());
            return SettingsKey::None;
        }
        app.settings_status = Some("Generating name and description…".into());
        return SettingsKey::DispatchCommand(chaz_core::commands::Command::GenerateSessionMetadata);
    }
    if matches!(scope, SettingsScope::Peer)
        && matches!(
            super::PeerSettingsCategory::ALL.get(cur),
            Some(super::PeerSettingsCategory::Agents)
        )
        && matches!(key.code, KeyCode::Char('r' | 'p'))
    {
        if let Some(name) = app.peer_agents_names.get(app.peer_agents_cursor).cloned() {
            return if key.code == KeyCode::Char('p') {
                SettingsKey::ProjectAgentFolder { name }
            } else {
                SettingsKey::OpenAgentDiff { name }
            };
        }
        return SettingsKey::None;
    }
    if matches!(scope, SettingsScope::Peer)
        && matches!(
            super::PeerSettingsCategory::ALL.get(cur),
            Some(super::PeerSettingsCategory::Defaults)
        )
    {
        if (!app.backend_ready() || !app.operations.has_capacity())
            && (matches!(key.code, KeyCode::Char('d'))
                || (key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Up | KeyCode::Down)))
        {
            app.operations.notice = Some(
                "Backend unavailable or action queue full — defaults edit not accepted".into(),
            );
            return SettingsKey::None;
        }
        let len = app.peer_defaults.len();
        let cursor = app.peer_defaults_cursor.min(len.saturating_sub(1));
        match key.code {
            KeyCode::Char('a') => {
                app.settings_prompt = Some(SettingsPrompt {
                    label: "add default agent".to_string(),
                    input: String::new(),
                    cursor: 0,
                    intent: SettingsPromptIntent::AddPeerDefault,
                });
                return SettingsKey::None;
            }
            KeyCode::Char('d') if len > 0 => {
                return SettingsKey::EditPeerDefaults(DefaultsEdit::Remove(
                    app.peer_defaults[cursor].clone(),
                ));
            }
            // Ctrl+Up / Ctrl+Down reorder the selected row. No-op at the
            // ends — the routing host is first, so users almost always
            // want to bump items toward the top.
            KeyCode::Up if key.modifiers.contains(KeyModifiers::CONTROL) && cursor > 0 => {
                let edit = DefaultsEdit::Move {
                    name: app.peer_defaults[cursor].clone(),
                    neighbor: app.peer_defaults[cursor - 1].clone(),
                };
                app.peer_defaults_cursor = cursor - 1;
                return SettingsKey::EditPeerDefaults(edit);
            }
            KeyCode::Down if key.modifiers.contains(KeyModifiers::CONTROL) && cursor + 1 < len => {
                let edit = DefaultsEdit::Move {
                    name: app.peer_defaults[cursor].clone(),
                    neighbor: app.peer_defaults[cursor + 1].clone(),
                };
                app.peer_defaults_cursor = cursor + 1;
                return SettingsKey::EditPeerDefaults(edit);
            }
            _ => {}
        }
    }

    // Any navigation key clears a leftover one-shot status message
    // (`settings_status`). Action keys above set it; nav keys below
    // sweep it. Done before the per-key dispatch so the state machine
    // is uniform.
    if matches!(
        key.code,
        KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Enter
            | KeyCode::Esc
            | KeyCode::Char(_)
    ) {
        app.settings_status = None;
    }

    let focus = app.settings_focus;
    if scoped_models && super::inference::models_key(app, key) {
        return SettingsKey::None;
    }

    match key.code {
        KeyCode::Esc => {
            app.close_settings();
            SettingsKey::None
        }
        // Tab / BackTab always cycle categories and force focus back to
        // the sidebar, so the user can always get unstuck regardless of
        // which pane currently owns arrow keys.
        KeyCode::Tab | KeyCode::BackTab => {
            let step = if key.code == KeyCode::Tab { 1 } else { n - 1 };
            app.set_settings_index(scope, (cur + step) % n);
            app.settings_focus = SettingsFocus::Category;
            SettingsKey::None
        }
        KeyCode::Up | KeyCode::Down => {
            let down = key.code == KeyCode::Down;
            match focus {
                SettingsFocus::Category => {
                    app.set_settings_index(scope, (cur + if down { 1 } else { n - 1 }) % n);
                }
                SettingsFocus::List => {
                    if let Some(len) = inner_list_len {
                        bump_inner_cursor(app, scope, cur, if down { 1 } else { -1 }, len);
                        app.sync_settings_reader(scope);
                    }
                }
                SettingsFocus::Content => app.settings_reader.scroll(down, 1),
            }
            SettingsKey::None
        }
        KeyCode::Right => {
            match focus {
                SettingsFocus::Category => {
                    app.settings_focus = if inner_list_len.is_some_and(|len| len > 0) {
                        SettingsFocus::List
                    } else {
                        SettingsFocus::Content
                    };
                }
                SettingsFocus::List if settings_has_content(scope, cur, inner_list_len) => {
                    app.settings_focus = SettingsFocus::Content;
                }
                _ => {}
            }
            SettingsKey::None
        }
        KeyCode::Left => {
            app.settings_focus = match focus {
                SettingsFocus::Content if inner_list_len.is_some_and(|len| len > 0) => {
                    SettingsFocus::List
                }
                _ => SettingsFocus::Category,
            };
            SettingsKey::None
        }
        KeyCode::Home | KeyCode::End if focus == SettingsFocus::Content => {
            app.settings_reader.offset = if key.code == KeyCode::Home {
                0
            } else {
                app.settings_reader.max_offset
            };
            SettingsKey::None
        }
        KeyCode::PageUp | KeyCode::PageDown if focus == SettingsFocus::Content => {
            app.settings_reader.scroll(
                key.code == KeyCode::PageDown,
                app.settings_reader.visible_rows.saturating_sub(1).max(1),
            );
            SettingsKey::None
        }
        KeyCode::Home | KeyCode::End => {
            app.set_settings_index(scope, if key.code == KeyCode::Home { 0 } else { n - 1 });
            app.settings_focus = SettingsFocus::Category;
            SettingsKey::None
        }
        // Number keys 1..=9 jump straight to that category (only when the
        // index exists). Saves a stab at Tab when you know where you want
        // to be. Snaps focus back to the sidebar so the new category
        // starts in its default state.
        KeyCode::Char(c) if c.is_ascii_digit() && c != '0' => {
            let idx = (c as usize) - ('1' as usize);
            if idx < n {
                app.set_settings_index(scope, idx);
                app.settings_focus = SettingsFocus::Category;
            }
            SettingsKey::None
        }
        KeyCode::Enter => {
            // Session→Models: Enter opens the picker regardless of focus —
            // it's the page's primary action.
            if !scoped_models
                && matches!(scope, SettingsScope::Session)
                && matches!(
                    super::SessionSettingsCategory::ALL.get(cur),
                    Some(super::SessionSettingsCategory::Models)
                )
                && focus != SettingsFocus::Content
            {
                return SettingsKey::OpenModelPicker(None);
            }
            // Peer→Agents in List/Content focus: Enter opens the picker for
            // agent-global model (DB-level `AgentDbConfig.model`).
            if matches!(scope, SettingsScope::Peer)
                && matches!(
                    super::PeerSettingsCategory::ALL.get(cur),
                    Some(super::PeerSettingsCategory::Agents)
                )
                && matches!(focus, SettingsFocus::List | SettingsFocus::Content)
                && let Some(name) = app.peer_agents_names.get(app.peer_agents_cursor).cloned()
            {
                return SettingsKey::OpenModelPicker(Some(ModelPickerScope::AgentGlobal(name)));
            }
            // Otherwise Enter on Category has the same effect as Right.
            if matches!(focus, SettingsFocus::Category) {
                app.settings_focus = if inner_list_len.is_some_and(|len| len > 0) {
                    SettingsFocus::List
                } else {
                    SettingsFocus::Content
                };
            }
            SettingsKey::None
        }
        _ => SettingsKey::None,
    }
}

pub(super) fn open_add_session_agent(app: &mut App) {
    // Use the same peer roster and attachment exclusion for Settings and the palette.
    let attached: std::collections::HashSet<&str> = app
        .session_settings_snapshot
        .as_ref()
        .into_iter()
        .flat_map(|s| s.agents.iter().map(|a| a.display_name.as_str()))
        .collect();
    let candidates = app
        .peer_agents_names
        .iter()
        .filter(|n| !attached.contains(n.as_str()))
        .cloned()
        .collect();
    app.settings_prompt = None;
    app.settings_picker = Some(SettingsPicker {
        label: "add agent".into(),
        filter: String::new(),
        cursor: 0,
        candidates,
        selected: 0,
        intent: SettingsPickerIntent::AddSessionAgent,
        viewport: ratatui::layout::Rect::default(),
    });
}

/// Inspecting a folder never writes. R arms an explicit whole-scope reload;
/// y/Enter confirms it, and n/Esc cancels. There is no per-field seed merge.
fn handle_agent_diff_key(app: &mut App, key: KeyEvent) -> SettingsKey {
    if (!app.backend_ready() || !app.operations.has_capacity())
        && matches!(key.code, KeyCode::Enter | KeyCode::Char('y' | 'R'))
    {
        app.operations.notice =
            Some("Backend unavailable or action queue full — reload not submitted".into());
        return SettingsKey::None;
    }
    let Some(view) = app.agent_diff.as_mut() else {
        return SettingsKey::None;
    };
    match view.mode {
        AgentDiffMode::ConfirmReload => match key.code {
            KeyCode::Char('y') | KeyCode::Enter => {
                let db_id = view.db_id.clone();
                app.agent_diff = None;
                SettingsKey::ReloadAgentFolder { db_id }
            }
            KeyCode::Char('n') | KeyCode::Esc => {
                view.mode = AgentDiffMode::View;
                SettingsKey::None
            }
            _ => SettingsKey::None,
        },
        AgentDiffMode::View => {
            match key.code {
                KeyCode::Esc => app.agent_diff = None,
                KeyCode::Up => view.cursor = view.cursor.saturating_sub(1),
                KeyCode::Down => {
                    view.cursor = (view.cursor + 1).min(view.diff.rows.len().saturating_sub(1))
                }
                KeyCode::Char('R') => view.mode = AgentDiffMode::ConfirmReload,
                _ => {}
            }
            SettingsKey::None
        }
    }
}

/// Route a key to the active bottom-strip prompt. Mirrors the rename
/// overlay's input handling — typing inserts at cursor, Backspace deletes
/// the previous char, arrows move the cursor, Enter submits (trimmed),
/// Esc cancels and clears the prompt.
/// Route a key to the active `settings_picker`. Returns
/// `SettingsKey::PromptSubmit` on Enter with a selected candidate (reusing
/// the existing prompt-submit dispatch path), `None` for all other keys.
fn handle_settings_picker_key(app: &mut App, key: KeyEvent) -> SettingsKey {
    let backend_ready = app.backend_ready();
    let Some(picker) = app.settings_picker.as_mut() else {
        return SettingsKey::None;
    };
    picker.selected = picker
        .selected
        .min(picker.filtered().len().saturating_sub(1));
    match key.code {
        KeyCode::Esc => {
            app.settings_picker = None;
        }
        KeyCode::Enter => {
            if !backend_ready || !app.operations.has_capacity() {
                app.operations.notice = Some(
                    "Backend unavailable or action queue full — selection not submitted".into(),
                );
                return SettingsKey::None;
            }
            if picker.viewport.width <= 4 || picker.viewport.height == 0 {
                return SettingsKey::None;
            }
            let chosen = picker.selected_name().map(|s| s.to_string());
            let intent = picker.intent;
            app.settings_picker = None;
            if let Some(value) = chosen {
                let prompt_intent = match intent {
                    SettingsPickerIntent::AddSessionAgent => SettingsPromptIntent::AddSessionAgent,
                };
                return SettingsKey::PromptSubmit {
                    intent: prompt_intent,
                    value,
                };
            }
        }
        KeyCode::Up => {
            if picker.selected > 0 {
                picker.selected -= 1;
            }
        }
        KeyCode::Down => {
            let filtered_len = picker.filtered().len();
            if filtered_len > 0 && picker.selected + 1 < filtered_len {
                picker.selected += 1;
            }
        }
        KeyCode::Char(c) => {
            picker.filter.insert(picker.cursor, c);
            picker.cursor += c.len_utf8();
            picker.selected = 0;
        }
        KeyCode::Backspace => {
            if picker.cursor > 0 {
                let prev = picker.filter[..picker.cursor]
                    .char_indices()
                    .next_back()
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                picker.filter.drain(prev..picker.cursor);
                picker.cursor = prev;
                picker.selected = 0;
            }
        }
        KeyCode::Left => {
            if picker.cursor > 0 {
                picker.cursor = picker.filter[..picker.cursor]
                    .char_indices()
                    .next_back()
                    .map(|(i, _)| i)
                    .unwrap_or(0);
            }
        }
        KeyCode::Right => {
            if picker.cursor < picker.filter.len() {
                picker.cursor = picker.filter[picker.cursor..]
                    .char_indices()
                    .nth(1)
                    .map(|(i, _)| picker.cursor + i)
                    .unwrap_or(picker.filter.len());
            }
        }
        KeyCode::Home => picker.cursor = 0,
        KeyCode::End => picker.cursor = picker.filter.len(),
        _ => {}
    }
    SettingsKey::None
}

fn handle_settings_prompt_key(app: &mut App, key: KeyEvent) -> SettingsKey {
    let backend_ready = app.backend_ready();
    let Some(prompt) = app.settings_prompt.as_mut() else {
        return SettingsKey::None;
    };
    match key.code {
        KeyCode::Esc => {
            app.settings_prompt = None;
        }
        KeyCode::Enter => {
            if !backend_ready || !app.operations.has_capacity() {
                app.operations.notice = Some(
                    "Backend unavailable or action queue full — Settings draft not submitted"
                        .into(),
                );
                return SettingsKey::None;
            }
            let value = prompt.input.trim().to_string();
            let intent = prompt.intent;
            app.settings_prompt = None;
            if !value.is_empty() {
                return SettingsKey::PromptSubmit { intent, value };
            }
        }
        KeyCode::Char(c) => {
            prompt.input.insert(prompt.cursor, c);
            prompt.cursor += c.len_utf8();
        }
        KeyCode::Backspace => {
            if prompt.cursor > 0 {
                let prev = prompt.input[..prompt.cursor]
                    .char_indices()
                    .next_back()
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                prompt.input.drain(prev..prompt.cursor);
                prompt.cursor = prev;
            }
        }
        KeyCode::Left => {
            if prompt.cursor > 0 {
                prompt.cursor = prompt.input[..prompt.cursor]
                    .char_indices()
                    .next_back()
                    .map(|(i, _)| i)
                    .unwrap_or(0);
            }
        }
        KeyCode::Right => {
            if prompt.cursor < prompt.input.len() {
                prompt.cursor = prompt.input[prompt.cursor..]
                    .char_indices()
                    .nth(1)
                    .map(|(i, _)| prompt.cursor + i)
                    .unwrap_or(prompt.input.len());
            }
        }
        KeyCode::Home => prompt.cursor = 0,
        KeyCode::End => prompt.cursor = prompt.input.len(),
        _ => {}
    }
    SettingsKey::None
}

/// Returns the length of the inner-list owned by the active category, or
/// `None` when no list is present (the category is static content or a
/// placeholder). Drives whether `↑`/`↓` navigate the right pane or the
/// sidebar.
fn settings_inner_list_len(app: &App, scope: SettingsScope, category_idx: usize) -> Option<usize> {
    use super::{PeerSettingsCategory, SessionSettingsCategory};
    match scope {
        SettingsScope::Peer => match PeerSettingsCategory::ALL.get(category_idx)? {
            PeerSettingsCategory::Agents => Some(peer_agent_count(app)),
            PeerSettingsCategory::Defaults => Some(app.peer_defaults.len()),
            PeerSettingsCategory::Mcp => Some(app.peer_mcp_servers.len()),
            _ => None,
        },
        SettingsScope::Session => match SessionSettingsCategory::ALL.get(category_idx)? {
            SessionSettingsCategory::Agents => app
                .session_settings_snapshot
                .as_ref()
                .map(|s| s.agents.len()),
            SessionSettingsCategory::Models
                if super::inference::scoped_models(app, scope, category_idx) =>
            {
                Some(super::inference::model_row_count(app))
            }
            SessionSettingsCategory::Models => app
                .session_settings_snapshot
                .as_ref()
                .map(|s| 1 + s.agents.len()),
            _ => None,
        },
    }
}

/// Nonempty list-only pages have no second body; empty pages read their message.
fn settings_has_content(scope: SettingsScope, category: usize, len: Option<usize>) -> bool {
    len.is_none_or(|n| n == 0)
        || (scope == SettingsScope::Peer
            && matches!(
                super::PeerSettingsCategory::ALL.get(category),
                Some(super::PeerSettingsCategory::Agents | super::PeerSettingsCategory::Mcp)
            ))
}

fn peer_agent_count(app: &App) -> usize {
    // Refreshed at the top of every render frame while Peer Settings is
    // up — see `view::ui`. Reading from this cache keeps the input
    // handler and the renderer indexing the same list.
    app.peer_agents_names.len()
}

fn bump_inner_cursor(
    app: &mut App,
    scope: SettingsScope,
    category_idx: usize,
    delta: i32,
    len: usize,
) {
    if len == 0 {
        return;
    }
    let Some(cursor_ref) = inner_cursor_mut(app, scope, category_idx) else {
        return;
    };
    let cur = (*cursor_ref).min(len.saturating_sub(1));
    let n = len as i32;
    *cursor_ref = (cur as i32 + delta).rem_euclid(n) as usize;
}

pub(super) fn handle_picker_key(app: &mut App, key: KeyEvent) -> Option<String> {
    app.hub_notice = None;
    match key.code {
        KeyCode::Up => {
            if app.picker_index > 0 {
                app.picker_index -= 1;
            }
            None
        }
        KeyCode::Down => {
            if app.picker_index + 1 < app.picker_len() {
                app.picker_index += 1;
            }
            None
        }
        KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => None,
        KeyCode::Enter => Some(app.picker_selection()),
        KeyCode::Char('n') => Some("__new__".to_string()),
        KeyCode::Char('s') => {
            // `s` opens Peer Settings — the hub is the peer landing page,
            // so its settings surface is the peer scope, with or without an
            // open conversation. Esc inside Settings returns here.
            app.open_settings(super::SettingsScope::Peer, TuiMode::SessionPicker);
            None
        }
        KeyCode::Char('r') => {
            // Row 0 is "New session" — nothing to rename there.
            if let Some(info) = app
                .picker_index
                .checked_sub(1)
                .and_then(|i| app.session_list.get(i))
            {
                let initial = info.name.clone().unwrap_or_default();
                let cursor = initial.len();
                let title = match &info.name {
                    Some(n) => format!("Rename \"{n}\""),
                    None => format!(
                        "Name session {}",
                        super::short_session_id(&info.session_db_id)
                    ),
                };
                app.overlay = Some(Overlay::RenamePrompt {
                    session_db_id: info.session_db_id.clone(),
                    title,
                    input: initial,
                    cursor,
                });
            }
            None
        }
        KeyCode::Esc => {
            // The hub is the base view: Esc returns to an open conversation,
            // and is a no-op when there is none to return to.
            if !app.tabs.is_empty() {
                app.mode = TuiMode::Chat;
            }
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{command_catalog, command_extends, matching_commands};
    use std::collections::HashSet;

    #[test]
    fn paste_edits_only_the_visible_new_session_draft() {
        use super::{App, TuiMode, handle_paste, paste_draft};
        use crate::bridge::tui::creation;

        let mut app = App::hub(HashSet::new());
        handle_paste(&mut app, "n\r".into());
        assert_eq!(app.mode, TuiMode::SessionPicker);
        assert!(app.creation.is_none());

        paste_draft(&mut app, "startup\r\n界".into());
        assert_eq!(app.input, "startup\n界");
        creation::begin(&mut app, 1);
        let view = app.creation.as_mut().unwrap();
        view.input = "é!".into();
        view.cursor = "é".len();
        handle_paste(&mut app, "界\r\n👍🏽\x03\x1b\u{009b}\0\r".into());

        let view = app.creation.as_ref().unwrap();
        assert_eq!(view.input, "é界\n👍🏽\n!");
        assert_eq!(&view.input[view.cursor..], "!");
        assert_eq!(app.input, "startup\n界");
        assert!(!app.should_quit);
    }

    #[tokio::test]
    async fn approval_owns_paste_in_empty_chat_and_settings() {
        use super::{
            App, SettingsPrompt, SettingsPromptIntent, SettingsScope, TuiMode, handle_paste,
        };
        use crate::bridge::tui::session_picker_tests::test_tab;
        use chaz_core::bridge::ApprovalExchange;
        use chaz_core::tool::{RiskLevel, ToolApprovalInfo};

        let mut app = App::new(HashSet::new(), test_tab().await);
        let (decision_tx, mut decision) = tokio::sync::oneshot::channel();
        app.active_mut().pending_approval = Some(ApprovalExchange {
            info: ToolApprovalInfo {
                name: "test".into(),
                arguments_display: String::new(),
                risk_level: RiskLevel::High,
            },
            decision_tx,
        });

        handle_paste(&mut app, "y\nn\na\n".into());
        assert!(app.input.is_empty());
        app.input = "draft".into();
        app.cursor = 2;
        handle_paste(&mut app, "y\n".into());
        assert_eq!(app.input, "dry\naft");
        assert_eq!(app.cursor, 4);

        app.open_settings(SettingsScope::Session, TuiMode::Chat);
        app.settings_prompt = Some(SettingsPrompt {
            label: String::new(),
            input: "kept".into(),
            cursor: 2,
            intent: SettingsPromptIntent::AddSessionAgent,
        });
        handle_paste(&mut app, "n\n".into());
        let prompt = app.settings_prompt.as_ref().unwrap();
        assert_eq!((&*prompt.input, prompt.cursor), ("kept", 2));
        assert_eq!(app.input, "dry\naft");
        assert!(matches!(
            decision.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));

        app.active_mut().pending_approval = None;
        handle_paste(&mut app, "界\n\x1b".into());
        let prompt = app.settings_prompt.as_ref().unwrap();
        assert_eq!((&*prompt.input, prompt.cursor), ("ke界 pt", "ke界 ".len()));
    }

    /// Only reports `handle_mouse` acts on survive the run loop's filter;
    /// idle pointer motion never reaches a handler or a redraw.
    #[test]
    fn only_actionable_mouse_reports_pass_the_filter() {
        use super::{MouseButton, MouseEvent, MouseEventKind, mouse_is_actionable};
        let at = |kind| MouseEvent {
            kind,
            column: 3,
            row: 4,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        for kind in [
            MouseEventKind::ScrollUp,
            MouseEventKind::ScrollDown,
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            assert!(mouse_is_actionable(&at(kind)), "{kind:?}");
        }
        for kind in [
            MouseEventKind::Moved,
            MouseEventKind::Down(MouseButton::Right),
            MouseEventKind::ScrollLeft,
        ] {
            assert!(!mouse_is_actionable(&at(kind)), "{kind:?}");
        }
    }

    #[test]
    fn catalog_templates_are_well_formed() {
        let mut seen: HashSet<&str> = HashSet::new();
        for (tpl, desc) in command_catalog() {
            if let Some(h) = tpl.strip_prefix('#') {
                assert!(!h.trim().is_empty(), "empty section header");
                assert!(desc.is_empty(), "header {tpl:?} should have no description");
                continue;
            }
            assert!(tpl.starts_with('/'), "command {tpl:?} must start with '/'");
            assert!(!desc.is_empty(), "command {tpl:?} missing description");
            assert!(
                tpl.trim() == tpl || tpl.ends_with(' '),
                "bad spacing in {tpl:?}"
            );
            assert!(seen.insert(tpl), "duplicate catalog template {tpl:?}");
        }
    }

    /// Drift guard between the presentational catalog and the shared grammar.
    ///
    /// The catalog is not a mirror of `chaz_core::commands::parse` (see its
    /// doc comment), but every row that *claims* to be a shared built-in must
    /// still parse to a concrete `Command`. If someone renames or removes a
    /// verb in `parse` without touching the catalog, that row silently falls to
    /// the `Command::Extension` fallback — completing for a command that no
    /// longer exists. This pins the relationship so such drift fails the build.
    ///
    /// Two small intent-allowlists carry the only state that lives nowhere
    /// else: verbs the TUI intercepts before `parse` (`parse_chat_line`), and
    /// verbs intentionally routed to the extension hub.
    #[test]
    fn catalog_rows_match_shared_grammar() {
        use chaz_core::commands::{Command, Parsed, parse};

        // Verbs `parse_chat_line` handles before reaching the shared grammar.
        const VIEW_LOCAL: &[&str] = &[
            "/branch",
            "/sessions",
            "/jobs",
            "/workers",
            "/parent",
            "/fork",
            "/models",
            "/settings",
            "/clear",
            "/copy",
            "/raw",
            "/debug",
            "/expand",
            "/help",
        ];
        // Verbs deliberately dispatched as `Command::Extension`.
        const EXTENSION: &[&str] = &["/context", "/memory", "/schedule"];

        for (tpl, _) in command_catalog() {
            if tpl.starts_with('#') {
                continue;
            }
            // First whitespace-delimited segment, e.g. "/agent" or "/memory".
            let head = tpl.split_whitespace().next().unwrap_or(tpl);
            if VIEW_LOCAL.contains(&head) {
                continue;
            }
            // Arg-bearing templates end in a space; feed a dummy arg so the
            // argument arm matches instead of falling through.
            let probe = if tpl.ends_with(' ') {
                format!("{tpl}x")
            } else {
                tpl.to_string()
            };
            // `Usage` (a recognized verb with too few dummy args) counts as
            // "owned by the grammar" just like a concrete `Command` — only the
            // `Extension` fallback signals the verb isn't a real built-in.
            match parse(&probe) {
                Parsed::Command(Command::Extension { .. }) => assert!(
                    EXTENSION.contains(&head),
                    "catalog row {tpl:?} fell through to Command::Extension but isn't an \
                     allowlisted extension verb — did a built-in get renamed in parse?"
                ),
                Parsed::Command(_) | Parsed::Usage(_) => assert!(
                    !EXTENSION.contains(&head),
                    "catalog row {tpl:?} now resolves to a built-in but is listed as an \
                     extension verb — update the EXTENSION allowlist"
                ),
                Parsed::NotCommand => {
                    panic!("catalog row {tpl:?} probed as {probe:?} → NotCommand")
                }
            }
        }
    }

    #[test]
    fn matching_requires_slash_prefix() {
        assert!(matching_commands("hello").is_empty());
        assert!(matching_commands("").is_empty());
    }

    #[test]
    fn matching_is_prefix_and_case_insensitive() {
        let m = matching_commands("/ag");
        assert!(m.iter().any(|(t, _)| *t == "/agents"));
        assert!(m.iter().any(|(t, _)| *t == "/agent add "));
        assert!(m.iter().all(|(t, _)| t.to_lowercase().starts_with("/ag")));
        // No headers ever leak into completion results.
        assert!(m.iter().all(|(t, _)| !t.starts_with('#')));
        // Case-insensitive against the catalog.
        assert!(!matching_commands("/AGENTS").is_empty());
    }

    #[test]
    fn matching_narrows_to_subcommands() {
        let m = matching_commands("/agent ");
        assert!(m.iter().any(|(t, _)| *t == "/agent add "));
        assert!(m.iter().any(|(t, _)| *t == "/agent remove "));
        // "/agents" is not a "/agent " subcommand.
        assert!(m.iter().all(|(t, _)| *t != "/agents"));
    }

    #[test]
    fn fully_typed_command_stays_visible() {
        // A complete command keeps its row + description on screen.
        let m = matching_commands("/quit");
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].0, "/quit");
        // A shorter prefix still lists it for completion.
        assert!(matching_commands("/q").iter().any(|(t, _)| *t == "/quit"));
    }

    #[test]
    fn command_stays_visible_while_typing_arguments() {
        // Past the template, typing an argument: the command + its
        // description stays as a single reference row.
        let m = matching_commands("/agent add my-bot");
        assert_eq!(
            m.iter().map(|(t, _)| *t).collect::<Vec<_>>(),
            ["/agent add "]
        );

        // Most-specific template wins over a shorter prefix.
        let m = matching_commands("/sharing approve abc123");
        assert_eq!(
            m.iter().map(|(t, _)| *t).collect::<Vec<_>>(),
            ["/sharing approve "]
        );
    }

    #[test]
    fn extends_only_while_command_incomplete() {
        // Strict prefix → Tab/Enter should complete it.
        assert!(command_extends("/q", "/quit"));
        assert!(command_extends("/agent a", "/agent add "));
        // Fully typed or typing args → leave the text alone.
        assert!(!command_extends("/quit", "/quit"));
        assert!(!command_extends("/agent add foo", "/agent add "));
    }
}
