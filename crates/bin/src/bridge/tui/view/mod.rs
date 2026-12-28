//! Ratatui rendering for the two TUI modes (chat + session picker).
//! Pure view functions — no mutation, no async.

use chaz_core::backends::{BackendManager, TurnStatus};
use chaz_core::config::Config;
use chaz_core::mcp::{McpRegistryEntry, McpServerStatus};
use chaz_core::server::Server;
use chaz_core::session::EntryType;
use chaz_core::util::truncate_chars;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use chrono::{DateTime, Utc};

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph, Wrap};

use super::AgentDiffMode;
use super::AgentDiffView;
use super::App;
use super::ClickRegion;
use super::ClickTarget;
use super::Overlay;
use super::PeerSettingsCategory;
use super::SessionSettingsCategory;
use super::SettingsScope;
use super::TuiMode;
use super::short_session_id;
use super::theme;
use super::widgets;
use super::{HelpAction, HelpPage, SettingsFocus};

pub(super) mod approval;
#[cfg(test)]
mod command_palette_tests;
mod composer;
pub(super) mod content;
pub(super) use content::plain_command_text;
mod file_diff;
#[cfg(test)]
mod hub_tests;
#[cfg(test)]
mod list_tests;
mod settings;
#[cfg(test)]
mod settings_tests;
mod tool_activity;
#[cfg(test)]
mod tool_activity_tests;

/// Last `/`-separated segment of a model id (`anthropic/claude-opus-4-7` →
/// `claude-opus-4-7`). Bare ids without `/` are returned as-is. Used for the
/// status bar so the slug stays readable without the provider prefix.
fn model_slug(model: &str) -> &str {
    model.rsplit('/').next().unwrap_or(model)
}

/// Last reported input size is an estimate of current occupancy, not a fresh
/// tokenization of the transcript. Zero can also mean missing provider usage.
fn context_segment(
    tab: &super::Tab,
    telemetry: &chaz_core::session::usage::SessionTelemetry,
) -> (String, Option<f64>) {
    let call = telemetry
        .last_calls
        .get(&tab.current_agent)
        .filter(|call| call.requested_model == tab.effective_model);
    let used = call.and_then(|call| call.context_tokens);
    let ratio = used
        .filter(|_| tab.context_budget > 0)
        .map(|n| f64::from(n) / tab.context_budget as f64);
    let percentage = ratio.map_or_else(String::new, |r| format!(" ({:.1}%)", r * 100.0));
    let used = used.map_or_else(
        || "unknown".to_string(),
        |n| {
            format!(
                "{}{}",
                if call.is_some_and(|call| call.context_estimated) {
                    "~"
                } else {
                    ""
                },
                human_tokens(u64::from(n))
            )
        },
    );
    let max = if tab.context_budget == 0 {
        "unknown".to_string()
    } else {
        human_tokens(tab.context_budget as u64)
    };
    let label = if tab.roster.len() > 1 {
        format!("ctx({})", content::safe_line(&tab.current_agent))
    } else {
        "ctx".into()
    };
    (format!(" {label} {used}/{max}{percentage} tok"), ratio)
}

/// One-line preview of a ToolCall entry's content. Server writes ToolCall
/// content as `{name}({json_args})` (see `server.rs`). Returns
/// `(tool_name, args_preview)` — args collapsed to single line, truncated.
pub(super) fn summarize_tool_call(content: &str) -> (String, String) {
    let (name, rest) = content.split_once('(').unwrap_or((content, ""));
    let args = rest.strip_suffix(')').unwrap_or(rest);
    let oneline: String = args
        .chars()
        .map(|c| if c == '\n' { ' ' } else { c })
        .collect();
    let trimmed = oneline.split_whitespace().collect::<Vec<_>>().join(" ");
    (name.trim().to_string(), trimmed)
}

/// One-line preview of a ToolResult entry's content. Server writes
/// `{name}: {output}` or `{name}: ERROR: {output}`. Returns
/// `(tool_name, summary, is_error)`.
pub(super) fn summarize_tool_result(content: &str) -> (String, String, bool) {
    let (name, rest) = content.split_once(": ").unwrap_or((content, ""));
    let (is_error, body) = match rest.strip_prefix("ERROR: ") {
        Some(b) => (true, b),
        None => (false, rest),
    };
    let formatted = content::tool_output(body);
    let first = if formatted.starts_with(['{', '[']) {
        formatted.as_str()
    } else {
        formatted.lines().next().unwrap_or("")
    };
    let oneline = content::safe_line(&first.split_whitespace().collect::<Vec<_>>().join(" "));
    (name.trim().to_string(), oneline, is_error)
}

/// Truncate a String to at most `n` chars, appending `…` if shortened.
fn ellipsize(s: &str, n: usize) -> String {
    let t = truncate_chars(s, n);
    if t.len() < s.len() {
        format!("{t}…")
    } else {
        t.to_string()
    }
}

/// Visible slice of a cursor-driven list.
///
/// These lists render as one `Paragraph` of lines, so keeping the selection on
/// screen means choosing which rows to build at all. Building every row and
/// letting the pane clip them is what let a cursor walk off the bottom edge
/// while the list itself never moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ListWindow {
    /// First row to build.
    pub first: usize,
    /// One past the last row to build.
    pub end: usize,
    /// Offset to persist in `App::scroll` for this list.
    pub offset: usize,
}

impl ListWindow {
    /// `heights[i]` is row `i`'s line count and `budget` the lines available
    /// for rows, both excluding the list's fixed header and footer.
    pub(super) fn new(
        heights: &[usize],
        cursor: Option<usize>,
        budget: usize,
        offset: usize,
    ) -> Self {
        Self::fit(heights.len(), |i| heights[i], cursor, budget, offset)
    }

    /// [`ListWindow::new`] for the common case where every row is `height`
    /// lines tall. The session picker holds the whole session catalog, so it
    /// takes this path rather than materializing a `heights` vector per frame.
    pub(super) fn uniform(
        len: usize,
        height: usize,
        cursor: Option<usize>,
        budget: usize,
        offset: usize,
    ) -> Self {
        Self::fit(len, |_| height, cursor, budget, offset)
    }

    /// The window follows the cursor rather than recentering, so navigating
    /// inside it doesn't jitter the list. It always contains the cursor's row,
    /// even when that row alone is taller than the budget — that row then
    /// renders clipped rather than vanishing.
    ///
    /// `cursor` is `None` when this list's cursor currently sits outside it.
    /// The session picker's pinned "New session" row is the only such case: a
    /// `Some` there would be a lie, and reading it as row 0 would snap the
    /// window back to the top whenever the user selected that row.
    fn fit(
        len: usize,
        height: impl Fn(usize) -> usize,
        cursor: Option<usize>,
        budget: usize,
        offset: usize,
    ) -> Self {
        if len == 0 {
            return Self {
                first: 0,
                end: 0,
                offset: 0,
            };
        }
        // Everything fits: park at the top rather than honoring an offset left
        // over from when the list was longer.
        if (0..len).map(&height).sum::<usize>() <= budget {
            return Self {
                first: 0,
                end: len,
                offset: 0,
            };
        }
        let cursor = cursor.map(|c| c.min(len - 1));
        // Never leave the window past the last row — a list that shrank
        // self-corrects here, with no explicit offset reset — and never below
        // a cursor that has walked back above it.
        let mut first = offset.min(len - 1);
        if let Some(c) = cursor {
            first = first.min(c);
        }
        // Scroll down while the rows from `first` through the cursor overflow.
        if let Some(c) = cursor {
            let mut through_cursor: usize = (first..=c).map(&height).sum();
            while first < c && through_cursor > budget {
                through_cursor -= height(first);
                first += 1;
            }
        }
        // Fill whatever budget is left with the rows below.
        let mut end = first;
        let mut used = 0usize;
        while end < len && used + height(end) <= budget {
            used += height(end);
            end += 1;
        }
        // Always build at least one row, and always the cursor's — the second
        // is what keeps a row taller than the budget on screen, clipped.
        let floor = first + 1;
        let floor = cursor.map_or(floor, |c| floor.max(c + 1));
        Self {
            first,
            end: end.max(floor).min(len),
            offset: first,
        }
    }

    /// Row indices to build, in order.
    pub(super) fn rows(&self) -> std::ops::Range<usize> {
        self.first..self.end
    }
}

/// Prepare arbitrary content for rendering as ratatui `Line`s. Truncates
/// char-wise if requested (appending `…`), then splits on `\n`. A `Line`
/// must not contain embedded newlines — `WordWrapper` treats `\n` as
/// zero-width whitespace, concatenating adjacent words and corrupting
/// layout.
fn display_lines(content: &str, max_chars: Option<usize>) -> Vec<String> {
    let owned;
    let src: &str = match max_chars {
        Some(n) => {
            let t = truncate_chars(content, n);
            if t.len() < content.len() {
                owned = format!("{t}…");
                &owned
            } else {
                content
            }
        }
        None => content,
    };
    src.replace("\r\n", "\n")
        .split('\n')
        .map(content::safe_line)
        .collect()
}

pub(super) fn ui(
    f: &mut ratatui::Frame,
    app: &mut App,
    server: &Arc<Server>,
    backend: &BackendManager,
    config: &Config,
) {
    // Click regions are rebuilt from scratch each frame so coordinates match
    // what the user is currently seeing.
    app.click_regions.clear();
    if app.mode != TuiMode::Chat
        || app.overlay.is_some()
        || app.completion.is_some()
        || app.has_pending_approval()
    {
        app.selection.clear();
    }
    app.settings_list_area = None;
    app.visible_peer_agents = 0..0;
    app.settings_reader.viewport = None;
    if let Some(picker) = app.settings_picker.as_mut() {
        picker.viewport = Rect::default();
    }

    app.settings_layout = super::SettingsLayout::for_size(f.area().width, f.area().height);
    if app.settings_too_small() {
        let warning = app.operations.exit_warning();
        settings::ui_too_small(f, app, warning.is_some());
        if let Some(warning) = warning {
            draw_top_status_strip(f, app, &warning);
        }
        return;
    }

    // Mirror the fast-start gate so ui_chat (which has no `server` handle)
    // can show the "reconciling agents…" indicator until the deferred
    // at-startup work releases it.
    app.startup_ready = server.is_startup_ready();
    super::refresh::update_context_budget(app, server);
    // Refresh peer-side caches whenever any Settings page is up. The Peer
    // Settings views index into these directly for action keys ([r]
    // reload, [d] remove, Ctrl+↑↓ reorder); the Session→Agents picker
    // also reads `peer_agents_names` to populate its candidate list, so
    // it has to stay fresh in Session scope too.
    if matches!(app.mode, TuiMode::Settings(_)) {
        let mut names = server.agents().names();
        names.sort();
        app.peer_agents_names = names;
        if app.mode == TuiMode::Settings(SettingsScope::Peer)
            && PeerSettingsCategory::ALL.get(app.peer_settings_index)
                == Some(&PeerSettingsCategory::Extensions)
        {
            let mut agents = server.agent_index().list();
            agents.sort_by(|a, b| (&a.display_name, &a.db_id).cmp(&(&b.display_name, &b.db_id)));
            app.extension_agent_targets = agents
                .into_iter()
                .map(|entry| super::field_sheet::Target::Agent {
                    db_id: entry.db_id,
                    name: entry.display_name,
                })
                .collect();
        }
        if !app.operations.is_pending() {
            app.peer_defaults = server.default_agents();
        }
        app.peer_mcp_servers = server.mcp_registry().snapshot();
    }

    // Extension status segments rendered on a dedicated second status
    // line: the active tab's last read of its session's `extension_outputs`
    // store (the daemon writes it at the turn boundary), refreshed in the
    // background. Cloned so `ui_chat` can still take `&mut App`.
    let ext_segments = app
        .current()
        .map(|t| t.live.status_segments.clone())
        .unwrap_or_default();

    match app.mode {
        TuiMode::Jobs => super::jobs::draw(f, app),
        TuiMode::Chat => ui_chat(f, app, &ext_segments),
        TuiMode::NewSession => super::creation::draw(f, app),
        TuiMode::SessionPicker => ui_picker(f, app),
        TuiMode::ModelPicker => ui_model_picker(f, app),
        TuiMode::Settings(scope) => settings::ui_settings(f, app, scope, server, backend, config),
    }

    if app.overlay.is_some() {
        ui_overlay(f, app);
    }
    // The first quit must be visible above every mode and overlay. Leave the
    // composer, inline editor and picker drafts on screen; do not replace
    // their footers or introduce another confirmation state.
    if let Some(warning) = app.operations.exit_warning().or_else(|| {
        (app.mode != TuiMode::Chat)
            .then(|| backend_status(app))
            .flatten()
    }) {
        draw_top_status_strip(f, app, &warning);
    }
}

fn draw_top_status_strip(f: &mut ratatui::Frame, app: &mut App, text: &str) {
    let area = Rect {
        height: f.area().height.min(1),
        ..f.area()
    };
    if !area.is_empty() {
        theme::clear_surface(f, area);
        widgets::status_strip(f, area, text);
        app.click_regions.retain(|r| r.y >= area.bottom());
    }
}

fn backend_status(app: &App) -> Option<String> {
    let outcomes = app.operations.outcome_summary();
    if let Some(notice) = &app.backend_notice {
        Some(format!("{notice}{outcomes}"))
    } else {
        (!outcomes.is_empty()).then(|| outcomes.trim_start_matches(" · ").to_string())
    }
}

/// Centered popup rect: `percent_x%` wide × `percent_y%` tall, at least 20×5.
fn centered_rect(area: Rect, percent_x: u16, percent_y: u16) -> Rect {
    let w = area.width.saturating_mul(percent_x) / 100;
    let h = area.height.saturating_mul(percent_y) / 100;
    let w = w.max(20).min(area.width);
    let h = h.max(5).min(area.height);
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    Rect {
        x,
        y,
        width: w,
        height: h,
    }
}

pub(super) fn ui_overlay(f: &mut ratatui::Frame, app: &mut App) {
    let approval_pending = app.has_pending_approval();
    match &app.overlay {
        Some(Overlay::CommandPalette(_)) => {
            app.click_regions.clear();
            if let Some(Overlay::CommandPalette(palette)) = app.overlay.as_mut() {
                palette.draw(f, approval_pending);
            }
        }
        Some(Overlay::Branches { cursor, at }) => {
            let (cursor, at) = (*cursor, at.clone());
            app.click_regions.clear();
            ui_branches(f, app, cursor, &at);
        }
        Some(Overlay::Help { scroll }) => {
            let scroll = *scroll;
            ui_help_overlay(f, app, scroll, true);
        }
        Some(Overlay::ContextHelp(HelpPage::Commands { scroll })) => {
            let scroll = *scroll;
            app.click_regions.clear();
            ui_help_overlay(f, app, scroll, false);
        }
        Some(Overlay::ContextHelp(page)) => render_context_help(f, app, page),
        Some(Overlay::SessionPreview(_)) => {
            app.click_regions.clear();
            if let Some(Overlay::SessionPreview(preview)) = app.overlay.as_mut() {
                ui_session_preview(f, preview);
            }
        }
        Some(Overlay::RenamePrompt { .. }) => ui_rename_overlay(f, app),
        Some(Overlay::Fork(picker)) => {
            app.click_regions.clear();
            super::forks::render(f, picker, centered_rect(f.area(), 85, 80));
        }
        None => {}
    }
}

fn ui_branches(f: &mut ratatui::Frame, app: &App, cursor: usize, at: &eidetica::Snapshot) {
    let tab = app.active();
    let Some(view) = &tab.live.branch else {
        return;
    };
    let area = centered_rect(f.area(), 85, 70);
    let label = super::field_sheet::one_line(&tab.title());
    let block = Block::bordered()
        .title(format!(" {label} · choose a reply to continue after "))
        .title_bottom(" ↑/↓ choose · Enter view · Esc back ");
    let inner = block.inner(area);
    let cursor = cursor.min(view.replies.len().saturating_sub(1));
    let start = (cursor + 1).saturating_sub(usize::from(inner.height));
    let lines = if &view.displayed_at != at {
        vec![Line::from(
            "Session changed. Esc, then /branch to reselect.",
        )]
    } else if view.replies.is_empty() {
        vec![Line::from("No settled replies available")]
    } else {
        view.replies
            .iter()
            .enumerate()
            .skip(start)
            .take(inner.height.into())
            .map(|(i, reply)| {
                let tip = if reply.tip { " [tip]" } else { "" };
                let current = if view.selected.as_ref() == Some(&reply.point) {
                    " [viewing]"
                } else {
                    ""
                };
                let style = if i == cursor {
                    theme::selected()
                } else {
                    Style::default()
                };
                Line::styled(
                    format!(
                        "{} {}{tip}{current}",
                        if i == cursor { "›" } else { " " },
                        reply.preview
                    ),
                    style,
                )
            })
            .collect()
    };
    theme::clear_surface(f, area);
    f.render_widget(block, area);
    f.render_widget(Paragraph::new(lines), inner);
}

fn ui_session_preview(f: &mut ratatui::Frame, preview: &mut super::session_preview::Preview) {
    let area = f.area();
    theme::clear_surface(f, area);
    let width = area.width.min(76);
    let area = Rect { width, ..area };
    let parts = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .split(area);
    let id = short_session_id(&preview.row.session_db_id);
    let name = preview.row.name.as_deref().unwrap_or(&id);
    let title = content::clipped(&format!("Inspect session: {name}"), width);
    f.render_widget(
        Paragraph::new(Line::styled(title, theme::accent_bold())),
        parts[0],
    );

    let status = match preview.row.status {
        chaz_core::session::SessionStatus::Active => "",
        chaz_core::session::SessionStatus::Closed => " · Closed",
    };
    let mut lines = vec![Line::styled(
        format!("{} · {}{status}", id, preview.row.bridge.as_str()),
        theme::dim(),
    )];
    use super::session_preview::State;
    match &preview.state {
        State::Loading { .. } => lines.push(Line::from("Reading session metadata…")),
        State::Ready(None) => {
            lines.push(Line::styled("Session metadata unavailable", theme::error()))
        }
        State::Ready(Some(details)) => {
            let agents = details.agents.join(", ");
            let agents = if agents.is_empty() {
                "None recorded"
            } else {
                &agents
            };
            for (label, value) in [
                (
                    "Purpose",
                    details.description.as_deref().unwrap_or("Not set"),
                ),
                ("Agents", agents),
                ("Model pin", details.model.as_deref().unwrap_or("Not set")),
            ] {
                lines.push(Line::from(vec![
                    Span::styled(format!("{label:10} "), theme::dim()),
                    Span::raw(
                        chaz_core::security::approval_display::quarantine_capped(
                            value,
                            chaz_core::session::MAX_SESSION_DESCRIPTION_CHARS,
                        )
                        .text,
                    ),
                ]));
            }
        }
    }
    let panel = Paragraph::new(lines).wrap(Wrap { trim: true });
    let max_scroll = panel
        .line_count(width)
        .saturating_sub(parts[1].height as usize);
    preview.scroll = preview.scroll.min(max_scroll.min(u16::MAX as usize) as u16);
    f.render_widget(panel.scroll((preview.scroll, 0)), parts[1]);
    widgets::status_strip(
        f,
        parts[2],
        if max_scroll > 0 {
            " Esc back to sessions · ↑↓ read"
        } else {
            " Esc back to sessions"
        },
    );
}

fn render_context_help(f: &mut ratatui::Frame, app: &App, page: &HelpPage) {
    let area = f.area();
    let popup = if area.width >= 64 && area.height >= 14 {
        centered_rect(area, 80, 65)
    } else {
        area
    };
    theme::clear_surface(f, popup);
    let inner = if popup == area {
        popup
    } else {
        let block = Block::bordered().border_style(theme::accent());
        let inner = block.inner(popup);
        f.render_widget(block, popup);
        inner
    };
    let parts = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).split(inner);
    let mut lines = Vec::new();
    let footer;
    if let TuiMode::Settings(scope) = app.mode {
        let index = app.settings_index(scope);
        let (title, category) = match scope {
            SettingsScope::Peer => ("Peer Settings", PeerSettingsCategory::ALL[index].label()),
            SettingsScope::Session => (
                "Session Settings",
                SessionSettingsCategory::ALL[index].label(),
            ),
        };
        let (focus, keys) = match app.settings_focus {
            SettingsFocus::Category => (
                "Category",
                "↑↓ / Tab  Change category\n→         Move to detail",
            ),
            SettingsFocus::List if scope == SettingsScope::Session && category == "Models" => (
                "List",
                "↑↓        Select model scope\nEnter     Open model picker\n←         Focus category",
            ),
            SettingsFocus::List => ("List", "↑↓        Select a row\n←         Focus category"),
            SettingsFocus::Content => {
                ("Read", "↑↓ / Pg   Scroll detail\n←         Move focus left")
            }
        };
        let title = if scope == SettingsScope::Session {
            app.current().map_or_else(
                || format!("Help / {title}"),
                |tab| format!("Help / {title}: {}", tab.title()),
            )
        } else {
            format!("Help / {title}")
        };
        lines.push(Line::styled(title, theme::accent_bold()));
        lines.push(Line::from(format!("{category} / {focus} · Keys here")));
        lines.extend(keys.lines().map(Line::from));
        footer = "Esc close Help";
    } else {
        let title = app.current().map(|t| t.title()).unwrap_or_default();
        lines.push(Line::styled(
            format!("Help / Conversation: {title}"),
            theme::accent_bold(),
        ));
        if app.has_pending_approval() {
            lines.push(Line::from("Approval waiting. Close Help to review."));
            footer = "Esc close Help";
        } else if let HelpPage::Actions(row) = page {
            lines.push(Line::from("Keys here   [Actions]"));
            let window = ListWindow::uniform(
                HelpAction::ALL.len(),
                1,
                Some(*row),
                parts[0].height.saturating_sub(2) as usize,
                0,
            );
            for i in window.rows() {
                lines.push(Line::from(vec![
                    Span::raw(if *row == i { "> " } else { "  " }),
                    Span::styled(
                        HelpAction::ALL[i].label(),
                        if *row == i {
                            theme::accent_bold()
                        } else {
                            Style::default()
                        },
                    ),
                ]));
            }
            footer = "↑↓ choose · Enter open · Tab · Esc close";
        } else {
            lines.push(Line::from("[Keys here]   Actions"));
            lines.push(Line::from("Enter     Submit composer"));
            lines.push(Line::from("Ctrl+S    Open Session Settings"));
            lines.push(Line::from("Ctrl+P/K  Command palette · /sessions hub"));
            lines.push(Line::from(if app.completion.is_some() {
                "Esc       Dismiss completion"
            } else if app.current().is_some_and(|tab| tab.active_turns > 0) {
                "Esc       Stop active turn"
            } else {
                "Esc       Quit idle conversation"
            }));
            lines.push(Line::from("Shortcut not reaching Chaz? Tab."));
            footer = "Tab Actions · Esc close Help";
        }
    }
    f.render_widget(Paragraph::new(lines), parts[0]);
    widgets::status_strip(f, parts[1], footer);
}

/// Grouped help catalog — the shared command catalog (see
/// `input::command_catalog`). A `#`-prefixed entry is a section header; every
/// other row is a clickable command that inserts its template on click.
fn help_entries() -> Vec<(&'static str, &'static str)> {
    super::input::command_catalog()
}

fn ui_help_overlay(f: &mut ratatui::Frame, app: &mut App, scroll: u16, insert: bool) {
    let area = f.area();
    let popup = centered_rect(area, 80, 80);

    // Dim/disable-click backdrop: clicks here dismiss the overlay.
    if insert {
        app.click_regions.push(ClickRegion {
            x: area.x,
            y: area.y,
            w: area.width,
            h: area.height,
            target: ClickTarget::OverlayDismiss,
        });
    }

    theme::clear_surface(f, popup);

    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::accent())
        .title(if insert {
            " Help — Esc close · ↑↓ scroll · Ctrl+T thinking · click a row to insert "
        } else {
            " Commands · Esc close · ↑↓ scroll "
        })
        .title_style(
            Style::default()
                .fg(theme::palette().warn)
                .add_modifier(Modifier::BOLD),
        );

    let inner = block.inner(popup);
    f.render_widget(block, popup);

    let entries = help_entries();
    let mut lines: Vec<Line> = Vec::new();
    // y cursor relative to `inner`: start at 0, advance per line. We push a
    // click region for each command row, using the post-scroll absolute y.
    for (row_idx, (cmd, desc)) in entries.iter().enumerate() {
        let abs_y_i = inner.y as i32 + row_idx as i32 - scroll as i32;
        if cmd.starts_with('#') {
            let header = cmd.trim_start_matches('#').trim();
            lines.push(Line::from(vec![Span::styled(
                format!("  {header}"),
                Style::default()
                    .fg(theme::palette().tool)
                    .add_modifier(Modifier::BOLD),
            )]));
        } else {
            // Only register hit-tests for rows that are visible inside the
            // popup after scrolling — off-screen rows shouldn't capture clicks.
            if insert
                && abs_y_i >= inner.y as i32
                && abs_y_i < (inner.y as i32 + inner.height as i32)
            {
                app.click_regions.push(ClickRegion {
                    x: inner.x,
                    y: abs_y_i as u16,
                    w: inner.width,
                    h: 1,
                    target: ClickTarget::HelpCommand(cmd),
                });
            }
            lines.push(Line::from(vec![
                Span::styled(format!("  {cmd}"), theme::accent()),
                Span::raw(" "),
                Span::styled(*desc, theme::dim()),
            ]));
        }
    }

    let paragraph = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((scroll, 0));
    f.render_widget(paragraph, inner);
}

/// Modal text input for renaming the highlighted session from the picker.
/// Empty submission clears the alias. Esc cancels. Clicks outside the popup
/// dismiss.
fn ui_rename_overlay(f: &mut ratatui::Frame, app: &mut App) {
    // Pull the overlay fields out by clone so we don't hold an immutable
    // borrow of `app` while pushing click regions below.
    let (title, input, cursor) = match &app.overlay {
        Some(Overlay::RenamePrompt {
            title,
            input,
            cursor,
            ..
        }) => (title.clone(), input.clone(), *cursor),
        _ => return,
    };

    let area = f.area();
    // Compact popup — one line for the title bar, one for the input, one for
    // the help footer, plus borders.
    let w = area.width.saturating_mul(60) / 100;
    let w = w.max(30).min(area.width);
    let h: u16 = 5;
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    let popup = Rect {
        x,
        y,
        width: w,
        height: h,
    };

    // Click anywhere outside the popup → dismiss. Inside the popup we don't
    // register fine-grained regions; keyboard owns the editing UX.
    app.click_regions.push(ClickRegion {
        x: area.x,
        y: area.y,
        w: area.width,
        h: area.height,
        target: ClickTarget::OverlayDismiss,
    });

    theme::clear_surface(f, popup);

    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::accent())
        .title(format!(" {title} "))
        .title_style(
            Style::default()
                .fg(theme::palette().warn)
                .add_modifier(Modifier::BOLD),
        );
    let inner = block.inner(popup);
    f.render_widget(block, popup);

    let chunks = Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).split(inner);

    let input_widget = Paragraph::new(input.as_str());
    f.render_widget(input_widget, chunks[0]);

    let help = Paragraph::new(" [Enter] save · empty = clear · [Esc] cancel").style(theme::dim());
    f.render_widget(help, chunks[1]);

    let cursor_x = chunks[0].x + cursor as u16;
    let cursor_y = chunks[0].y;
    f.set_cursor_position((cursor_x, cursor_y));
}

const DRAFT_LABEL: &str = "draft · Esc stop";

/// Plain text only: the draft stays out of transcript wrapping, copy and hits.
fn draft_preview(text: &str, width: u16, available: u16) -> Option<(Paragraph<'static>, u16)> {
    // Leave at least one transcript row plus room for the preview's title.
    let body_cap = available.saturating_sub(2).min(3);
    if width == 0 || body_cap == 0 || text.is_empty() {
        return None;
    }
    let lines: Vec<_> = display_lines(text, None)
        .into_iter()
        .map(Line::from)
        .collect();
    let body = Paragraph::new(lines).wrap(Wrap { trim: false });
    let total = body.line_count(width);
    let height = total.min(body_cap as usize) as u16;
    let skip = total.saturating_sub(height as usize).min(u16::MAX as usize) as u16;
    let panel = body.scroll((skip, 0)).style(theme::dim()).block(
        Block::new()
            .borders(ratatui::widgets::Borders::TOP)
            .border_style(theme::border())
            .title(DRAFT_LABEL),
    );
    Some((panel, height + 1))
}

pub(super) fn ui_chat(f: &mut ratatui::Frame, app: &mut App, ext_segments: &[String]) {
    let has_approval = app.has_pending_approval();
    let turn_status = app.active().turn_status();
    // Dedicated 1-line strip for extension-contributed status segments,
    // sitting just above the core status bar so it never fights the
    // `agent | model | messages` line. Hidden (height 0) when no
    // extension has contributed a segment.
    let ext_status_h: u16 = if ext_segments.is_empty() { 0 } else { 1 };
    let backend_status = backend_status(app);
    let backend_status_h = u16::from(backend_status.is_some());
    // 1-line tab bar at the top. Always present even with one tab so the user
    // has a consistent affordance.
    let composer = composer::draft(
        &app.input,
        app.cursor,
        &app.paste,
        f.area().width.saturating_sub(2),
    );
    // Reserve a transcript row even when the draft is taller than the screen.
    let composer_h = (composer.lines.len().min(u16::MAX as usize) as u16)
        .saturating_add(2)
        .min(
            f.area()
                .height
                .saturating_sub(3 + ext_status_h + backend_status_h)
                .max(3),
        );
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(ext_status_h),
        Constraint::Length(
            if composer_h + 4 + ext_status_h + backend_status_h > f.area().height {
                1
            } else {
                2
            },
        ),
        Constraint::Length(backend_status_h),
        Constraint::Length(if app.active().live.worker_observer {
            1
        } else {
            composer_h
        }),
    ])
    .split(f.area());

    render_tab_bar(f, app, chunks[0]);
    if let Some(status) = backend_status {
        widgets::status_strip(f, chunks[4], &status);
    }

    let mut messages_area = if app.active().live.worker_observer {
        let observer =
            Layout::vertical([Constraint::Length(2), Constraint::Min(0)]).split(chunks[1]);
        let parent = if app.active().live.workers.data.parent.is_some() {
            "Parent (Alt+P /parent) · Workers (Alt+W /workers)"
        } else if app.active().live.workers.data.parent_error.is_some() {
            "Parent unavailable · Workers (Alt+W /workers)"
        } else {
            "Legacy ancestry unknown · Workers (Alt+W /workers)"
        };
        f.render_widget(
            Paragraph::new(format!("Worker transcript · inspection only\n{parent}"))
                .style(theme::text_on_bar()),
            observer[0],
        );
        if observer[0].height > 1 && app.active().live.workers.data.parent.is_some() {
            app.click_regions.push(ClickRegion {
                x: observer[0].x,
                y: observer[0].y + 1,
                w: observer[0].width.min(30),
                h: 1,
                target: ClickTarget::OpenParent,
            });
        }
        observer[1]
    } else if app.active().job.is_some() {
        let observer = Layout::vertical([
            Constraint::Length(3.min(chunks[1].height.saturating_sub(3))),
            Constraint::Min(0),
        ])
        .split(chunks[1]);
        f.render_widget(
            Paragraph::new(super::jobs::banner(app.active())).style(theme::text_on_bar()),
            observer[0],
        );
        observer[1]
    } else if let Some(origin) = &app.active().live.fork_origin {
        let [header, transcript] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(chunks[1]);
        let parent = origin.parent.to_string();
        let point = origin.reply.chars().take(8).collect::<String>();
        f.render_widget(
            Paragraph::new(format!(
                "Open parent (Alt+P) · Fork of {} after reply {}",
                &parent[..parent.len().min(17)],
                point
            ))
            .style(theme::text_on_bar()),
            header,
        );
        app.click_regions.push(ClickRegion {
            x: header.x,
            y: header.y,
            w: header.width.min(19),
            h: header.height,
            target: ClickTarget::OpenParent,
        });
        transcript
    } else {
        chunks[1]
    };
    let inner_x = messages_area.x.saturating_add(1);
    let top_pad = u16::from(messages_area.height > 1);
    let inner_y = messages_area.y.saturating_add(top_pad);
    let inner_width = messages_area.width.saturating_sub(2);
    let available = messages_area.height.saturating_sub(top_pad);
    let files_open = super::input::files_eligible(app) && app.files.is_open();
    let unobstructed =
        !has_approval && app.overlay.is_none() && app.completion.is_none() && !files_open;
    let draft = match turn_status.as_deref() {
        Some(TurnStatus::Draft(text)) if unobstructed => {
            draft_preview(text, inner_width, available)
        }
        _ => None,
    };
    let draft_rows = draft.as_ref().map_or(0, |(_, height)| *height);
    messages_area.height -= draft_rows;
    let messages_height = available - draft_rows;

    let active_tab = app.active_tab;
    let (debug_mode, expand_all) = (app.debug_mode, app.tabs[active_tab].expand_all);
    refresh_transcript(
        &mut app.tabs[active_tab],
        &app.agent_names,
        debug_mode,
        expand_all,
        inner_width,
    );
    let jump_call = app.active_mut().live.jump_call.take();
    let jump_reply = app.active_mut().live.jump_reply.take();
    let tab = app.active();
    let activity = tab
        .job
        .is_none()
        .then(|| turn_activity_line(tab.active_turns))
        .flatten();

    let mut scroll_offset = tab.scroll_offset;
    // Never surface the full session DB id here — it's long and noisy. Show
    // the alias if set, otherwise a short id prefix; the full id is available
    // via /info and /share when actually needed.
    let session_label = tab.title();
    let current_agent = tab.current_agent.clone();
    let effective_model = tab.effective_model.clone();
    let roster = tab.roster.clone();
    // Snapshot totals include observed calls even before the turn publishes a
    // final Message. Legacy sessions still use their recorded turn summaries.
    let legacy;
    let telemetry = match &tab.live.telemetry {
        Some(telemetry) => telemetry,
        None => {
            legacy = chaz_core::session::usage::SessionTelemetry::from_entries(&tab.entries);
            &legacy
        }
    };
    let telemetry_cost = telemetry.totals.cost_text();
    let usage_segment = {
        let totals = &telemetry.totals;
        if totals.calls == 0 {
            String::new()
        } else {
            let prompt = totals.prompt_tokens + totals.estimated.prompt_tokens;
            let completion = totals.completion_tokens + totals.estimated.completion_tokens;
            let partial = totals.coverage.prompt_reported + totals.coverage.prompt_estimated
                < totals.calls
                || totals.coverage.completion_reported + totals.coverage.completion_estimated
                    < totals.calls;
            let approximate =
                totals.coverage.prompt_estimated > 0 || totals.coverage.completion_estimated > 0;
            let cache = if totals.coverage.cached_reported == totals.calls {
                if prompt > 0 {
                    format!(
                        "{}% cached",
                        (totals.cached_tokens as f64 / prompt as f64 * 100.0).round() as u64
                    )
                } else {
                    "cache unknown".into()
                }
            } else if totals.coverage.cached_reported == 0 {
                "cache unknown".into()
            } else {
                "cache partial".into()
            };
            let prompt = if totals.coverage.prompt_reported + totals.coverage.prompt_estimated == 0
            {
                "unknown".into()
            } else {
                human_tokens(prompt)
            };
            let completion = if totals.coverage.completion_reported
                + totals.coverage.completion_estimated
                == 0
            {
                "unknown".into()
            } else {
                human_tokens(completion)
            };
            format!(
                "{}{}/{} tok{}{} • {cache} • {}",
                if approximate { "~" } else { "" },
                prompt,
                completion,
                if partial { " partial" } else { "" },
                if approximate {
                    format!(
                        " ({}/{} reported)",
                        human_tokens(totals.prompt_tokens),
                        human_tokens(totals.completion_tokens)
                    )
                } else {
                    String::new()
                },
                telemetry_cost
            )
        }
    };
    // Match the resolved agent's latest call to its effective input budget;
    // aggregate prompt usage sums ReAct calls and is not context occupancy.
    let (ctx_segment, ratio) = context_segment(tab, telemetry);
    // Window the cached transcript: only the logical lines that intersect
    // the viewport are cloned and wrapped this frame. `Paragraph` wraps each
    // `Line` independently, so starting at the first visible logical line and
    // scrolling past its hidden head draws the same cells as wrapping the
    // whole transcript and scrolling to `scroll`.
    let cache = &tab.live.render;
    let transcript_height = *cache.offsets.last().unwrap_or(&0);
    let activity_height = activity
        .as_ref()
        .map_or(0, |l| wrapped_height(l, inner_width));
    let content_height = transcript_height + activity_height;
    let messages_height = messages_height as usize;
    // Collapsing output or resizing can leave a bottom-relative offset beyond
    // the new top. Persist the clamp so down-scroll responds immediately rather
    // than paying off thousands of invisible rows before the viewport moves.
    let max_scroll = content_height.saturating_sub(messages_height);
    if scroll_offset != 0 && tab.live.draft_rows != draft_rows {
        // The preview steals rows below the transcript. Keep the top visible
        // row anchored when scrolled back, but still follow at the bottom.
        let old_height = available.saturating_sub(tab.live.draft_rows) as usize;
        let old_max = content_height.saturating_sub(old_height);
        let anchor = old_max.saturating_sub(scroll_offset as usize);
        scroll_offset = max_scroll.saturating_sub(anchor).min(u16::MAX as usize) as u16;
    }
    if let Some(reply) = jump_reply
        && let Some(offset) = cache.message_offsets.get(&reply)
    {
        scroll_offset = max_scroll.saturating_sub(*offset).min(u16::MAX as usize) as u16;
    }
    if let Some(call) = jump_call
        && let Some(index) = tab
            .live
            .tool_activity
            .items
            .iter()
            .position(|i| i.key == call)
        && let Some((line, _)) = cache
            .clicks
            .iter()
            .find(|(_, target)| matches!(target, ClickTarget::ToggleToolItem(i) if *i == index))
    {
        scroll_offset = max_scroll
            .saturating_sub(cache.offsets[*line])
            .min(u16::MAX as usize) as u16;
    }
    let scroll_offset = (scroll_offset as usize).min(max_scroll) as u16;
    let scroll = max_scroll - scroll_offset as usize;
    let view_end = scroll + messages_height;
    // First logical line whose wrapped rows reach past `scroll`.
    let first = cache.offsets[1..].partition_point(|&end| end <= scroll);
    let mut visible: Vec<Line<'static>> = cache.lines[first..]
        .iter()
        .zip(&cache.offsets[first..])
        .take_while(|(_, start)| **start < view_end)
        .map(|(l, _)| l.clone())
        .collect();
    if transcript_height < view_end
        && let Some(line) = activity
    {
        visible.push(line);
    }
    let head_skip = scroll.saturating_sub(cache.offsets.get(first).copied().unwrap_or(0));
    let head_skip = head_skip.min(u16::MAX as usize) as u16;

    // Include wrapped header rows and right-hand padding, but no body rows.
    // Clip partially visible headers at both viewport edges.
    let clicks: Vec<ClickRegion> = cache
        .clicks
        .iter()
        .filter_map(|&(logical_idx, target)| {
            let first_row = cache.offsets[logical_idx];
            let last_row = cache.offsets[logical_idx + 1];
            let top = first_row.max(scroll);
            let bottom = last_row.min(view_end);
            (top < bottom).then(|| ClickRegion {
                x: inner_x,
                y: inner_y.saturating_add((top - scroll) as u16),
                w: inner_width,
                h: (bottom - top) as u16,
                target,
            })
        })
        .collect();
    // A failed background read leaves the last good data on screen; say so
    // rather than letting it pass for fresh.
    let refresh_indicator = if tab.live.unbound && app.backend_available {
        " | ⚠ cached tab · reopening"
    } else if tab.live.error.is_some() {
        " | ⚠ refresh failed (cached)"
    } else if tab.live.snapshot_overdue {
        " | ⚠ refresh overdue (cached)"
    } else if tab.live.agent_config_stale {
        " | ⚠ agent config stale"
    } else if tab.live.pending() {
        " | ⟳ refreshing (cached)"
    } else {
        ""
    };
    let operation_indicator = app.operations.indicator_with_status(refresh_indicator);
    let _ = tab;
    app.tabs[active_tab].scroll_offset = scroll_offset;
    app.tabs[active_tab].live.draft_rows = draft_rows;
    app.click_regions.extend(clicks);

    let messages = Paragraph::new(visible)
        .wrap(Wrap { trim: false })
        .scroll((head_skip, 0))
        .block(
            Block::new()
                .borders(ratatui::widgets::Borders::LEFT)
                .border_style(theme::border())
                .padding(ratatui::widgets::Padding::new(0, 1, top_pad, 0)),
        );
    f.render_widget(messages, messages_area);
    let tab = &app.tabs[active_tab];
    app.selection.viewport(
        &tab.session_db_id,
        tab.live.transcript_rev,
        Rect::new(inner_x, inner_y, inner_width, messages_height as u16),
        scroll,
    );
    app.selection
        .highlight(&tab.live.render.copy_text, f.buffer_mut());
    if let Some((panel, height)) = draft {
        f.render_widget(
            panel,
            Rect::new(inner_x, messages_area.bottom(), inner_width, height),
        );
    }

    let debug_indicator = if app.debug_mode { " | DEBUG" } else { "" };
    let expand_indicator = if app.active().expand_all {
        " | EXP"
    } else {
        ""
    };
    // Fast-start: the TUI draws before the deferred at-startup work (agent
    // reconcile) finishes. Surface that so a held first turn doesn't look
    // like a hang. Clears itself once the gate opens.
    let startup_indicator = if app.startup_ready {
        ""
    } else {
        " | ⟳ reconciling agents…"
    };

    // Keep the host visible when the full roster won't fit beside context.
    let multi_agent = roster.len() > 1;
    let agent_segment = if multi_agent {
        let list = roster
            .iter()
            .map(|r| {
                let host = if r.is_host { "*" } else { "" };
                if r.model.is_empty() {
                    format!("{}{host}", r.name)
                } else {
                    format!("{}{host}→{}", r.name, model_slug(&r.model))
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!("agents: {list}")
    } else {
        let model = if effective_model.is_empty() {
            "—"
        } else {
            model_slug(&effective_model)
        };
        format!("agent: {current_agent} · model: {model}")
    };

    let width = chunks[3].width as usize;
    let mut primary = Line::default();
    if let Some(r) = ratio.filter(|_| width >= ctx_segment.width() + 10) {
        let filled = (r.min(1.0) * 8.0).ceil() as usize;
        let style = if r >= 1.0 {
            theme::error()
        } else if r >= 0.8 {
            theme::warn()
        } else {
            theme::accent()
        };
        primary.push_span(Span::styled(format!(" {}", "━".repeat(filled)), style));
        primary.push_span(Span::styled("─".repeat(8 - filled), theme::dim()));
    }
    primary.push_span(ctx_segment);
    let available = width.saturating_sub(primary.width() + 2) as u16;
    let agent_segment = if multi_agent && agent_segment.width() > available as usize {
        if let Some(host) = roster.iter().find(|r| r.is_host) {
            let label = format!("{} agents · host {}", roster.len(), host.name);
            let with_model = format!("{label}→{}", model_slug(&host.model));
            if !host.model.is_empty() && with_model.width() <= usize::from(available) {
                with_model
            } else {
                label
            }
        } else {
            format!("{} agents", roster.len())
        }
    } else {
        agent_segment
    };
    primary.push_span(Span::styled(
        format!("  {}", content::clipped(&agent_segment, available)),
        theme::accent_bold(),
    ));

    let observer = app.active().live.worker_observer || app.active().job.is_some();
    let feedback = if app.active().live.worker_observer && app.operations.notice.is_none() {
        &app.active().live.input_feedback[..]
    } else {
        ""
    };
    let state = format!("{operation_indicator} {feedback}{startup_indicator}");
    let state = state.trim_start_matches([' ', '|']);
    let mut secondary = Line::default();
    if !state.is_empty() {
        secondary.push_span(Span::styled(
            format!(" {} ", content::safe_line(state)),
            theme::warn(),
        ));
    }
    let compact = !observer && chunks[3].height == 1;
    if !observer {
        let flags = format!("{debug_indicator}{expand_indicator}");
        if compact {
            let available = width.saturating_sub(secondary.width() + flags.width() + 1);
            let name = content::clipped(&session_label, available as u16);
            secondary.push_span(Span::styled(format!(" {name}"), theme::dim()));
        }
        secondary.push_span(Span::styled(flags, theme::accent_bold()));
    }
    if !observer && !compact && !usage_segment.is_empty() {
        let usage = if secondary.width() + usage_segment.width() < width {
            usage_segment
        } else {
            telemetry_cost
        };
        secondary.push_span(format!(" {usage}"));
    }
    if !compact {
        secondary.push_span(Span::styled(
            format!(
                "  {}",
                content::clipped(
                    &session_label,
                    width.saturating_sub(secondary.width() + 2) as u16
                )
            ),
            theme::dim(),
        ));
    }
    let status_lines = if observer || compact {
        vec![secondary]
    } else {
        vec![primary, secondary]
    };
    // Extension status strip — only drawn when an extension contributed a
    // segment (otherwise `ext_status_h` is 0 and `chunks[2]` is empty).
    // Segments are already ordered alphabetically by key (BTreeMap on the
    // hub side); join with a separator, width-truncate, and render dim on
    // the same dark background as the core status bar below it.
    if !ext_segments.is_empty() {
        let joined = format!(" {}", ext_segments.join(" │ "));
        let ext_text = truncate_chars(&joined, chunks[2].width as usize);
        let ext_status = Paragraph::new(content::safe_line(ext_text)).style(theme::dim_on_bar());
        f.render_widget(ext_status, chunks[2]);
    }

    let status = Paragraph::new(status_lines).style(theme::text_on_bar());
    f.render_widget(status, chunks[3]);

    if app.active().live.worker_observer {
        f.render_widget(
            Paragraph::new(if app.input.starts_with('/') {
                app.input.clone()
            } else {
                "Alt+P parent · Alt+W workers · Esc sessions · Ctrl+O tools · Ctrl+T thinking"
                    .into()
            })
            .style(theme::dim()),
            chunks[5],
        );
        approval::draw(f, app);
        return;
    }
    let branch_prompt = app
        .active()
        .live
        .branch
        .as_ref()
        .map(super::branches::View::prompt);
    let turn_title = match turn_status.as_deref() {
        Some(TurnStatus::Tool(name)) => {
            let safe = chaz_core::security::approval_display::quarantine(name);
            Some(format!(" > running {} · Esc stop ", safe.text))
        }
        Some(TurnStatus::Draft(_)) if draft_rows == 0 && unobstructed => {
            Some(format!(" > {DRAFT_LABEL} "))
        }
        _ => None,
    };
    render_composer(
        f,
        chunks[5],
        &composer,
        if let Some(prompt) = &branch_prompt {
            prompt
        } else if app.active().job.is_some() {
            super::jobs::composer_title(app.active())
        } else if let Some(status) = &turn_title {
            status
        } else if app.active().active_turns > 0 {
            " > next-call input "
        } else {
            " > "
        },
        app.overlay.is_none(),
        app.overlay.is_none() && !has_approval,
    );
    // Keep the draft and completion state, but don't cover an approval with
    // the popup or publish completion hit regions while it is hidden.
    if files_open {
        composer::file_popup(f, app, chunks[1].y, chunks[5]);
    } else if !has_approval && app.overlay.is_none() {
        render_completion_popup(f, app, chunks[1], chunks[5]);
    }
    approval::draw(f, app);
}

fn render_composer(
    f: &mut ratatui::Frame,
    area: Rect,
    composer: &composer::Composer,
    title: &str,
    focused: bool,
    show_help: bool,
) {
    let visible_h = area.height.saturating_sub(2) as usize;
    let start = composer
        .cursor_row
        .saturating_sub(visible_h.saturating_sub(1));
    let mut block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::border())
        .title(Span::styled(title, theme::accent()));
    if show_help && area.width as usize >= title.width() + 12 {
        block = block.title_top(Line::styled(" F1 Help ", theme::dim()).right_aligned());
    }
    let input = Paragraph::new(composer.lines[start..].join("\n")).block(block);
    f.render_widget(input, area);
    if visible_h > 0 && focused {
        f.set_cursor_position((
            area.x + composer.cursor_col + 1,
            area.y + (composer.cursor_row - start) as u16 + 1,
        ));
    }
}

/// Render the loading draft without a database-backed tab.
pub(super) fn ui_loading(f: &mut ratatui::Frame, app: &App, label: &str, status: &str) {
    ui_loading_draft(
        f,
        &app.input,
        app.cursor,
        &app.paste,
        label,
        status,
        "Draft not submitted · Ctrl+C quit",
    );
}

pub(super) fn ui_loading_draft(
    f: &mut ratatui::Frame,
    input: &str,
    cursor: usize,
    paste: &super::paste::Paste,
    label: &str,
    status: &str,
    footer: &str,
) {
    let composer = composer::draft(input, cursor, paste, f.area().width.saturating_sub(2));
    let height = (composer
        .lines
        .len()
        .saturating_add(2)
        .min(u16::MAX as usize) as u16)
        .min(f.area().height.saturating_sub(3).max(3));
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(height),
    ])
    .split(f.area());
    widgets::status_strip(f, chunks[0], &format!(" {label} · loading"));
    f.render_widget(
        Paragraph::new(status).wrap(Wrap { trim: false }).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .title(" Chaz "),
        ),
        chunks[1],
    );
    widgets::status_strip(f, chunks[2], footer);
    render_composer(f, chunks[3], &composer, " > ", true, false);
}

/// Slash-command completion dropdown. Anchored to the bottom-left of the input
/// box (`input_area`), growing upward, clamped to the transcript region
/// (`msg_area`). Renders nothing when no completion is active. Records a click
/// region per visible row so a click accepts that command.
fn render_completion_popup(
    f: &mut ratatui::Frame,
    app: &mut App,
    msg_area: Rect,
    input_area: Rect,
) {
    // Snapshot the cheap-to-copy completion state so we don't hold a borrow
    // of `app.completion` while pushing into `app.click_regions` below
    // (the `&'static str` pairs are just pointers — clone is trivial).
    let (matches, selected): (Vec<(&'static str, &'static str)>, usize) = match &app.completion {
        Some(c) if !c.matches.is_empty() => (c.matches.clone(), c.selected),
        _ => return,
    };

    const MAX_ROWS: usize = 8;
    let total = matches.len();
    let visible = total.min(MAX_ROWS);

    // Scroll the window so the selected row stays in view.
    let start = if selected >= visible {
        selected - visible + 1
    } else {
        0
    };

    // Box height = rows + top/bottom border. Clamp to available space above
    // the input box so it never overruns the transcript.
    let max_h = input_area.y.saturating_sub(msg_area.y);
    let h = ((visible as u16) + 2).min(max_h.max(3));
    let inner_rows = h.saturating_sub(2) as usize;
    let w = input_area.width;
    let x = input_area.x;
    let y = input_area.y.saturating_sub(h);

    let popup = Rect {
        x,
        y,
        width: w,
        height: h,
    };

    theme::clear_surface(f, popup);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::border())
        .title(" commands — ↑↓ select · Tab insert · Esc dismiss ")
        .title_style(theme::warn());
    let inner = block.inner(popup);
    f.render_widget(block, popup);

    let cmd_w = matches
        .iter()
        .map(|(c, _)| c.len())
        .max()
        .unwrap_or(0)
        .min(28);

    let mut lines: Vec<Line> = Vec::new();
    for (i, (cmd, desc)) in matches.iter().enumerate().skip(start).take(inner_rows) {
        let is_sel = i == selected;
        let marker = if is_sel { "▸ " } else { "  " };
        let cmd_style = if is_sel {
            Style::default()
                .fg(theme::palette().selected_fg)
                .bg(theme::palette().accent)
                .add_modifier(Modifier::BOLD)
        } else {
            theme::accent()
        };
        let desc_style = if is_sel {
            Style::default()
                .fg(theme::palette().selected_fg)
                .bg(theme::palette().accent)
        } else {
            theme::dim()
        };
        lines.push(Line::from(vec![
            Span::styled(marker, cmd_style),
            Span::styled(format!("{cmd:<cmd_w$}"), cmd_style),
            Span::raw("  "),
            Span::styled(*desc, desc_style),
        ]));

        // Click region for this visible row (absolute terminal coords).
        let row_y = inner.y + (i - start) as u16;
        if row_y < inner.y + inner.height {
            app.click_regions.push(ClickRegion {
                x: inner.x,
                y: row_y,
                w: inner.width,
                h: 1,
                target: ClickTarget::CompletionSelect(i),
            });
        }
    }

    let para = Paragraph::new(lines);
    f.render_widget(para, inner);
}

/// Wrapped transcript lines for one tab, plus the logical line of every
/// clickable entry header. Rebuilt only when [`TranscriptKey`] changes — never
/// per keystroke — so typing, scrolling and status updates redraw in time
/// proportional to the viewport, not the session length.
#[derive(Default)]
pub(super) struct TranscriptCache {
    key: Option<TranscriptKey>,
    lines: Vec<Line<'static>>,
    /// (logical line idx, target). `ui_chat` maps each header to its visible rows.
    clicks: Vec<(usize, ClickTarget)>,
    /// Cumulative wrapped height before each logical line; one extra
    /// trailing element holds the total. Mirrors ratatui's word wrap by
    /// probing each line on its own, which is how `Paragraph` wraps.
    offsets: Vec<usize>,
    message_offsets: HashMap<String, usize>,
    pub(super) copy_text: super::selection::CopyText,
    markdown: MarkdownCache,
}

type MarkdownRows = Vec<(Line<'static>, String)>;

struct MarkdownProjection {
    source: String,
    rows: MarkdownRows,
    bytes: usize,
}

/// Only retain projections used by the latest rebuild, independent of the
/// layout and its click/selection coordinates. Overflow still renders normally.
#[derive(Default)]
struct MarkdownCache {
    entries: HashMap<usize, MarkdownProjection>,
    bytes: usize,
}

impl MarkdownCache {
    const MAX_BYTES: usize = 8 * 1024 * 1024;

    fn project(
        &mut self,
        previous: &mut HashMap<usize, MarkdownProjection>,
        index: usize,
        source: &str,
        width: u16,
    ) -> MarkdownRows {
        let remaining = Self::MAX_BYTES - self.bytes;
        if let Some(projection) = previous.remove(&index)
            && projection.source == source
        {
            if projection.bytes <= remaining {
                let rows = projection.rows.clone();
                self.bytes += projection.bytes;
                self.entries.insert(index, projection);
                return rows;
            }
            return projection.rows;
        }

        let rows = content::markdown(source, width);
        // Account for per-entry overhead, buffers and styled spans as well
        // as text; short lines and densely highlighted code are not free.
        let bytes = 128
            + size_of::<MarkdownProjection>()
            + source.len()
            + rows.capacity() * size_of::<(Line<'static>, String)>()
            + rows
                .iter()
                .map(|(line, copy)| {
                    copy.capacity()
                        + line.spans.capacity() * size_of::<Span<'static>>()
                        + line
                            .spans
                            .iter()
                            .map(|span| match &span.content {
                                std::borrow::Cow::Borrowed(_) => 0,
                                std::borrow::Cow::Owned(text) => text.capacity(),
                            })
                            .sum::<usize>()
                })
                .sum::<usize>();
        if bytes <= remaining {
            self.bytes += bytes;
            self.entries.insert(
                index,
                MarkdownProjection {
                    source: source.to_owned(),
                    rows: rows.clone(),
                    bytes,
                },
            );
        }
        rows
    }
}

impl std::fmt::Debug for TranscriptCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TranscriptCache")
            .field("key", &self.key)
            .field("lines", &self.lines.len())
            .finish()
    }
}

/// Everything the cached lines depend on besides the entries themselves,
/// which are tracked by the tab's `transcript_rev`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TranscriptKey {
    rev: u64,
    width: u16,
    theme: chaz_core::config::TuiTheme,
    debug_mode: bool,
    expand_all: bool,
    expand_thinking: bool,
}

impl TranscriptCache {
    /// Identity of the cached line buffer — test-only probe that proves an
    /// input-only frame reused the wrapped transcript instead of rebuilding.
    #[cfg(test)]
    pub(super) fn lines_ptr(&self) -> *const Line<'static> {
        self.lines.as_ptr()
    }
}

fn wrapped_height(line: &Line<'_>, width: u16) -> usize {
    Paragraph::new(line.clone())
        .wrap(Wrap { trim: false })
        .line_count(width)
        .max(1)
}

/// Make `tab`'s transcript cache current for this frame's settings.
fn refresh_transcript(
    tab: &mut super::Tab,
    agent_names: &HashSet<String>,
    debug_mode: bool,
    expand_all: bool,
    width: u16,
) {
    let key = TranscriptKey {
        rev: tab.live.transcript_rev,
        width,
        theme: theme::current(),
        debug_mode,
        expand_all,
        expand_thinking: tab.live.expand_thinking,
    };
    if tab.live.render.key == Some(key) {
        return;
    }
    // Markdown rows can be reused across transcript revisions, but their
    // layout and painted styles depend on the width and selected theme.
    let mut previous = std::mem::take(&mut tab.live.render.markdown).entries;
    if !tab
        .live
        .render
        .key
        .is_some_and(|old| old.width == width && old.theme == key.theme)
    {
        previous = HashMap::new();
    }
    let mut markdown = MarkdownCache::default();
    let mut message_offsets = HashMap::new();
    let (lines, clicks, sources) = build_transcript(
        tab,
        agent_names,
        debug_mode,
        expand_all,
        width,
        &mut message_offsets,
        |index, source| markdown.project(&mut previous, index, source, width),
    );
    let mut offsets = Vec::with_capacity(lines.len() + 1);
    let mut total = 0usize;
    offsets.push(0);
    for l in &lines {
        total += wrapped_height(l, width);
        offsets.push(total);
    }
    let mut copy_text = super::selection::CopyText::default();
    for (line, indent, text) in sources {
        copy_text.add_indented(line, offsets[line], &text, width, indent);
    }
    for line in message_offsets.values_mut() {
        *line = offsets[*line];
    }
    tab.live.render = TranscriptCache {
        key: Some(key),
        lines,
        clicks,
        offsets,
        message_offsets,
        copy_text,
        markdown,
    };
}

#[allow(clippy::type_complexity)]
fn build_transcript(
    tab: &super::Tab,
    agent_names: &HashSet<String>,
    debug_mode: bool,
    expand_all: bool,
    inner_width: u16,
    message_lines: &mut HashMap<String, usize>,
    mut markdown: impl FnMut(usize, &str) -> MarkdownRows,
) -> (
    Vec<Line<'static>>,
    Vec<(usize, ClickTarget)>,
    Vec<(usize, usize, String)>,
) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut sources = Vec::new();
    let mut pending_clicks: Vec<(usize, ClickTarget)> = Vec::new();

    for (entry_idx, entry) in tab.entries.iter().enumerate() {
        use super::tool_activity::ToolRow;
        let row = tab
            .live
            .entry_ids
            .get(entry_idx)
            .and_then(Option::as_ref)
            .and_then(|id| tab.live.tool_activity.rows.get(id));
        match row {
            Some(ToolRow::Call(index)) => {
                let (tool_lines, clicks, copy) =
                    tool_activity::render(tab, *index, debug_mode, expand_all, inner_width);
                let offset = lines.len();
                lines.extend(tool_lines);
                pending_clicks.extend(
                    clicks
                        .into_iter()
                        .map(|(line, target)| (line + offset, target)),
                );
                sources.extend(
                    copy.into_iter()
                        .map(|(line, indent, text)| (line + offset, indent, text)),
                );
                continue;
            }
            Some(ToolRow::Result) => continue,
            Some(ToolRow::ApprovalChannelUnavailable(index)) => {
                let name = &tab.live.tool_activity.items[*index].name;
                lines.push(Line::from(Span::styled(
                    content::safe_line(&format!("  ✗ {name}: no approval channel available")),
                    theme::error(),
                )));
                continue;
            }
            _ => {}
        }
        let debug_prefix = if debug_mode {
            let ts = if tab.live.branch.is_some() {
                "unknown".into()
            } else {
                entry.timestamp.format("%H:%M:%S").to_string()
            };
            let typ = format!("{:?}", entry.entry_type);
            format!("[{ts} {typ:<10}] ")
        } else {
            String::new()
        };
        let dim = theme::dim();

        match &entry.entry_type {
            EntryType::Message | EntryType::TurnContext => {
                let is_agent = agent_names.contains(&entry.sender);
                let is_system = entry.sender == "system";
                let sender_style = if is_system {
                    Style::default()
                        .fg(theme::palette().warn)
                        .add_modifier(Modifier::BOLD)
                } else if is_agent {
                    Style::default()
                        .fg(theme::palette().assistant_gutter)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                        .fg(theme::palette().user_gutter)
                        .add_modifier(Modifier::BOLD)
                };

                // Horizontal separator above each user turn so blocks of
                // tool work / agent replies group visually. Skip for the
                // very first entry — no preceding turn to separate from.
                if !is_agent && !is_system && !lines.is_empty() {
                    let rule = "─".repeat(inner_width.min(16) as usize);
                    lines.push(Line::styled(rule, theme::border()));
                }

                let source = entry
                    .routing
                    .as_ref()
                    .and_then(|r| r.source.as_ref())
                    .map(|r| format!(" [via {} {}]", r.transport, r.channel))
                    .unwrap_or_default();
                let provenance = match row {
                    Some(ToolRow::Prose { run, sequence }) => {
                        format!(" [R{} e{sequence}]", run + 1)
                    }
                    _ => String::new(),
                };
                let gutter = if is_agent {
                    "◆"
                } else if is_system {
                    "·"
                } else {
                    "›"
                };
                let label = content::safe_line(&format!(
                    "{gutter} {debug_prefix}{}{source}{provenance}:",
                    entry.sender
                ));

                if entry.entry_type == EntryType::Message
                    && let Some(summary) = entry
                        .metadata
                        .as_ref()
                        .and_then(|m| m.reasoning_summary.as_deref())
                        .filter(|text| !text.trim().is_empty())
                {
                    let id = tab.live.entry_ids.get(entry_idx).and_then(Option::as_ref);
                    let expanded = tab.live.expand_thinking
                        != id.is_some_and(|id| tab.live.expanded_thinking.contains(id));
                    let icon = if expanded { "▾" } else { "▸" };
                    if id.is_some() {
                        pending_clicks.push((lines.len(), ClickTarget::ToggleThinking(entry_idx)));
                    }
                    lines.push(Line::styled(format!("  {icon} Thinking summary"), dim));
                    if expanded {
                        for text in summary.lines() {
                            let safe = content::safe_line(text);
                            sources.push((lines.len(), 4, content::copy_line(text, &safe)));
                            lines.push(Line::styled(format!("    {safe}"), dim));
                        }
                    }
                }
                if entry.entry_type == EntryType::Message
                    && let Some(id) = tab.live.entry_ids.get(entry_idx).and_then(Option::as_ref)
                {
                    message_lines.insert(id.clone(), lines.len());
                }
                lines.push(Line::from(vec![Span::styled(label, sender_style)]));

                for (line, body) in markdown(entry_idx, &entry.content) {
                    sources.push((lines.len(), 2, body));
                    lines.push(line);
                }
                lines.push(Line::from(""));
            }
            EntryType::MatrixObserved | EntryType::MatrixSend | EntryType::BridgeEvent => {
                use chaz_core::session::BridgeEventRole;
                let Some(role) = entry.bridge_role() else {
                    continue;
                }; // future role is inert
                if matches!(
                    role,
                    BridgeEventRole::Receipt | BridgeEventRole::MatrixRenameProposal
                ) {
                    continue;
                }
                let (label, address) = if role == BridgeEventRole::Observation {
                    (
                        "observed, no wake",
                        entry.routing.as_ref().and_then(|r| r.source.as_ref()),
                    )
                } else {
                    let dest = entry.routing.as_ref().and_then(|r| r.destinations.first());
                    let id = dest.and_then(|d| d.message_id.as_deref());
                    let delivered = tab.entries.iter().any(|e| {
                        e.bridge_role() == Some(BridgeEventRole::Receipt)
                            && e.routing.as_ref().and_then(|r| r.reply_to.as_deref()) == id
                    });
                    (if delivered { "sent" } else { "pending" }, dest)
                };
                let transport = address.map(|a| a.transport.as_str()).unwrap_or("external");
                let channel = address
                    .map(|a| a.channel.as_str())
                    .unwrap_or("unknown channel");
                lines.push(Line::from(vec![Span::styled(
                    format!(
                        "{debug_prefix}{} [{transport} {label} in {channel}]:",
                        entry.sender
                    ),
                    dim,
                )]));
                if let Some(body) = entry.bridge_body() {
                    for content_line in body.lines() {
                        let safe = content::safe_line(content_line);
                        sources.push((lines.len(), 2, content::copy_line(content_line, &safe)));
                        lines.push(Line::from(format!("  {safe}")));
                    }
                }
                lines.push(Line::from(""));
            }
            EntryType::MatrixSent | EntryType::Unknown { .. } => {} // Inert audit records.
            // Directives, ToolCall, ToolResult are collapsible. Per-entry
            // override flips the session's default (`expand_all`).
            EntryType::Directive => {
                let expanded = expand_all != tab.expanded_entries.contains(&entry_idx);
                let icon = if expanded { "▾" } else { "▸" };
                let first = entry.content.lines().next().unwrap_or("");
                let head_label = format!("{} (directive)", entry.sender);
                let header_spans: Vec<Span> = if expanded {
                    vec![
                        Span::styled(format!("{debug_prefix}  "), dim),
                        Span::styled(icon, dim),
                        Span::styled(format!(" {head_label}"), dim),
                    ]
                } else {
                    let preview = ellipsize(&first.replace('\t', " "), 80);
                    vec![
                        Span::styled(format!("{debug_prefix}  "), dim),
                        Span::styled(icon, dim),
                        Span::styled(format!(" {head_label}: {preview}"), dim),
                    ]
                };
                lines.push(Line::from(header_spans));
                pending_clicks.push((lines.len() - 1, ClickTarget::ToggleEntryExpanded(entry_idx)));
                if expanded {
                    for l in display_lines(&entry.content, None) {
                        lines.push(Line::from(vec![Span::styled(format!("      {l}"), dim)]));
                    }
                }
            }
            EntryType::Ack => {
                lines.push(Line::from(vec![Span::styled(
                    format!("{debug_prefix}{} acknowledged turn", entry.sender),
                    dim,
                )]));
            }
            EntryType::ToolCall => {
                let (name, args) = summarize_tool_call(&entry.content);
                let name = content::safe_line(&format!("{name} [unpaired / identity unavailable]"));
                let tool_style = Style::default().fg(theme::palette().tool);
                let expanded = expand_all != tab.expanded_entries.contains(&entry_idx);
                let icon = if expanded { "▾" } else { "▸" };
                let header_spans: Vec<Span> = if expanded {
                    vec![
                        Span::styled(format!("{debug_prefix}  "), dim),
                        Span::styled(icon, dim),
                        Span::styled(" ", dim),
                        Span::styled(name, tool_style),
                    ]
                } else {
                    let preview = content::safe_line(&ellipsize(&args, 90));
                    vec![
                        Span::styled(format!("{debug_prefix}  "), dim),
                        Span::styled(icon, dim),
                        Span::styled(" ", dim),
                        Span::styled(name, tool_style),
                        Span::styled(format!(" {preview}"), dim),
                    ]
                };
                lines.push(Line::from(header_spans));
                pending_clicks.push((lines.len() - 1, ClickTarget::ToggleEntryExpanded(entry_idx)));
                if expanded {
                    tool_activity::payload(&mut lines, &mut sources, &entry.content, true);
                }
            }
            EntryType::ToolResult => {
                let (name, summary, is_error) = summarize_tool_result(&entry.content);
                let name = content::safe_line(&format!("{name} [unpaired / identity unavailable]"));
                let tool_style = Style::default().fg(theme::palette().tool);
                let expanded = expand_all != tab.expanded_entries.contains(&entry_idx);
                let icon = if is_error {
                    "✗"
                } else if expanded {
                    "▾"
                } else {
                    "▸"
                };
                let icon_style = if is_error { theme::error() } else { dim };
                let header_spans: Vec<Span> = if expanded {
                    vec![
                        Span::styled(format!("{debug_prefix}  "), dim),
                        Span::styled(icon, icon_style),
                        Span::styled(" ", dim),
                        Span::styled(name, tool_style),
                    ]
                } else {
                    let preview = ellipsize(&summary, 90);
                    vec![
                        Span::styled(format!("{debug_prefix}  "), dim),
                        Span::styled(icon, icon_style),
                        Span::styled(" ", dim),
                        Span::styled(name, tool_style),
                        Span::styled(format!(" {preview}"), dim),
                    ]
                };
                lines.push(Line::from(header_spans));
                pending_clicks.push((lines.len() - 1, ClickTarget::ToggleEntryExpanded(entry_idx)));
                if expanded {
                    // Without native identity the envelope is only a guess.
                    // Debug must retain the complete stored row for recovery.
                    let body = if debug_mode {
                        entry.content.as_str()
                    } else {
                        let body = entry
                            .content
                            .split_once(": ")
                            .map(|(_, b)| b)
                            .unwrap_or(&entry.content);
                        body.strip_prefix("ERROR: ").unwrap_or(body)
                    };
                    lines.push(Line::from(Span::styled(
                        "    Stored preview only; full evidence unavailable",
                        dim,
                    )));
                    tool_activity::payload(&mut lines, &mut sources, body, debug_mode);
                }
            }
            EntryType::Error => {
                let red = theme::error();
                for (i, l) in display_lines(&entry.content, None).into_iter().enumerate() {
                    let text = if i == 0 {
                        format!("{debug_prefix}  ERROR {}: {l}", entry.sender)
                    } else {
                        format!("    {l}")
                    };
                    lines.push(Line::from(vec![Span::styled(text, red)]));
                }
                lines.push(Line::from(""));
            }
            EntryType::Summary => {
                let quotation = tab.live.fork_origin.as_ref().is_some_and(|origin| {
                    tab.live.entry_ids.get(entry_idx).and_then(Option::as_ref) == Some(&origin.seed)
                });
                let kind = if quotation {
                    "inherited dialogue (quoted)"
                } else {
                    "context summary"
                };
                let label = format!("{debug_prefix}--- {kind} ---");
                lines.push(Line::from(vec![Span::styled(
                    label,
                    Style::default()
                        .fg(theme::palette().accent)
                        .add_modifier(Modifier::BOLD),
                )]));
                for content_line in entry.content.lines() {
                    lines.push(Line::from(vec![Span::styled(
                        format!("  {}", content::safe_line(content_line)),
                        theme::accent(),
                    )]));
                }
                lines.push(Line::from(""));
            }
            EntryType::ApprovalRequest => {
                let label = chaz_core::bridge::parse_approval_request(entry)
                    .map(|p| format!("🔒 approval requested: {}", p.tool_name))
                    .unwrap_or_else(|| "🔒 approval requested".to_string());
                lines.push(Line::from(vec![Span::styled(
                    format!("{debug_prefix}  {label}"),
                    dim,
                )]));
            }
            EntryType::Cancel => {
                lines.push(Line::from(vec![Span::styled(
                    format!("{debug_prefix}  ⏹ stop requested by {}", entry.sender),
                    dim,
                )]));
            }
            EntryType::ApprovalDecision => {
                let label = chaz_core::bridge::parse_approval_decision(entry)
                    .map(|p| format!("🔓 approval {}", p.decision))
                    .unwrap_or_else(|| "🔓 approval decision".to_string());
                lines.push(Line::from(vec![Span::styled(
                    format!("{debug_prefix}  {label}"),
                    dim,
                )]));
            }
        }
    }
    lines.extend(super::jobs::input_lines(tab, debug_mode));
    (lines, pending_clicks, sources)
}

/// Render the tab bar: one line across the top showing each tab's title,
/// active tab highlighted, with a clickable × close marker on each tab when
/// there's more than one tab. Also records click regions for tab-activate
/// and tab-close.
pub(super) fn turn_activity_line(active_turns: usize) -> Option<Line<'static>> {
    (active_turns > 0).then(|| {
        Line::from(Span::styled(
            "  thinking... Esc stop · Ctrl+C quit",
            theme::dim(),
        ))
    })
}

fn render_tab_bar(f: &mut ratatui::Frame, app: &mut App, area: Rect) {
    let n = app.tabs.len();
    // Every view is closable: closing the last one returns to the hub.
    let show_close = true;
    let bar_bg = theme::palette().surface; // status-bar dark
    let mut spans: Vec<Span> = Vec::new();
    let mut x = area.x;
    let row_y = area.y;
    for (i, tab) in app.tabs.iter().enumerate() {
        let is_active = i == app.active_tab;
        let title = tab.title();
        // Active tab: bright accent; inactive: dim. Single bar separator
        // between adjacent tabs instead of a bg switch.
        let title_label = format!(" {title} ");
        let close_label = if show_close { "× " } else { "" };
        let title_style = if is_active {
            Style::default()
                .fg(theme::palette().accent)
                .bg(bar_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            theme::dim().bg(bar_bg)
        };
        let close_style = if is_active {
            theme::error().bg(bar_bg)
        } else {
            theme::dim().bg(bar_bg)
        };
        spans.push(Span::styled(title_label.clone(), title_style));
        if show_close {
            spans.push(Span::styled(close_label.to_string(), close_style));
        }
        // Record hit regions.
        let title_w = title_label.chars().count() as u16;
        if x + title_w <= area.x + area.width {
            app.click_regions.push(ClickRegion {
                x,
                y: row_y,
                w: title_w,
                h: 1,
                target: ClickTarget::TabActivate(i),
            });
        }
        x = x.saturating_add(title_w);
        if show_close {
            let close_w = close_label.chars().count() as u16;
            if x + close_w <= area.x + area.width {
                app.click_regions.push(ClickRegion {
                    x,
                    y: row_y,
                    w: close_w,
                    h: 1,
                    target: ClickTarget::TabClose(i),
                });
            }
            x = x.saturating_add(close_w);
        }
        // Divider between adjacent tabs (skipped after the last).
        if i + 1 < n {
            spans.push(Span::styled("│", theme::dim().bg(bar_bg)));
            x = x.saturating_add(1);
        }
    }
    // The widest key hint that fits at the right side.
    let used = x.saturating_sub(area.x);
    let remaining = area.width.saturating_sub(used) as usize;
    if let Some(hint) = [
        " Ctrl+N new · Ctrl+T thinking · Ctrl+P palette · Ctrl+S settings · Ctrl+H/L tabs · Ctrl+W close",
        " Ctrl+N new · Ctrl+P palette · Ctrl+S settings · Ctrl+H/L tabs · Ctrl+W close",
        " Ctrl+P palette · Ctrl+S settings · Ctrl+H/L tabs · Ctrl+W close",
        " Ctrl+N new · Ctrl+P palette · Ctrl+S settings · Ctrl+W close",
        " Ctrl+P palette · Ctrl+S settings · Ctrl+W close",
        " Ctrl+N new · Ctrl+P palette",
        " Ctrl+P palette",
    ]
    .into_iter()
    .find(|hint| hint.chars().count() <= remaining)
    {
        let pad = remaining - hint.chars().count();
        spans.push(Span::styled(" ".repeat(pad), Style::default().bg(bar_bg)));
        spans.push(Span::styled(
            hint.to_string(),
            theme::dim().bg(bar_bg),
        ));
    }
    let line = Line::from(spans);
    let paragraph =
        Paragraph::new(vec![line]).style(Style::default().bg(bar_bg).fg(theme::palette().text));
    f.render_widget(paragraph, area);
}

/// Compact token count for the status bar: `942`, `12.3k`, `1.5M`.
fn human_tokens(n: u64) -> String {
    let (value, suffix) = if n < 1000 {
        return n.to_string();
    } else if n < 1_000_000 {
        (n as f64 / 1000.0, "k")
    } else {
        (n as f64 / 1_000_000.0, "M")
    };
    let value = format!("{value:.1}");
    format!("{}{suffix}", value.trim_end_matches(".0"))
}

/// "5m ago", "3h ago", "2d ago", "5w ago" — coarse age for the picker.
/// Returns `"—"` for legacy sessions that predate the catalog.
fn humanize_age(created_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    let Some(t) = created_at else {
        return "—".to_string();
    };
    let secs = (now - t).num_seconds().max(0);
    if secs < 60 {
        return format!("{secs}s ago");
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{mins}m ago");
    }
    let hours = mins / 60;
    if hours < 48 {
        return format!("{hours}h ago");
    }
    let days = hours / 24;
    if days < 14 {
        return format!("{days}d ago");
    }
    let weeks = days / 7;
    format!("{weeks}w ago")
}

pub(super) fn ui_picker(f: &mut ratatui::Frame, app: &mut App) {
    let chunks = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(f.area());

    let list_area = chunks[0];
    // Inner area inside the bordered block is 1 inset on each side.
    let inner_x = list_area.x + 1;
    let inner_y = list_area.y + 1;
    let inner_w = list_area.width.saturating_sub(2);
    let inner_h = list_area.height.saturating_sub(2);

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(""));
    // y offset inside inner area — starts at 1 because of the leading blank.
    let mut y_off: u16 = 1;

    // Virtual "New session" row — always pinned at the top and visually
    // distinct from real sessions. Display index 0; opens a new session.
    {
        let is_selected = app.picker_index == 0;
        let marker = if is_selected { "> " } else { "  " };
        let style = if is_selected {
            Style::default()
                .fg(theme::palette().selected_fg)
                .bg(theme::palette().accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(theme::palette().accent)
                .add_modifier(Modifier::BOLD)
        };
        if y_off < inner_h {
            let clipped_h = 2u16.min(inner_h - y_off);
            if clipped_h > 0 {
                app.click_regions.push(ClickRegion {
                    x: inner_x,
                    y: inner_y + y_off,
                    w: inner_w,
                    h: clipped_h,
                    target: ClickTarget::PickerNew,
                });
            }
        }
        lines.push(Line::from(vec![Span::styled(
            format!("{marker}+ New session"),
            style,
        )]));
        lines.push(Line::from(""));
        y_off = y_off.saturating_add(2);
    }

    // Session rows below the pinned row are windowed, so a cursor moving past
    // the fold scrolls the list instead of walking off the bottom edge — which
    // is exactly what happened when every row was built and the pane clipped
    // them. `y_off` is now the first line below the pinned row, which is
    // where the first windowed row draws.
    let rows_y0 = y_off;
    let row_h: u16 = 2;
    let window = ListWindow::uniform(
        app.session_list.len(),
        row_h as usize,
        app.picker_index.checked_sub(1),
        inner_h.saturating_sub(rows_y0) as usize,
        app.scroll.picker,
    );
    app.scroll.picker = window.offset;
    // Include a partially visible row, but never the window's forced row when
    // no session line fits below the pinned New session row.
    let visible_count = if inner_w == 0 {
        0
    } else {
        inner_h.saturating_sub(rows_y0).div_ceil(row_h) as usize
    };
    app.picker_visible_rows = window.first..window.end.min(window.first + visible_count);

    if app.session_list.is_empty() {
        // Empty, loading and failed are distinct: a failure never reads as
        // "no sessions". The list is this peer's local catalog.
        let message = if app.session_catalog_loading {
            "  Loading sessions…".to_string()
        } else if let Some(error) = &app.session_picker_error {
            format!("  Failed to load sessions: {error} — Ctrl+P retries.")
        } else if app.workers_filter.is_some() {
            "  No linked Workers recorded for this parent.".to_string()
        } else {
            "  No saved sessions yet — select \"New session\" above.".to_string()
        };
        lines.push(Line::from(vec![Span::styled(message, theme::dim())]));
    } else {
        let current_session_db_id = app.current().map(|tab| tab.session_db_id.clone());
        let now = Utc::now();
        for i in window.rows() {
            let info = &app.session_list[i];
            let is_selected = i + 1 == app.picker_index;
            let is_current = current_session_db_id.as_deref() == Some(info.session_db_id.as_str());

            let marker = if is_selected { "> " } else { "  " };
            let current_marker = if is_current { " *" } else { "" };
            let depth = app
                .worker_groups
                .depths
                .get(&info.session_db_id)
                .copied()
                .unwrap_or(0);
            let branch = if depth > 0 {
                format!("{}↳ ", "  ".repeat(depth.min(8) - 1))
            } else {
                String::new()
            };

            let agent_str = info.agent_name.as_deref().unwrap_or("default");
            let title = match &info.name {
                Some(n) => format!("\"{}\"", content::safe_line(n)),
                None => short_session_id(&info.session_db_id),
            };
            let bridge = info.bridge.as_str();
            let age = humanize_age(info.created_at, now);
            let closed_suffix = match info.status {
                chaz_core::session::SessionStatus::Closed => " (closed)",
                chaz_core::session::SessionStatus::Active => "",
            };

            // Name is available from the peer-local index. Agent metadata is
            // loaded only for rows visible in the picker viewport.
            let row_error = app.session_row_errors.contains_key(&info.session_db_id);
            let stale_suffix = if row_error { " ⚠ metadata stale" } else { "" };
            let header = if info.loaded {
                format!(
                    "{marker}{branch}{title}{current_marker} [{bridge}] {agent_str} • {age}{closed_suffix}{stale_suffix}"
                )
            } else {
                format!(
                    "{marker}{branch}{title}{current_marker} [{bridge}] … • {age}{closed_suffix}{stale_suffix}"
                )
            };

            let is_closed = matches!(info.status, chaz_core::session::SessionStatus::Closed);
            let style = if is_selected {
                Style::default()
                    .fg(theme::palette().text)
                    .add_modifier(Modifier::BOLD)
            } else if !info.loaded {
                // Dim until loaded so the eye skips over rows still filling in.
                theme::dim()
            } else if is_closed {
                theme::dim()
            } else if is_current {
                theme::accent()
            } else {
                Style::default().fg(theme::palette().user_gutter)
            };

            // Screen row of this row inside the pane, rebased on the window
            // so a scrolled list still hit-tests where it actually drew.
            let row_y = rows_y0 + (i - window.first) as u16 * row_h;
            if row_y < inner_h {
                let clipped_h = row_h.min(inner_h - row_y);
                if clipped_h > 0 {
                    app.click_regions.push(ClickRegion {
                        x: inner_x,
                        y: inner_y + row_y,
                        w: inner_w,
                        h: clipped_h,
                        target: ClickTarget::PickerSelect(i),
                    });
                }
            }

            lines.push(Line::from(vec![Span::styled(header, style)]));

            // The row's second line carries the browse-only description, if
            // any; it stays blank otherwise so row height is unchanged.
            let note = app.worker_groups.notes.get(&info.session_db_id);
            match note.or(info.description.as_ref()) {
                Some(description) => {
                    // Clip by terminal cells after the indent so wide text
                    // still ends in an ellipsis instead of being cut silently.
                    let description = content::safe_line(description);
                    let avail = (inner_w as usize).saturating_sub(4);
                    let shown = if description.width() > avail {
                        let mut cells = 0;
                        let mut clipped: String = description
                            .graphemes(true)
                            .take_while(|g| {
                                cells += g.width();
                                cells < avail
                            })
                            .collect();
                        clipped.push('…');
                        clipped
                    } else {
                        description
                    };
                    lines.push(Line::from(vec![Span::styled(
                        format!("    {shown}"),
                        theme::dim(),
                    )]));
                }
                None => lines.push(Line::from("")),
            }
        }
    }

    let list = Paragraph::new(lines).block(
        Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::border())
            .title(Span::styled(
                format!(
                    " {}{} ",
                    if app.workers_filter.is_some() {
                        "Workers (parent-filtered)"
                    } else {
                        "Sessions"
                    },
                    scroll_indicator(window.first, window.end, app.session_list.len())
                ),
                theme::accent(),
            )),
    );
    f.render_widget(list, chunks[0]);

    // Footer: a one-shot notice (failed open/create), else the keys the hub
    // actually owns. Esc leads back only when a conversation is open.
    let bar = Style::default()
        .bg(theme::palette().surface)
        .fg(theme::palette().text);
    let operation = app.operations.indicator();
    let metadata_error = app
        .session_row_errors
        .values()
        .next()
        .map(|e| format!("Metadata refresh failed: {e}; cached rows retained"));
    let catalog_error = (!app.session_list.is_empty())
        .then(|| {
            app.session_picker_error
                .as_ref()
                .map(|e| format!("Catalog refresh failed: {e}; cached rows retained"))
        })
        .flatten();
    let footer = if let Some(notice) = app
        .operations
        .notice
        .as_ref()
        .or(app.hub_notice.as_ref())
        .or(catalog_error.as_ref())
        .or(metadata_error.as_ref())
    {
        Paragraph::new(format!(" {notice}")).style(bar.fg(theme::palette().error))
    } else {
        let back = if app.tabs.is_empty() {
            ""
        } else {
            " · Esc back"
        };
        let inspect = if app.session_list.is_empty() {
            ""
        } else {
            " · i inspect"
        };
        let width = (chunks[1].width as usize).saturating_sub(operation.chars().count());
        let hint = [
            format!(
                " ↑↓ select · Enter open{inspect} · n new · r rename · s peer settings{back} · Ctrl+K palette · Ctrl+C quit"
            ),
            format!(" ↑↓ · Enter open{inspect} · n new · r rename · s peer settings{back} · Ctrl+C quit"),
            format!(" ↑↓ · Enter open{inspect} · n new · r rename · s settings{back}"),
            format!(" Enter open{inspect} · n new · s settings{back}"),
            format!(" Enter open{inspect} · n new{back}"),
        ]
        .into_iter()
        .find(|hint| hint.chars().count() <= width)
        .unwrap_or_else(|| format!(" n new{inspect}{back}"));
        Paragraph::new(format!("{hint}{operation}")).style(bar)
    };
    f.render_widget(footer, chunks[1]);
}

/// Format a price (input $/Mtok) for the picker. `—` when missing so all
/// rows align even if pricing isn't populated.
fn format_price(price: Option<f64>) -> String {
    match price {
        Some(p) if p < 1.0 => format!("${p:.2}"),
        Some(p) => format!("${p:.1}"),
        None => "—".to_string(),
    }
}

/// Fixed column widths for the picker price/caps columns. ID is dynamic.
const COL_W_PRICE: usize = 8;
const COL_W_CAPS: usize = 6;

fn ui_model_picker(f: &mut ratatui::Frame, app: &mut App) {
    // search bar | list | help. The picker mounts pre-scoped from its
    // caller (Models settings row) so there's no in-picker scope
    // switching — the scope shows in the list block's title instead.
    let chunks = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .split(f.area());

    render_model_search_bar(f, chunks[0], app);
    render_model_list_block(f, chunks[1], app);
    render_model_help_bar(f, chunks[2], app);
}

fn render_model_search_bar(f: &mut ratatui::Frame, area: ratatui::layout::Rect, app: &App) {
    let total = app.model_list.len();
    let shown = app.model_picker_filtered.len();
    let counter = if app.model_search.is_empty() {
        format!("{total} models")
    } else {
        format!("{shown}/{total}")
    };
    let title = format!(" Search models ({counter}) ");
    let bar = Paragraph::new(Line::from(vec![
        Span::styled("  > ", theme::dim()),
        Span::styled(
            app.model_search.clone(),
            Style::default()
                .fg(theme::palette().user_gutter)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "▎",
            Style::default()
                .fg(theme::palette().accent)
                .add_modifier(Modifier::SLOW_BLINK),
        ),
    ]))
    .block(
        Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::border())
            .title(Span::styled(title, theme::accent())),
    );
    f.render_widget(bar, area);
}

fn render_model_list_block(f: &mut ratatui::Frame, area: ratatui::layout::Rect, app: &mut App) {
    let inner_x = area.x + 1;
    let inner_y = area.y + 1;
    let inner_w = area.width.saturating_sub(2);
    let inner_h = area.height.saturating_sub(2);

    let mut lines: Vec<Line> = Vec::new();

    // Errors and empty-state shortcuts.
    if let Some(err) = app.model_picker_error.as_ref() {
        lines.push(Line::from(vec![Span::styled(
            format!("  Catalog fetch failed: {err}"),
            Style::default().fg(theme::palette().error),
        )]));
        lines.push(Line::from(vec![Span::styled(
            "  Press Ctrl+R to retry.",
            theme::dim(),
        )]));
    }

    if app.model_picker_filtered.is_empty() {
        let msg = if app.model_picker_loading && app.model_list.is_empty() {
            "  Loading OpenRouter catalog…"
        } else if app.model_list.is_empty() {
            "  No models known — populate `models:` under a backend or press Ctrl+R."
        } else {
            "  No models match the search."
        };
        lines.push(Line::from(vec![Span::styled(msg, theme::dim())]));
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::border())
            .title(Span::styled(" Select model ", theme::accent()));
        f.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .block(block),
            area,
        );
        return;
    }

    // Dynamic id-column width: longest id among visible rows, capped so a
    // pathological 80-char id doesn't push the price columns off-screen.
    let id_w = app
        .model_picker_filtered
        .iter()
        .filter_map(|&i| app.model_list.get(i))
        .map(|m| m.id.chars().count())
        .max()
        .unwrap_or(24)
        .clamp(24, 56);

    // Column header — dim, single line at the top of the interior.
    lines.push(model_picker_header_line(id_w));

    // Adjust scroll so the selected row is visible. `inner_h` includes
    // the header line we just pushed; rows get `inner_h - 1`.
    let visible_rows = inner_h.saturating_sub(1).max(1) as usize;
    let sel = app.model_picker_index;
    let mut scroll = app.model_picker_scroll as usize;
    if let Some(sel) = sel {
        if sel < scroll {
            scroll = sel;
        } else if sel >= scroll + visible_rows {
            scroll = sel + 1 - visible_rows;
        }
    }
    let max_scroll = app.model_picker_filtered.len().saturating_sub(visible_rows);
    scroll = scroll.min(max_scroll);
    app.model_picker_scroll = scroll as u16;

    // Highlight whichever model is pinned in the active scope. Falls
    // back to the tab's resolved effective model so the picker still
    // surfaces something useful when the Session scope has no pin.
    let current = app
        .active_scope_pin()
        .map(str::to_string)
        .or_else(|| app.current().map(|tab| tab.effective_model.clone()))
        .unwrap_or_default();
    let end = (scroll + visible_rows).min(app.model_picker_filtered.len());
    // Header occupies y_off=1 (after the top border at 0); rows start at 2.
    let mut y_off: u16 = 2;
    for filtered_i in scroll..end {
        let model_idx = app.model_picker_filtered[filtered_i];
        let Some(info) = app.model_list.get(model_idx) else {
            continue;
        };
        let is_selected = Some(filtered_i) == sel;
        let is_current = info.id == current;

        let marker = if is_selected { "▸ " } else { "  " };
        let current_suffix = if is_current { "  (current)" } else { "" };
        let id_disp = if info.id.chars().count() > id_w {
            let truncated: String = info.id.chars().take(id_w.saturating_sub(1)).collect();
            format!("{truncated}…")
        } else {
            info.id.clone()
        };
        let caps = super::model_caps_badge(info);
        let row = format!(
            "{marker}{id:<id_w$}  {pin:>pw$}  {pout:>pw$}  {pcache:>pw$}  {caps:<cw$}{current_suffix}",
            id = id_disp,
            id_w = id_w,
            pin = format_price(info.price_input),
            pout = format_price(info.price_output),
            pcache = format_price(info.price_cache_read),
            pw = COL_W_PRICE,
            caps = caps,
            cw = COL_W_CAPS,
        );

        let style = if is_selected {
            Style::default()
                .fg(theme::palette().selected_fg)
                .bg(theme::palette().accent)
                .add_modifier(Modifier::BOLD)
        } else if is_current {
            theme::accent()
        } else {
            Style::default().fg(theme::palette().user_gutter)
        };

        // Register click region against the row's screen y. `filtered_i`
        // is what the click handler expects (it indexes into
        // `model_picker_filtered`, not `model_list`).
        if y_off < inner_h {
            app.click_regions.push(ClickRegion {
                x: inner_x,
                y: inner_y + y_off,
                w: inner_w,
                h: 1,
                target: ClickTarget::ModelPickerSelect(
                    filtered_i,
                    app.model_picker_catalog_revision,
                ),
            });
        }
        lines.push(Line::from(vec![Span::styled(row, style)]));
        y_off = y_off.saturating_add(1);
    }

    // Scroll indicators in the title so the user knows there's more.
    // Scope label is part of the title so the user always sees which
    // scope they're editing — no separate strip needed.
    let scroll_hint = scroll_indicator(scroll, end, app.model_picker_filtered.len());
    let scope_label = app.model_picker_scope.label();
    let title_text = format!(" Pick model — {scope_label}{scroll_hint} ");

    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::border())
        .title(Span::styled(title_text, theme::accent()));
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block),
        area,
    );
}

fn render_model_help_bar(f: &mut ratatui::Frame, area: ratatui::layout::Rect, app: &App) {
    let help_text = if app.model_picker_loading {
        " type to filter | ↑↓ PgUp/Dn Home/End | Enter select | Esc cancel | fetching catalog…"
            .to_string()
    } else {
        " type to filter | ↑↓ PgUp/Dn Home/End | Enter select | Ctrl+R refresh | Ctrl+U clear | Esc cancel"
            .to_string()
    };
    widgets::status_strip(f, area, &help_text);
}

fn model_picker_header_line(id_w: usize) -> Line<'static> {
    // Match the spacing in the row format string so columns line up.
    let header = format!(
        "  {id:<id_w$}  {pin:>pw$}  {pout:>pw$}  {pcache:>pw$}  {caps:<cw$}",
        id = "MODEL",
        id_w = id_w,
        pin = "IN",
        pout = "OUT",
        pcache = "CACHE",
        pw = COL_W_PRICE,
        caps = "CAPS",
        cw = COL_W_CAPS,
    );
    Line::from(vec![Span::styled(
        header,
        theme::dim().add_modifier(Modifier::BOLD),
    )])
}

fn scroll_indicator(scroll: usize, end: usize, total: usize) -> String {
    if total == 0 {
        return String::new();
    }
    let above = scroll > 0;
    let below = end < total;
    match (above, below) {
        (false, false) => String::new(),
        (true, false) => " ▲".to_string(),
        (false, true) => " ▼".to_string(),
        (true, true) => " ▲▼".to_string(),
    }
}

#[cfg(test)]
mod chat_frame_tests {
    //! Frame-level checks on the composer: the growth cap, the scroll offset
    //! that keeps the cursor visible, and the cursor's terminal coordinates.
    //! `composer::layout` is tested in isolation next door; these cover the
    //! arithmetic in `ui_chat` that turns that layout into a drawn frame.

    use super::super::{App, Tab};
    use eidetica::backend::database::InMemory;
    use eidetica::{Instance, NewAccount};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::collections::HashSet;

    async fn test_app(input: &str, cursor: usize) -> App {
        let (_instance, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("composer-frame", "test-password"),
        )
        .await
        .unwrap();
        let key = user.get_default_key().unwrap();
        let db = user
            .create_database(eidetica::crdt::Doc::new(), &key)
            .await
            .unwrap();
        let tab = Tab {
            job: None,
            session_db_id: db.root_id().to_string(),
            session_db: db,
            entries: Vec::new(),
            scroll_offset: 0,
            pending_approval: None,
            active_turns: 0,
            current_agent: "chaz".into(),
            model_pin: None,
            session_name: None,
            effective_model: String::new(),
            roster: Vec::new(),
            context_budget: 0,
            expanded_entries: HashSet::new(),
            expand_all: false,
            live: Default::default(),
        };
        let mut app = App::new(HashSet::new(), tab);
        app.input = input.to_string();
        app.cursor = cursor;
        app
    }

    /// Draw one chat frame and return (rows, cursor position).
    fn draw(app: &mut App, width: u16, height: u16) -> (Vec<String>, (u16, u16)) {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|f| super::ui_chat(f, app, &[]))
            .expect("draw");
        let cursor = terminal.get_cursor_position().unwrap();
        let buffer = terminal.backend().buffer().clone();
        let rows = (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect();
        (rows, (cursor.x, cursor.y))
    }

    #[tokio::test]
    async fn job_observer_banner_and_receipts_are_readable_without_diagnostics() {
        use super::super::jobs::JobTab;
        use chaz_core::session::{
            jobs::JobState,
            steering::{JobInput, JobInputRequest, JobInputState},
        };
        let mut app = test_app("", 0).await;
        let (_instance, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("observer-frame", "test-password"),
        )
        .await
        .unwrap();
        let key = user.get_default_key().unwrap();
        let db = user
            .create_database(eidetica::crdt::Doc::new(), &key)
            .await
            .unwrap();
        app.active_mut().session_db_id = db.root_id().to_string();
        app.active_mut().session_db = db.clone();
        let _callback = db.on_write(|_, _| async { Ok(()) }).await.unwrap();
        app.active_mut().job = Some(JobTab {
            state: Some(JobState::StartedUnknown {
                attempt_id: "diagnostic-attempt".into(),
                activity_recent: true,
            }),
            details: false,
        });
        app.active_mut().live.inputs = vec![JobInput {
            request: JobInputRequest {
                id: "diagnostic-request".into(),
                attempt_id: "diagnostic-attempt".into(),
                text: "Use the smaller example".into(),
            },
            state: JobInputState::Dispatching { model_sequence: 1 },
            incorporated: false,
        }];
        app.active_mut().active_turns = 1;
        for (w, h) in [(80, 24), (120, 35), (180, 45)] {
            let text = draw(&mut app, w, h).0.join("\n");
            for expected in [
                "Job observer · Started · recent activity",
                "Write-capable",
                "not proven live",
                "dispatch recorded for call 1",
                "inclusion unconfirmed",
                "Use the smaller example",
                "F2 details",
            ] {
                assert!(text.contains(expected), "{text}");
            }
            for hidden in ["Some(", "StartedUnknown", "diagnostic-", "thinking..."] {
                assert!(!text.contains(hidden), "{text}");
            }
        }
        // Same-width local toggles must invalidate cached details even offline.
        draw(&mut app, 120, 35);
        super::super::jobs::toggle_tab_details(app.active_mut());
        let text = draw(&mut app, 120, 35).0.join("\n");
        assert!(text.contains("Request: diagnostic-request"), "{text}");
        assert!(text.contains("Attempt: diagnostic-attempt"), "{text}");
        super::super::jobs::toggle_tab_details(app.active_mut());
        app.active_mut().job.as_mut().unwrap().state = Some(JobState::Succeeded {
            text: Some("Smaller example result".into()),
        });
        let text = draw(&mut app, 80, 24).0.join("\n");
        assert!(text.contains("Job observer · Completed"));
        assert!(text.contains("Finished job · view-only"));
        assert!(!text.contains("thinking..."));
        app.active_mut().job.as_mut().unwrap().state = None;
        app.active_mut().live.input_feedback =
            "unavailable: native diagnostic-attempt query failed".into();
        let text = draw(&mut app, 80, 24).0.join("\n");
        assert!(text.contains("Unavailable · retained evidence is stale"));
        assert!(!text.contains("native diagnostic-attempt"));
    }

    #[tokio::test]
    async fn toolbar_context_uses_resolved_agent_call_and_current_model_budget() {
        use chaz_core::runtime::{ResponseMetadata, TokenUsage};
        use chaz_core::session::{EntryType, SessionEntry};
        let mut app = test_app("", 0).await;
        let tab = app.active_mut();
        tab.effective_model = "large-model".into();
        tab.context_budget = 1_050_000;
        let entry = SessionEntry {
            sender: "chaz".into(),
            content: "fixture reply".into(),
            timestamp: chrono::Utc::now(),
            entry_type: EntryType::Message,
            metadata: Some(ResponseMetadata {
                model: "large-model".into(),
                provider: None,
                response_id: None,
                usage: TokenUsage {
                    prompt_tokens: 9_999_999,
                    ..Default::default()
                },
                turn_attempt_id: None,
                context_tokens: Some(12_345),
                reasoning_summary: None,
                extra: Default::default(),
            }),
            routing: None,
        };
        tab.entries.push(entry.clone());
        let mut other = entry.clone();
        other.sender = "guest".into();
        other.metadata.as_mut().unwrap().context_tokens = Some(900_000);
        tab.entries.push(other);
        let screen = draw(&mut app, 100, 16).0.join("\n");
        assert!(screen.contains("ctx 12.3k/1.1M (1.2%) tok"), "{screen}");

        app.active_mut().entries[0]
            .metadata
            .as_mut()
            .unwrap()
            .context_tokens = Some(57_000);
        app.active_mut().context_budget = 1_000_000;
        let screen = draw(&mut app, 100, 16).0.join("\n");
        assert!(screen.contains("ctx 57k/1M (5.7%) tok"), "{screen}");

        // New model, same session: don't pair its budget with an old count.
        app.active_mut().effective_model = "small-model".into();
        app.active_mut().context_budget = 32_000;
        let screen = draw(&mut app, 80, 16).0.join("\n");
        assert!(screen.contains("ctx unknown/32k tok"), "{screen}");
        // A new response restores usage; a cap changes only the denominator.
        let mut latest = entry;
        latest.metadata.as_mut().unwrap().model = "small-model".into();
        latest.metadata.as_mut().unwrap().context_tokens = Some(20_001);
        app.active_mut().entries.push(latest);
        app.active_mut().context_budget = 16_000;
        let screen = draw(&mut app, 80, 16).0.join("\n");
        assert!(
            screen.contains("━━━━━━━━ ctx 20k/16k (125.0%) tok"),
            "{screen}"
        );
        let narrow = draw(&mut app, 26, 12).0.join("\n");
        assert!(narrow.contains("ctx 20k/16k (125.0%) tok"), "{narrow}");
        assert!(!narrow.contains("━━━━━━━━"), "{narrow}");
        // A known count without a budget cannot produce a percentage.
        app.active_mut().context_budget = 0;
        let screen = draw(&mut app, 80, 16).0.join("\n");
        assert!(screen.contains("ctx 20k/unknown tok"), "{screen}");
        app.active_mut().context_budget = 16_000;
        // Missing/zero usage on the latest message must not resurrect older data.
        app.active_mut()
            .entries
            .last_mut()
            .unwrap()
            .metadata
            .as_mut()
            .unwrap()
            .context_tokens = Some(0);
        let screen = draw(&mut app, 80, 16).0.join("\n");
        assert!(screen.contains("ctx unknown/16k tok"), "{screen}");
        app.active_mut().entries.last_mut().unwrap().metadata = None;
        app.active_mut().context_budget = 0;
        let screen = draw(&mut app, 80, 16).0.join("\n");
        assert!(screen.contains("ctx unknown/unknown tok"), "{screen}");
        app.active_mut().entries.clear();
        app.active_mut().context_budget = 1_050_000;
        let screen = draw(&mut app, 80, 16).0.join("\n");
        assert!(screen.contains("ctx unknown/1.1M tok"), "{screen}");
    }

    #[tokio::test]
    async fn toolbar_context_remains_visible_with_long_session_names() {
        let mut app = test_app("", 0).await;
        app.active_mut().context_budget = 1_050_000;
        for name in ["long session name ".repeat(8), "界e\u{301}".repeat(40)] {
            app.active_mut().session_name = Some(name);
            let screen = draw(&mut app, 80, 16).0.join("\n");
            assert!(screen.contains("ctx unknown/1.1M tok"), "{screen}");
        }
    }

    #[tokio::test]
    async fn picker_scroll_keeps_selected_row_visible_and_rebases_click_targets() {
        use super::super::{ClickTarget, TuiMode};
        use chaz_core::commands::SessionInfo;
        use chaz_core::session::{BridgeKind, SessionIndex, SessionStatus};
        let mut app = test_app("", 0).await;
        app.mode = TuiMode::SessionPicker;
        app.session_list = (0..30)
            .map(|i| {
                SessionInfo::placeholder(&SessionIndex {
                    session_db_id: format!("session-{i}"),
                    source: None,
                    bridge: BridgeKind::Tui,
                    created_at: None,
                    status: SessionStatus::Active,
                    name: Some(format!("item-{i}-a-very-long-session-name")),
                })
            })
            .collect();
        app.picker_index = 25;
        let mut terminal = Terminal::new(TestBackend::new(32, 12)).unwrap();
        terminal.draw(|f| super::ui_picker(f, &mut app)).unwrap();
        let screen = (0..12)
            .map(|y| {
                (0..32)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(screen.iter().any(|r| r.contains("item-24")), "{screen:?}");
        assert!(screen.iter().any(|r| r.contains("New session")));
        let selected = app
            .click_regions
            .iter()
            .find(|r| matches!(r.target, ClickTarget::PickerSelect(24)))
            .unwrap();
        assert!(screen[selected.y as usize].contains("item-24"));
        assert!(app.click_regions.iter().all(|r| r.y + r.h <= 11));
        for hit in &app.click_regions {
            if let ClickTarget::PickerSelect(i) = hit.target {
                assert!(
                    screen[hit.y as usize].contains(&format!("item-{i}")),
                    "{screen:?}"
                );
            }
        }
        let hit = *app
            .click_regions
            .iter()
            .find(|r| matches!(r.target, ClickTarget::PickerSelect(i) if i != 24))
            .unwrap();
        let ClickTarget::PickerSelect(clicked) = hit.target else {
            unreachable!()
        };
        super::super::input::handle_mouse(
            &mut app,
            crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: hit.x,
                row: hit.y,
                modifiers: crossterm::event::KeyModifiers::NONE,
            },
        );
        assert_eq!(app.picker_index, clicked + 1);
        let new = *app
            .click_regions
            .iter()
            .find(|r| matches!(r.target, ClickTarget::PickerNew))
            .unwrap();
        super::super::input::handle_mouse(
            &mut app,
            crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: new.x,
                row: new.y,
                modifiers: crossterm::event::KeyModifiers::NONE,
            },
        );
        assert_eq!(app.picker_index, 0);
        terminal
            .draw(|f| {
                app.click_regions.clear();
                super::ui_picker(f, &mut app)
            })
            .unwrap();
        assert!(
            app.scroll.picker > 0,
            "pinned row should not reset session viewport"
        );
        app.picker_index = 30;
        let mut narrow = Terminal::new(TestBackend::new(12, 8)).unwrap();
        app.click_regions.clear();
        narrow.draw(|f| super::ui_picker(f, &mut app)).unwrap();
        assert!(
            app.click_regions
                .iter()
                .all(|r| r.y + r.h <= 7 && r.x + r.w <= 12)
        );
        assert!(
            app.click_regions
                .iter()
                .any(|r| matches!(r.target, ClickTarget::PickerSelect(29)))
        );
    }

    #[tokio::test]
    async fn picker_wheel_moves_selection_without_scrolling_chat() {
        use super::super::{TuiMode, input};
        use crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};
        let mut app = test_app("", 0).await;
        app.mode = TuiMode::SessionPicker;
        app.session_list = (0..10)
            .map(|i| {
                chaz_core::commands::SessionInfo::placeholder(&chaz_core::session::SessionIndex {
                    session_db_id: format!("s-{i}"),
                    source: None,
                    bridge: chaz_core::session::BridgeKind::Tui,
                    created_at: None,
                    status: chaz_core::session::SessionStatus::Active,
                    name: None,
                })
            })
            .collect();
        input::handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 2,
                row: 4,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert_eq!(app.picker_index, 3);
        assert_eq!(app.active().scroll_offset, 0);
    }

    #[tokio::test]
    async fn settings_models_frame_windows_rows_and_clicks_at_narrow_size() {
        use super::super::{ClickTarget, SessionMetaSnapshot};
        use chaz_core::backends::BackendManager;
        use chaz_core::security::SecretStore;
        use chaz_core::session::AgentRef;
        use std::collections::HashMap;
        let mut app = test_app("", 0).await;
        let secrets = SecretStore::new(app.active().session_db.clone()).await;
        let backend = BackendManager::new(&None, secrets);
        app.session_settings_snapshot = Some(SessionMetaSnapshot {
            session_db_id: "test".into(),
            model_pin: None,
            agent_models: HashMap::new(),
            agents: (0..25)
                .map(|i| AgentRef {
                    db_id: format!("db-{i}"),
                    display_name: format!("agent-{i}"),
                    home_pubkey: None,
                })
                .collect(),
            host_agent_db_id: None,
            created_at: None,
            entry_count: 0,
        });
        app.session_models_cursor = 24;
        let mut terminal = Terminal::new(TestBackend::new(28, 10)).unwrap();
        terminal
            .draw(|f| super::settings::render_session_models(f, f.area(), &mut app, &backend))
            .unwrap();
        let rows = (0..10)
            .map(|y| {
                (0..28)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        let selected = app
            .click_regions
            .iter()
            .find(|r| matches!(r.target, ClickTarget::SettingsDetailRow(24)))
            .unwrap();
        assert!(rows[selected.y as usize].contains("agent-23"), "{rows:?}");
        assert!(!rows.iter().any(|r| r.contains("agent-0")));
        assert!(app.click_regions.iter().all(|r| r.y + r.h <= 10));
    }

    #[test]
    fn variable_height_window_keeps_cursor_visible() {
        let heights = [1, 6, 1, 1, 1, 1];
        let window = super::ListWindow::new(&heights, Some(5), 3, 0);
        assert!(window.rows().contains(&5));
        assert!(window.first > 1);
    }

    /// Composer rows for a frame: the bordered box occupies the bottom rows, so
    /// read them back off the tail of the buffer.
    fn composer_rows(rows: &[String], box_height: usize) -> Vec<String> {
        rows[rows.len() - box_height..].to_vec()
    }

    #[tokio::test]
    async fn long_draft_wraps_and_grows_instead_of_running_off_the_edge() {
        // 18 cells of draft in a 12-wide terminal: 10 usable columns inside the
        // border, so two full rows plus a partial third.
        let draft = "a".repeat(18);
        let mut app = test_app(&draft, draft.len()).await;
        let (rows, cursor) = draw(&mut app, 12, 14);
        // Two wrapped rows plus the top and bottom border: the box grew from 3.
        let box_rows = composer_rows(&rows, 4);
        assert_eq!(box_rows[1], "│aaaaaaaaaa│");
        assert_eq!(box_rows[2], "│aaaaaaaa  │");
        // Cursor sits just past the last grapheme on the second wrapped row,
        // inside the border — not off the right edge.
        assert_eq!(cursor, (9, 12));
    }

    #[tokio::test]
    async fn wide_graphemes_place_the_cursor_by_display_cell() {
        // Byte-indexed cursor math would put this at x=7 (6 bytes + border);
        // three double-width cells are 6 display cells, so x=7 by cells too —
        // use a draft where the two disagree: 3 chars, 6 bytes, 6 cells.
        let draft = "界界界";
        let mut app = test_app(draft, draft.len()).await;
        let (_rows, cursor) = draw(&mut app, 20, 14);
        assert_eq!(draft.len(), 9, "3-byte chars: byte math would give x=10");
        assert_eq!(cursor, (7, 12));
    }

    #[tokio::test]
    async fn tall_draft_is_capped_and_scrolls_to_keep_the_cursor_visible() {
        // 40 rows of wrapped draft in a 10-row terminal cannot all be drawn.
        let draft = "b".repeat(200);
        let mut app = test_app(&draft, draft.len()).await;
        let (rows, cursor) = draw(&mut app, 12, 10);
        // The composer is capped rather than swallowing the frame: the tab bar,
        // the transcript region and the status line all still get a row, and the
        // box starts below them.
        assert!(
            rows[3].starts_with("╭ > "),
            "composer top row {:?}",
            rows[3]
        );
        assert!(
            rows[9].starts_with('╰'),
            "composer bottom row {:?}",
            rows[9]
        );
        // The draft is 20 wrapped rows; only the tail around the cursor is
        // drawn, and the cursor lands on the last row inside the box.
        assert_eq!(cursor, (1, 8));
        assert_eq!(rows[7], "│bbbbbbbbbb│");
    }

    #[tokio::test]
    async fn empty_draft_keeps_the_three_row_box_and_home_cursor() {
        let mut app = test_app("", 0).await;
        let (rows, cursor) = draw(&mut app, 20, 14);
        let box_rows = composer_rows(&rows, 3);
        assert!(box_rows[0].starts_with('╭'), "top border {:?}", box_rows[0]);
        assert!(
            box_rows[2].starts_with('╰'),
            "bottom border {:?}",
            box_rows[2]
        );
        assert_eq!(cursor, (1, 12));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn thinking_indicator_is_drawn_only_for_a_live_claim() {
        use ratatui::{Terminal, backend::TestBackend, widgets::Paragraph};
        let mut terminal = Terminal::new(TestBackend::new(40, 1)).unwrap();
        assert!(super::turn_activity_line(0).is_none());
        terminal
            .draw(|frame| {
                frame.render_widget(
                    Paragraph::new(super::turn_activity_line(1).unwrap()),
                    frame.area(),
                );
            })
            .unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(
            rendered.contains("thinking...")
                && rendered.contains("Esc stop")
                && rendered.contains("Ctrl+C quit"),
            "actual TUI buffer: {rendered}"
        );
    }
    use super::*;

    #[test]
    fn display_lines_splits_on_newlines() {
        let out = display_lines("one\ntwo\nthree", None);
        assert_eq!(out, vec!["one", "two", "three"]);
    }

    #[test]
    fn human_tokens_scales() {
        assert_eq!(human_tokens(0), "0");
        assert_eq!(human_tokens(942), "942");
        assert_eq!(human_tokens(1_000), "1k");
        assert_eq!(human_tokens(12_345), "12.3k");
        assert_eq!(human_tokens(57_000), "57k");
        assert_eq!(human_tokens(1_000_000), "1M");
        assert_eq!(human_tokens(1_500_000), "1.5M");
    }

    #[test]
    fn display_lines_empty_content_yields_single_blank() {
        // Rendering sites rely on at least one line so the first-line prefix
        // (e.g. "  < ") always shows, even for empty tool output.
        assert_eq!(display_lines("", None), vec![String::new()]);
    }

    #[test]
    fn display_lines_preserves_trailing_empty_line() {
        // split('\n') on "a\n" yields ["a", ""]; lines() would drop the
        // trailing empty. Keep split semantics so the blank shows.
        assert_eq!(display_lines("a\n", None), vec!["a", ""]);
    }

    #[test]
    fn display_lines_truncates_before_splitting() {
        let out = display_lines("aaaa\nbbbb\ncccc", Some(5));
        assert_eq!(out, vec!["aaaa".to_string(), "…".to_string()]);
    }

    #[test]
    fn model_slug_strips_provider_prefix() {
        assert_eq!(model_slug("anthropic/claude-opus-4-7"), "claude-opus-4-7");
        assert_eq!(model_slug("openai/gpt-5-mini"), "gpt-5-mini");
    }

    #[test]
    fn model_slug_passes_through_bare_id() {
        assert_eq!(model_slug("gpt-5-mini"), "gpt-5-mini");
        assert_eq!(model_slug(""), "");
    }

    #[test]
    fn model_slug_uses_last_segment_for_nested_ids() {
        // OpenRouter free tier appends `:free` etc.; we want the leaf.
        assert_eq!(
            model_slug("provider/family/qwen-2.5-coder:free"),
            "qwen-2.5-coder:free"
        );
    }

    #[test]
    fn format_price_renders_dash_for_missing() {
        assert_eq!(format_price(None), "—");
    }

    #[test]
    fn format_price_uses_two_decimals_for_cents() {
        // Sub-dollar prices keep two decimals so $0.04 ≠ $0.15.
        assert_eq!(format_price(Some(0.04)), "$0.04");
        assert_eq!(format_price(Some(0.15)), "$0.15");
        assert_eq!(format_price(Some(0.80)), "$0.80");
    }

    #[test]
    fn format_price_uses_one_decimal_for_dollars() {
        assert_eq!(format_price(Some(3.0)), "$3.0");
        assert_eq!(format_price(Some(15.0)), "$15.0");
    }
}

#[cfg(test)]
mod transcript_tests {
    //! The windowed transcript render must draw exactly what wrapping the
    //! whole transcript and scrolling would, while reusing its wrapped lines
    //! across frames that only change local state.

    use super::super::{App, Tab, show_system_msg};
    use super::*;
    use chaz_core::session::SessionEntry;
    use eidetica::backend::database::InMemory;
    use eidetica::{Instance, NewAccount};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    pub(super) fn entry(sender: &str, content: &str, entry_type: EntryType) -> SessionEntry {
        SessionEntry {
            sender: sender.into(),
            content: content.into(),
            timestamp: chrono::Utc::now(),
            entry_type,
            metadata: None,
            routing: None,
        }
    }

    /// Mixed transcript: wrapping prose, wide CJK and emoji graphemes, tool
    /// headers (clickable), multi-line errors and blank lines.
    fn transcript(n: usize) -> Vec<SessionEntry> {
        (0..n)
            .map(|i| match i % 5 {
                0 => entry(
                    "user",
                    &format!("question {i}: {}", "wrap me please ".repeat(i % 7 + 1)),
                    EntryType::Message,
                ),
                1 => entry(
                    "chaz",
                    &format!(
                        "answer {i}\n界界界 {} 👍🏽 done\n\ntrailing",
                        "長い".repeat(i % 9 + 3)
                    ),
                    EntryType::Message,
                ),
                2 => entry(
                    "chaz",
                    &format!(r#"{{"name":"shell","arguments":{{"cmd":"echo {i}"}}}}"#),
                    EntryType::ToolCall,
                ),
                3 => entry("chaz", &format!("shell: ok {i}"), EntryType::ToolResult),
                _ => entry(
                    "system",
                    &format!("failure {i}\nsecond line"),
                    EntryType::Error,
                ),
            })
            .collect()
    }

    pub(super) async fn app_with(entries: Vec<SessionEntry>) -> (Instance, App) {
        let (instance, mut user) = Instance::create_backend(
            Box::new(InMemory::new()),
            NewAccount::with_password("transcript-frame", "test-password"),
        )
        .await
        .unwrap();
        let key = user.get_default_key().unwrap();
        let db = user
            .create_database(eidetica::crdt::Doc::new(), &key)
            .await
            .unwrap();
        let mut tab = Tab {
            job: None,
            session_db_id: db.root_id().to_string(),
            session_db: db,
            entries: Vec::new(),
            scroll_offset: 0,
            pending_approval: None,
            active_turns: 1,
            current_agent: "chaz".into(),
            model_pin: None,
            session_name: None,
            effective_model: String::new(),
            roster: Vec::new(),
            context_budget: 0,
            expanded_entries: HashSet::new(),
            expand_all: false,
            live: Default::default(),
        };
        tab.set_entries(entries);
        let app = App::new(HashSet::from(["chaz".to_string()]), tab);
        (instance, app)
    }

    pub(super) fn rows(terminal: &Terminal<TestBackend>, from: u16, to: u16) -> Vec<String> {
        let buffer = terminal.backend().buffer();
        (from..to)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }

    async fn draft_feed(tab: &mut Tab) -> tokio::sync::watch::Sender<Option<Arc<TurnStatus>>> {
        let (notify, _) = super::super::presentation::channel();
        let watch = super::super::presentation::SessionWatch::open(&tab.session_db, notify, false)
            .await
            .unwrap();
        let (tx, rx) = tokio::sync::watch::channel(None);
        tab.live.observation = Some(super::super::Observation {
            id: super::super::presentation::next_id(),
            turn_status: Some(rx),
            watch,
            _forwarder: None,
        });
        tx
    }

    fn publish_draft(tx: &tokio::sync::watch::Sender<Option<Arc<TurnStatus>>>, text: &str) {
        tx.send(Some(Arc::new(TurnStatus::Draft(text.into()))))
            .unwrap();
    }

    #[tokio::test]
    async fn drafts_render_stop_and_clear_only_in_their_own_tab() {
        use super::super::{ChatAction, input};
        use chaz_core::commands::Command;
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let (_first, mut app) = app_with(Vec::new()).await;
        let (_second, mut other) = app_with(Vec::new()).await;
        app.push_tab(other.tabs.pop().unwrap());
        app.tabs.iter_mut().for_each(|tab| tab.active_turns = 0);
        let first = draft_feed(&mut app.tabs[0]).await;
        let second = draft_feed(&mut app.tabs[1]).await;
        publish_draft(&first, "alpha draft prose");
        publish_draft(&second, "beta draft prose");
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

        for (idx, visible, hidden) in [(0, "alpha", "beta"), (1, "beta", "alpha")] {
            app.set_active_tab(idx);
            terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
            let screen = rows(&terminal, 0, 24).join("\n");
            assert!(screen.contains(DRAFT_LABEL));
            assert!(screen.contains(&format!("{visible} draft prose")));
            assert!(!screen.contains(&format!("{hidden} draft prose")));
            assert!(matches!(
                input::handle_chat_key(&mut app, esc),
                Some(ChatAction::Dispatch(Command::Stop))
            ));
            assert!(!app.should_quit);
        }

        second.send(None).unwrap();
        terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
        let screen = rows(&terminal, 0, 24).join("\n");
        assert!(!screen.contains(DRAFT_LABEL));
        assert!(!screen.contains("draft prose"));
        assert!(input::handle_chat_key(&mut app, esc).is_none());
        assert!(app.should_quit, "the background draft must not handle Esc");
        app.set_active_tab(0);
        terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
        assert!(
            rows(&terminal, 0, 24)
                .join("\n")
                .contains("alpha draft prose")
        );
        assert!(app.tabs.iter().all(|tab| tab.entries.is_empty()));
        drop(first);
        terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
        assert!(!rows(&terminal, 0, 24).join("\n").contains(DRAFT_LABEL));
    }

    #[tokio::test]
    async fn draft_growth_overlay_and_clear_preserve_scrolled_transcript_top() {
        use super::super::input::{OverlayKey, handle_overlay_key};
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let (_instance, mut app) = app_with(transcript(40)).await;
        let tx = draft_feed(app.active_mut()).await;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let draw = |terminal: &mut Terminal<TestBackend>, app: &mut App| {
            app.click_regions.clear();
            // TestBackend retains overlay symbols underneath wide graphemes'
            // continuation cells. Compare whole frames, not those stale cells.
            *terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
            terminal.draw(|f| ui_chat(f, app, &[])).unwrap();
            rows(terminal, 2, 8)
        };
        app.active_mut().scroll_offset = 25;
        let anchor = draw(&mut terminal, &mut app);
        assert!(anchor.iter().any(|line| !line.trim().is_empty()));
        publish_draft(&tx, "short preview");
        assert_eq!(draw(&mut terminal, &mut app), anchor);
        publish_draft(&tx, "short preview\nsecond line\nthird line\nfourth line");
        assert_eq!(draw(&mut terminal, &mut app), anchor);
        let screen = rows(&terminal, 0, 24).join("\n");
        assert!(screen.contains("fourth line"));
        assert!(
            !screen.contains("short preview"),
            "only the tail should fit"
        );

        app.overlay = Some(Overlay::Help { scroll: 0 });
        assert_eq!(draw(&mut terminal, &mut app), anchor);
        assert!(!rows(&terminal, 0, 24).join("\n").contains(DRAFT_LABEL));
        terminal
            .draw(|f| {
                app.click_regions.clear();
                ui_chat(f, &mut app, &[]);
                ui_overlay(f, &mut app);
            })
            .unwrap();
        assert!(
            rows(&terminal, 0, 24)
                .join("\n")
                .contains("Help — Esc close")
        );
        assert!(matches!(
            handle_overlay_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            OverlayKey::Consumed
        ));
        assert!(app.overlay.is_none());
        assert_eq!(draw(&mut terminal, &mut app), anchor);
        tx.send(None).unwrap();
        assert_eq!(draw(&mut terminal, &mut app), anchor);
        assert_eq!(app.active().scroll_offset, 25);
    }

    #[tokio::test]
    async fn draft_preserves_blank_paragraphs_without_hits_or_terminal_controls() {
        let (_instance, mut app) = app_with(transcript(40)).await;
        let entry_count = app.active().entries.len();
        app.active_mut().scroll_offset = 25;
        let tx = draft_feed(app.active_mut()).await;
        publish_draft(&tx, "first\r\n\r\nlast\u{1b}[31m");
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
        let screen = rows(&terminal, 0, 24);
        let label = screen
            .iter()
            .position(|row| row.contains(DRAFT_LABEL))
            .unwrap();
        assert_eq!(screen[label + 1].trim(), "first");
        assert_eq!(screen[label + 2].trim(), "");
        assert_eq!(screen[label + 3].trim(), "last�[31m");
        let prose_row = (label + 1) as u16;
        assert!(
            !app.click_regions
                .iter()
                .any(|r| r.y <= prose_row && prose_row < r.y + r.h)
        );
        assert!(
            !app.selection
                .begin(&app.tabs[0].live.render.copy_text, 1, prose_row)
        );
        assert_eq!(app.active().entries.len(), entry_count);
    }

    /// Reference: the pre-windowing algorithm — wrap every line, scroll the
    /// whole paragraph — drawn into a box the size of the messages area.
    pub(super) fn reference(app: &App, width: u16, messages_h: u16) -> Vec<String> {
        let tab = app.active();
        let mut lines = tab.live.render.lines.clone();
        lines.extend(turn_activity_line(tab.active_turns));
        let inner_h = messages_h.saturating_sub(1) as usize;
        let total = Paragraph::new(lines.clone())
            .wrap(Wrap { trim: false })
            .line_count(width - 2);
        let scroll = total
            .saturating_sub(inner_h)
            .saturating_sub(tab.scroll_offset as usize);
        let mut terminal = Terminal::new(TestBackend::new(width, messages_h)).unwrap();
        terminal
            .draw(|f| {
                f.render_widget(
                    Paragraph::new(lines)
                        .wrap(Wrap { trim: false })
                        .scroll((scroll as u16, 0))
                        .block(
                            Block::new()
                                .borders(ratatui::widgets::Borders::LEFT)
                                .padding(ratatui::widgets::Padding::new(0, 1, 1, 0)),
                        ),
                    f.area(),
                )
            })
            .unwrap();
        rows(&terminal, 0, messages_h)
    }

    #[tokio::test]
    async fn structured_tool_text_renders_newlines_without_unescaping_literals() {
        // Same representation as context_prune_recover: a JSON-serialized page
        // inside the server's `name: output` display envelope.
        let output = serde_json::json!({
            "text": "first line\n  second line\n日 🦀",
            "literal": r"keep \n and C:\new\file",
            "ok": true,
        });
        let content = format!("context_prune_recover: {output}");
        let (_instance, mut app) =
            app_with(vec![entry("chaz", &content, EntryType::ToolResult)]).await;
        app.active_mut().expanded_entries.insert(0);
        app.active_mut().active_turns = 0;
        let mut terminal = Terminal::new(TestBackend::new(64, 24)).unwrap();
        terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
        let drawn = rows(&terminal, 0, 24);
        println!("{}", drawn.join("\n"));
        assert!(
            drawn
                .iter()
                .any(|line| line.trim_matches(['│', ' ']) == "second line"),
            "JSON text must occupy distinct rendered lines: {drawn:?}"
        );
        assert!(
            drawn
                .iter()
                .any(|line| line.contains(r"keep \n and C:\new\file"))
        );
        assert_eq!(
            app.active().entries[0].content,
            content,
            "display must not change stored bytes"
        );
    }

    fn screen_text(terminal: &Terminal<TestBackend>) -> String {
        rows(terminal, 0, terminal.backend().buffer().area.height)
            .iter()
            .map(|row| row.trim_end())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn one_row_footer_keeps_session_identity_and_modes() {
        let (_instance, mut app) = app_with(Vec::new()).await;
        app.input = "one\ntwo\nthree\nfour\nfive".into();
        app.cursor = app.input.len();
        app.active_mut().session_name = Some("short-terminal-session".into());
        app.active_mut().expand_all = true;
        app.debug_mode = true;
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
        let screen = screen_text(&terminal);
        assert!(
            screen.contains("short-terminal-session | DEBUG | EXP"),
            "{screen}"
        );
        assert!(screen.contains("five"), "{screen}");

        let notice = "Action queue full — draft not submitted";
        app.operations.notice = Some(notice.into());
        app.active_mut().session_name = Some("long-session-name-".repeat(4));
        let mut terminal = Terminal::new(TestBackend::new(50, 10)).unwrap();
        terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
        let screen = screen_text(&terminal);
        assert!(screen.contains(notice), "{screen}");
    }

    #[tokio::test]
    async fn collapsed_roster_footer_distinguishes_context_owner_from_host() {
        use crate::bridge::tui::RosterAgent;
        use chaz_core::session::usage::{LastCall, SessionTelemetry};

        let (_instance, mut app) = app_with(Vec::new()).await;
        app.active_mut().current_agent = "local".into();
        app.active_mut().effective_model = "fixture".into();
        app.active_mut().context_budget = 10_000;
        app.active_mut().live.telemetry = Some(SessionTelemetry {
            last_calls: [("local", 1500), ("remote", 9000)]
                .map(|(agent, tokens)| {
                    (
                        agent.into(),
                        LastCall {
                            requested_model: "fixture".into(),
                            wire_model: None,
                            context_tokens: Some(tokens),
                            timestamp: Utc::now(),
                            context_estimated: false,
                        },
                    )
                })
                .into(),
            ..Default::default()
        });
        app.active_mut().roster = vec![
            RosterAgent {
                name: "local".into(),
                model: "a-local-model-name-that-will-not-fit-in-the-full-roster".into(),
                is_host: false,
            },
            RosterAgent {
                name: "remote".into(),
                model: "provider/remote-model".into(),
                is_host: true,
            },
        ];
        let mut terminal = Terminal::new(TestBackend::new(80, 16)).unwrap();
        let labels = [true, false].map(|is_host| {
            app.active_mut().roster[1].is_host = is_host;
            terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
            screen_text(&terminal)
                .lines()
                .find_map(|line| {
                    line.split_once("ctx(local) 1.5k/10k (15.0%) tok  ")
                        .map(|(_, roster)| roster)
                })
                .expect("primary footer row")
                .to_owned()
        });
        assert_eq!(labels, ["2 agents · host remote→remote-model", "2 agents"]);
    }

    #[tokio::test]
    async fn markdown_selection_tracks_styled_wrapped_and_code_body_cells() {
        use crate::bridge::tui::input::{MouseOutcome, handle_mouse};
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        for width in [24, 40, 80] {
            for (message, first, last, expected) in [
                (
                    "# Report\n\n**Styled** café 界 e\u{301} done.",
                    "Styled",
                    "done.",
                    "Styled café 界 e\u{301} done.",
                ),
                (
                    "```rust\nfn main() {\n    call();\n}\n```",
                    "fn main() {",
                    "}",
                    "fn main() {\n    call();\n}",
                ),
                (
                    "```text\nstart\n\twide 界 e\u{301}\nend\n```",
                    "start",
                    "end",
                    "start\n\twide 界 e\u{301}\nend",
                ),
                (
                    "```text\nstart \u{1b}[31m\nend\n```",
                    "start",
                    "end",
                    "start �[31m\nend",
                ),
                (
                    "| Name |\n| --- |\n| **café 界 e\u{301} done.** |",
                    "café",
                    "done.",
                    "café 界 e\u{301} done.",
                ),
                (
                    "one two three four five six seven eight nine ten",
                    "one",
                    "ten",
                    "one two three four five six seven eight nine ten",
                ),
            ] {
                let (_instance, mut app) =
                    app_with(vec![entry("chaz", message, EntryType::Message)]).await;
                app.active_mut().active_turns = 0;
                let mut terminal = Terminal::new(TestBackend::new(width, 32)).unwrap();
                terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
                let drawn = rows(&terminal, 0, 32);
                let position = |fragment: &str, end: bool| {
                    drawn
                        .iter()
                        .enumerate()
                        .find_map(|(y, line)| {
                            let byte = line.find(fragment)?;
                            let buffer = terminal.backend().buffer();
                            let mut consumed = 0;
                            let column = (0..width).find(|&x| {
                                if consumed == byte {
                                    return true;
                                }
                                consumed += buffer[(x, y as u16)].symbol().len();
                                false
                            })?;
                            Some((
                                column + if end { fragment.len() as u16 - 1 } else { 0 },
                                y as u16,
                            ))
                        })
                        .unwrap_or_else(|| {
                            panic!("missing {fragment:?} at width {width}: {drawn:?}")
                        })
                };
                let from = position(first, false);
                let to = position(last, true);
                let mouse = |kind, (column, row)| MouseEvent {
                    kind,
                    column,
                    row,
                    modifiers: KeyModifiers::NONE,
                };
                assert!(
                    handle_mouse(
                        &mut app,
                        mouse(MouseEventKind::Down(MouseButton::Left), from)
                    )
                    .is_none()
                );
                assert!(
                    handle_mouse(&mut app, mouse(MouseEventKind::Drag(MouseButton::Left), to))
                        .is_none()
                );
                terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
                assert_eq!(
                    terminal.backend().buffer()[from].bg,
                    theme::palette().selected_bg
                );
                let Some(MouseOutcome::Copy(copied)) =
                    handle_mouse(&mut app, mouse(MouseEventKind::Up(MouseButton::Left), to))
                else {
                    panic!("rendered body must remain selectable at width {width}");
                };
                assert_eq!(copied, expected, "width {width}: {message}");
                assert_eq!(app.active().entries[0].content, message);
            }
        }
    }

    #[tokio::test]
    async fn markdown_styles_reach_the_chat_buffer() {
        let markdown = "# Report\n\n**Bold** and *italic* with `x\\n`\n\n- first item\n- [Guide](https://example.org)\n  - nested item\n\n3. ordered\n4. next\n\n```rust\n  let path = r\"C:\\new\\file\";\n\n  // 日 🦀 and literal \\n\n```\n\n> quoted text";
        let (_instance, mut app) =
            app_with(vec![entry("chaz", markdown, EntryType::Message)]).await;
        app.active_mut().session_name = Some("render-demo".into());
        app.active_mut().active_turns = 0;
        let mut terminal = Terminal::new(TestBackend::new(64, 32)).unwrap();
        terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
        let drawn = rows(&terminal, 0, 32);
        let buffer = terminal.backend().buffer();
        for (text, modifier) in [
            ("Report", Modifier::BOLD),
            ("Bold", Modifier::BOLD),
            ("italic", Modifier::ITALIC),
            ("Guide", Modifier::UNDERLINED),
        ] {
            let (y, x) = drawn
                .iter()
                .enumerate()
                .find_map(|(y, row)| row.find(text).map(|x| (y, row[..x].width())))
                .unwrap();
            assert!(
                buffer[(x as u16, y as u16)].modifier.contains(modifier),
                "style for {text}"
            );
        }
        let (y, x) = drawn
            .iter()
            .enumerate()
            .find_map(|(y, row)| row.find(r"x\n").map(|x| (y, row[..x].width())))
            .unwrap();
        assert_eq!(buffer[(x as u16, y as u16)].bg, theme::palette().surface);
        assert_eq!(buffer[(x as u16, y as u16)].fg, theme::palette().accent);
        assert!(drawn.iter().any(|row| row.contains(r"C:\new\file")));
    }

    #[tokio::test]
    async fn theme_change_repaints_cached_transcripts_in_both_tabs() {
        use chaz_core::config::TuiTheme::{Dark, Light};

        let (_first, mut app) =
            app_with(vec![entry("chaz", "# Alpha\n\n`code`", EntryType::Message)]).await;
        let (_second, mut other) =
            app_with(vec![entry("chaz", "# Beta\n\n`code`", EntryType::Message)]).await;
        app.tabs.push(other.tabs.remove(0));
        let mut terminal = Terminal::new(TestBackend::new(64, 24)).unwrap();
        let mut assert_painted = |app: &mut App, preset, heading| {
            theme::with_test_theme(preset, || {
                terminal.draw(|f| ui_chat(f, app, &[])).unwrap();
            });
            let palette = theme::Palette::for_theme(preset);
            let drawn = rows(&terminal, 0, 24);
            let buffer = terminal.backend().buffer();
            let cell = |text| {
                let (y, x) = drawn
                    .iter()
                    .enumerate()
                    .find_map(|(y, row)| row.find(text).map(|x| (y, row[..x].width())))
                    .unwrap();
                &buffer[(x as u16, y as u16)]
            };
            assert_eq!(cell("◆ chaz:").fg, palette.assistant_gutter);
            assert_eq!(cell(heading).fg, palette.accent);
            assert_eq!(
                (cell("code").fg, cell("code").bg),
                (palette.accent, palette.surface)
            );
        };

        assert_painted(&mut app, Dark, "Alpha");
        app.set_active_tab(1);
        assert_painted(&mut app, Dark, "Beta");
        assert_painted(&mut app, Light, "Beta");
        app.set_active_tab(0);
        assert_painted(&mut app, Light, "Alpha");
    }

    #[tokio::test]
    async fn crlf_markdown_and_tool_text_render_as_lines() {
        let markdown = "# Report\r\n\r\n```text\r\n  C:\\new\\file\r\n```";
        let (_instance, mut app) = app_with(vec![
            entry("chaz", markdown, EntryType::Message),
            entry(
                "chaz",
                "shell: one\r\n  two\nkeep \\r\\n",
                EntryType::ToolResult,
            ),
        ])
        .await;
        app.active_mut().active_turns = 0;
        app.active_mut().expand_all = true;
        let mut terminal = Terminal::new(TestBackend::new(64, 20)).unwrap();
        terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
        let drawn = rows(&terminal, 0, 20);
        assert!(
            drawn
                .iter()
                .any(|row| row.starts_with("│    C:\\new\\file"))
        );
        assert!(
            drawn
                .iter()
                .any(|row| row.trim_matches(['│', ' ']) == "one")
        );
        assert!(
            drawn
                .iter()
                .any(|row| row.trim_matches(['│', ' ']) == "two")
        );
        assert!(drawn.iter().any(|row| row.contains(r"keep \r\n")));
        assert!(!drawn.iter().any(|row| row.contains("```")));
        assert_eq!(app.active().entries[0].content, markdown);
    }

    #[tokio::test]
    async fn tool_output_shapes_reach_the_chat_buffer() {
        let outputs = [
            "shell: first line\n  indented line\nkeep \\n and C:\\new\\file".to_string(),
            format!(
                "query: {}",
                serde_json::json!({"items": [{"text": "one\ntwo", "count": 2}, {}], "empty": "", "missing": null})
            ),
            format!(
                "text: {}",
                serde_json::json!("quoted\n  text and literal \\n")
            ),
            "empty: ".into(),
            "query: ERROR: {\"reason\":\"failed\\n  retry later\"}".into(),
            "clipped: {\"text\":\"not decoded\\n…".into(),
        ];
        let entries = outputs
            .iter()
            .map(|output| entry("chaz", output, EntryType::ToolResult))
            .collect();
        let (_instance, mut app) = app_with(entries).await;
        app.active_mut().session_name = Some("render-demo".into());
        app.active_mut().active_turns = 0;
        app.active_mut().expand_all = true;
        let mut terminal = Terminal::new(TestBackend::new(64, 60)).unwrap();
        terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
        let drawn = rows(&terminal, 0, 60);
        assert!(
            drawn
                .iter()
                .any(|row| row.trim_matches(['│', ' ']) == "indented line")
        );
        assert!(
            drawn
                .iter()
                .any(|row| row.trim_matches(['│', ' ']) == "two")
        );
        assert!(drawn.iter().any(|row| row.contains(r"text and literal \n")));
        assert!(
            drawn
                .iter()
                .any(|row| row.contains(r#"{"text":"not decoded\n…"#))
        );
        assert!(
            drawn
                .iter()
                .any(|row| row.trim_matches(['│', ' ']) == "retry later")
        );
        let y = drawn
            .iter()
            .position(|row| row.contains("✗ query"))
            .unwrap();
        assert_eq!(
            terminal.backend().buffer()[(3, y as u16)].fg,
            theme::palette().error
        );
        assert_eq!(
            app.active()
                .entries
                .iter()
                .map(|e| &e.content)
                .collect::<Vec<_>>(),
            outputs.iter().collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn decoded_controls_are_quarantined_in_the_chat_buffer() {
        let json = serde_json::json!({"text": "ok\n\u{1b}[2J\u{9b}hidden\u{7}\u{202e} 日", "literal": r"\u001b"});
        let (_instance, mut app) = app_with(vec![
            entry("chaz", &format!("query: {json}"), EntryType::ToolResult),
            // Decoded Markdown entities need the same quarantine as raw text.
            entry(
                "chaz",
                "**safe** &#27;[2J\n`literal \\n`",
                EntryType::Message,
            ),
        ])
        .await;
        app.active_mut().expand_all = true;
        let mut terminal = Terminal::new(TestBackend::new(64, 24)).unwrap();
        terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
        let screen = screen_text(&terminal);
        assert!(
            !screen.chars().any(|c| c.is_control() && c != '\n'),
            "unsafe screen: {screen:?}"
        );
        assert!(!screen.contains('\u{202e}'));
        assert!(screen.contains(r"\u001b"));
        assert!(screen.contains('�'));
    }

    #[tokio::test]
    async fn partial_markdown_replacements_rebuild_and_remain_readable() {
        let (_instance, mut app) = app_with(Vec::new()).await;
        app.active_mut().session_name = Some("render-demo".into());
        app.active_mut().active_turns = 0;
        for partial in [
            "**unfinished",
            "[Guide](https://exam",
            "```rust\n  let path = r\"C:\\new",
            "```rust\n  let path = r\"C:\\new\\file\";\n```\n\n**Done**",
        ] {
            app.active_mut()
                .set_entries(vec![entry("chaz", partial, EntryType::Message)]);
            let mut terminal = Terminal::new(TestBackend::new(28, 16)).unwrap();
            terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
            assert_eq!(app.active().entries[0].content, partial);
            assert!(!app.active().live.render.lines.is_empty());
            let screen = screen_text(&terminal);
            if partial.ends_with("**Done**") {
                assert!(screen.contains("Done"));
            } else if partial.starts_with("```rust") {
                assert!(screen.contains(r"C:\new"));
            } else if partial.starts_with("[Guide]") {
                assert!(screen.contains("[Guide]"));
                assert!(screen.contains("https://exam"));
            } else {
                assert!(screen.contains("unfinished"));
            }
        }
        // Even sub-indent terminal widths must not panic during wrap/scroll.
        for width in [1, 2, 5, 8, 12] {
            let mut terminal = Terminal::new(TestBackend::new(width, 10)).unwrap();
            terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
        }
    }

    #[tokio::test]
    async fn tables_rebuild_on_resize_and_partial_replacement() {
        let (_instance, mut app) = app_with(Vec::new()).await;
        app.active_mut().session_name = Some("table-demo".into());
        app.active_mut().active_turns = 0;
        for partial in [
            "| Priority | Level | Note |\n| :--- | :---:",
            "| Priority | Level | Note |\n| :--- | :---: | ---: |\n| P0 | **A2** | `a\\|b`",
            "| Priority | Level | Note |\n| :--- | :---: | ---: |\n| P0 | **A2** | `a\\|b` |\n| P2 | A1 | 日 e\u{301} |",
        ] {
            app.active_mut()
                .set_entries(vec![entry("chaz", partial, EntryType::Message)]);
            for width in [64, 14, 28, 64] {
                let mut terminal = Terminal::new(TestBackend::new(width, 32)).unwrap();
                terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
                let cache = &app.active().live.render;
                assert_eq!(cache.key.unwrap().width, width - 2);
                let lines = cache.lines_ptr();
                terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
                assert_eq!(lines, app.active().live.render.lines_ptr());
                assert_eq!(app.active().entries[0].content, partial);
                if width == 64 && partial.ends_with("| P2 | A1 | 日 e\u{301} |") {
                    let screen = screen_text(&terminal);
                    for value in ["P0", "P2", "a|b"] {
                        assert!(screen.contains(value), "{screen}");
                    }
                }
            }
        }
        for width in [1, 2, 5, 8, 12] {
            let mut terminal = Terminal::new(TestBackend::new(width, 10)).unwrap();
            terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
        }
    }

    #[test]
    fn collapsed_tool_preview_decodes_once_and_keeps_its_bound() {
        let (name, summary, error) =
            summarize_tool_result(r#"query: ERROR: "one\n  two and literal \\n""#);
        assert_eq!(name, "query");
        assert_eq!(summary, "one");
        assert!(error);
        assert_eq!(
            summarize_tool_result(r"shell: keep \n and C:\new\file").1,
            r"keep \n and C:\new\file"
        );
        let output = serde_json::json!({"text": "one\ntwo", "more": "x".repeat(200)});
        let (_, summary, _) = summarize_tool_result(&format!("query: {output}"));
        assert!(summary.contains("one two"));
        assert_eq!(ellipsize(&summary, 90).chars().count(), 91);
    }

    #[tokio::test]
    async fn collapsing_large_output_keeps_scroll_navigation_live() {
        use super::super::input::{handle_chat_key, handle_mouse};
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};

        // A megabyte of synthetic nested output, never a real session transcript.
        let output = serde_json::json!({
            "history": (0..2_000).map(|i| serde_json::json!({
                "event": i, "snapshot": {"text": "synthetic payload ".repeat(40)}
            })).collect::<Vec<_>>()
        });
        let mut entries = transcript(50);
        entries.push(entry(
            "chaz",
            &format!("query: {output}"),
            EntryType::ToolResult,
        ));
        entries.extend(transcript(50));
        let (_instance, mut app) = app_with(entries).await;
        app.active_mut().active_turns = 0;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let draw = |app: &mut App, terminal: &mut Terminal<TestBackend>| {
            app.click_regions.clear();
            terminal.draw(|f| ui_chat(f, app, &[])).unwrap();
            rows(terminal, 2, 18)
        };
        let key = |app: &mut App, code, modifiers| {
            handle_chat_key(app, KeyEvent::new(code, modifiers));
        };
        let wheel = |app: &mut App, kind| {
            handle_mouse(
                app,
                MouseEvent {
                    kind,
                    column: 40,
                    row: 10,
                    modifiers: KeyModifiers::NONE,
                },
            );
        };

        for _ in 0..3 {
            key(&mut app, KeyCode::Char('o'), KeyModifiers::CONTROL);
            draw(&mut app, &mut terminal);
            let expanded_height = *app.active().live.render.offsets.last().unwrap();
            assert!(expanded_height > 10_000);
            // Put the viewport inside the output that Ctrl+O is about to hide.
            app.active_mut().scroll_offset = 5_000;
            draw(&mut app, &mut terminal);
            key(&mut app, KeyCode::Char('o'), KeyModifiers::CONTROL);
            let collapsed = draw(&mut app, &mut terminal);
            let max = app
                .active()
                .live
                .render
                .offsets
                .last()
                .unwrap()
                .saturating_sub(17);
            assert!(max > 20 && max < 5_000);
            assert!(
                app.active().scroll_offset as usize <= max,
                "collapse retained an unreachable offset: {} > {max}",
                app.active().scroll_offset
            );
            wheel(&mut app, MouseEventKind::ScrollDown);
            let scrolled = draw(&mut app, &mut terminal);
            assert_ne!(
                collapsed, scrolled,
                "one wheel step must move the transcript"
            );
            key(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
            assert_ne!(
                scrolled,
                draw(&mut app, &mut terminal),
                "paging must also work"
            );
        }

        // Header clicks use the same clamp, not only the global Ctrl+O path.
        for _ in 0..2 {
            draw(&mut app, &mut terminal);
            let cache = &app.active().live.render;
            let header = cache
                .clicks
                .iter()
                .find_map(|&(line, target)| {
                    matches!(target, ClickTarget::ToggleEntryExpanded(50)).then_some(line)
                })
                .unwrap();
            app.active_mut().scroll_offset = cache
                .offsets
                .last()
                .unwrap()
                .saturating_sub(17)
                .saturating_sub(cache.offsets[header])
                as u16;
            draw(&mut app, &mut terminal);
            let region = app
                .click_regions
                .iter()
                .find(|r| matches!(r.target, ClickTarget::ToggleEntryExpanded(50)))
                .copied()
                .expect("tool header must be visible and clickable");
            handle_mouse(
                &mut app,
                MouseEvent {
                    kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
                    column: region.x,
                    row: region.y,
                    modifiers: KeyModifiers::NONE,
                },
            );
            let before = draw(&mut app, &mut terminal);
            wheel(&mut app, MouseEventKind::ScrollDown);
            assert_ne!(before, draw(&mut app, &mut terminal));
        }
        assert!(app.active().expanded_entries.is_empty());

        // Scrolling past the top must not accumulate invisible wheel/key debt.
        app.active_mut().scroll_offset = u16::MAX;
        let top = draw(&mut app, &mut terminal);
        key(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_ne!(top, draw(&mut app, &mut terminal));
        wheel(&mut app, MouseEventKind::ScrollUp);
        assert_eq!(top, draw(&mut app, &mut terminal));
        // Reaching the bottom intentionally keeps following new entries.
        app.active_mut().scroll_offset = 0;
        let bottom = draw(&mut app, &mut terminal);
        app.active_mut()
            .entries
            .push(entry("user", "new tail marker", EntryType::Message));
        app.active_mut().touch_transcript();
        assert_ne!(bottom, draw(&mut app, &mut terminal));
        assert_eq!(app.active().scroll_offset, 0);
        key(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
        assert_eq!(app.input, "x", "the composer must remain editable");
    }

    #[tokio::test]
    async fn windowed_render_matches_full_render_at_every_scroll_position() {
        let mut entries = transcript(100);
        entries.extend([
            entry("chaz", "# Markdown\n\n**wrap me please** [link](https://example.org/long/path)\n\n- first\n  - second\n\n```\n  literal \\n\n```", EntryType::Message),
            entry("chaz", r#"query: {"text":"first\n  second","nested":[true,null]}"#, EntryType::ToolResult),
            entry("chaz", "| Priority | Level | Detail |\n| :--- | :---: | ---: |\n| **P0** | A2 | longwordabcdefghijk and 日 e\u{301} |\n| P2 | A1 | `a\\|b` |", EntryType::Message),
        ]);
        let (_instance, mut app) = app_with(entries).await;
        app.active_mut().expanded_entries.insert(101);
        app.active_mut().expanded_entries.insert(2); // one expanded tool call
        app.active_mut().touch_transcript();
        for (width, height) in [(12, 12), (28, 16), (47, 24)] {
            // Tab bar (1) + status (2) + empty composer (3).
            let messages_h = height - 6;
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
            let total = *app.active().live.render.offsets.last().unwrap();
            assert!(total > 300, "transcript must span many screens: {total}");

            for offset in (0..=total as u16 + 5).step_by(7) {
                app.active_mut().scroll_offset = offset;
                app.click_regions.clear();
                // Fresh buffer per frame: TestBackend keeps the stale symbol
                // under a wide grapheme's continuation cell across draws.
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
                let drawn = rows(&terminal, 1, 1 + messages_h);
                assert_eq!(
                    drawn,
                    reference(&app, width, messages_h),
                    "width {width}, offset {offset}"
                );
                // A clipped header may start below its icon's logical row.
                for region in &app.click_regions {
                    if let ClickTarget::ToggleEntryExpanded(_) = region.target {
                        assert_eq!(region.w, width - 2, "offset {offset}");
                        let row: String = (region.x..region.x + region.w)
                            .map(|x| terminal.backend().buffer()[(x, region.y)].symbol())
                            .collect();
                        assert!(
                            row.contains('▸') || row.contains('▾') || region.y == 2,
                            "offset {offset}: {row:?}"
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn header_click_regions_span_the_full_displayed_header_row() {
        use crate::bridge::tui::ClickRegion;

        // Force wrapping and enough overflow to clip headers at either edge.
        let base = [
            entry("user", &"wrap me ".repeat(9), EntryType::Message),
            entry(
                "chaz",
                &format!("shell({})", "x".repeat(80)),
                EntryType::ToolCall,
            ),
            entry(
                "chaz",
                &format!("shell: {}", "y".repeat(80)),
                EntryType::ToolResult,
            ),
            entry("system", "be kind", EntryType::Directive),
            entry("user", "bye", EntryType::Message),
        ];
        let entries: Vec<_> = (0..6).flat_map(|_| base.iter().cloned()).collect();
        let (_instance, mut app) = app_with(entries).await;
        for (width, height) in [(40u16, 30u16), (24, 20), (72, 30)] {
            let (inner_x, inner_y, inner_w) = (1usize, 2usize, width as usize - 2);
            let messages_h = height as usize - 5 - 2; // box minus border
            let total = {
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
                *app.active().live.render.offsets.last().unwrap()
            };
            assert!(total > messages_h, "transcript must overflow: {total}");

            let mut wrapped_header_seen = false;
            for offset in 0..=total as u16 + 3 {
                app.active_mut().scroll_offset = offset;
                app.click_regions.clear();
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
                let tab = app.active();
                let cache = &tab.live.render;
                // Scroll follows the draw's math: transcript plus the activity
                // line, clipped to the viewport.
                let activity_h = turn_activity_line(tab.active_turns)
                    .map_or(0, |l| wrapped_height(&l, inner_w as u16));
                let scroll = (total + activity_h)
                    .saturating_sub(messages_h)
                    .saturating_sub(offset as usize);
                let view_end = scroll + messages_h;
                let in_view = |&&(idx, _): &&(usize, ClickTarget)| {
                    let first_row = cache.offsets[idx];
                    let last_row = cache.offsets[idx + 1];
                    first_row.max(scroll) < last_row.min(view_end)
                };
                let regions: Vec<ClickRegion> = app
                    .click_regions
                    .iter()
                    .filter(|r| matches!(r.target, ClickTarget::ToggleEntryExpanded(_)))
                    .copied()
                    .collect();
                let visible: Vec<_> = cache.clicks.iter().filter(|c| in_view(c)).collect();
                assert_eq!(
                    regions.len(),
                    visible.len(),
                    "offset {offset}: exactly the visible headers are clickable"
                );
                for (&&(logical_idx, _), region) in visible.iter().zip(&regions) {
                    let first_row = cache.offsets[logical_idx];
                    let last_row = cache.offsets[logical_idx + 1];
                    wrapped_header_seen |= last_row - first_row > 1;
                    let top = first_row.max(scroll);
                    let bottom = last_row.min(view_end);
                    assert!(
                        top < bottom,
                        "offset {offset}: off-screen header must not register"
                    );
                    assert_eq!(region.x as usize, inner_x, "offset {offset}");
                    assert_eq!(region.w as usize, inner_w, "offset {offset}");
                    assert_eq!(
                        region.y as usize,
                        inner_y + (top - scroll),
                        "offset {offset}"
                    );
                    assert_eq!(region.h as usize, bottom - top, "offset {offset}");
                }
            }
            assert!(wrapped_header_seen, "test must exercise wrapped headers");
        }
    }

    #[tokio::test]
    async fn clicking_anywhere_on_a_header_toggles_and_other_rows_do_not() {
        use super::list_tests::mouse;
        use crate::bridge::tui::input::{MouseOutcome, handle_mouse};
        use crossterm::event::{MouseButton, MouseEventKind};

        fn click(terminal: &mut Terminal<TestBackend>, app: &mut App, x: u16, y: u16) {
            assert!(
                handle_mouse(app, mouse(MouseEventKind::Down(MouseButton::Left), x, y)).is_none()
            );
            assert!(
                handle_mouse(app, mouse(MouseEventKind::Up(MouseButton::Left), x, y)).is_none()
            );
            app.click_regions.clear();
            terminal.draw(|f| ui_chat(f, app, &[])).unwrap();
        }

        let entries = vec![
            entry("user", "alpha beta", EntryType::Message),
            entry("chaz", "shell(echo one)", EntryType::ToolCall),
            entry("chaz", "shell: one", EntryType::ToolResult),
            entry("system", "be kind", EntryType::Directive),
            entry("chaz", "load_skill(example)", EntryType::ToolCall),
            entry(
                "chaz",
                "load_skill: ERROR: missing skill",
                EntryType::ToolResult,
            ),
            entry("user", "gamma delta", EntryType::Message),
        ];
        let (_instance, mut app) = app_with(entries).await;
        let (width, height) = (60, 24);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();

        for index in 1..=5 {
            let header = app
                .click_regions
                .iter()
                .find(|r| matches!(r.target, ClickTarget::ToggleEntryExpanded(i) if i == index))
                .copied()
                .expect("visible header");
            let text = &rows(&terminal, header.y, header.y + 1)[0];
            let icon_x = text.chars().position(|c| matches!(c, '▸' | '✗')).unwrap() as u16;
            // Exercise padding, label and icon with a redraw after every click.
            for x in [width - 2, header.x + 4, icon_x] {
                click(&mut terminal, &mut app, x, header.y);
                assert_eq!(
                    app.active().expanded_entries,
                    HashSet::from([index]),
                    "entry {index}, column {x}: expands once, release is inert"
                );
                click(&mut terminal, &mut app, x, header.y);
                assert!(
                    app.active().expanded_entries.is_empty(),
                    "entry {index}, column {x}: collapses again"
                );
            }
        }

        let screen = rows(&terminal, 0, height);
        let message_y = screen
            .iter()
            .position(|l| l.contains("alpha beta"))
            .unwrap() as u16;
        // Neither message text nor the transcript border toggles an entry.
        click(&mut terminal, &mut app, 5, message_y);
        click(&mut terminal, &mut app, 0, message_y);
        assert!(app.active().expanded_entries.is_empty());

        let header = app
            .click_regions
            .iter()
            .find(|r| matches!(r.target, ClickTarget::ToggleEntryExpanded(1)))
            .copied()
            .unwrap();
        click(&mut terminal, &mut app, width - 2, header.y);
        let screen = rows(&terminal, 0, height);
        let body_y = screen.iter().position(|l| l.contains("echo one")).unwrap() as u16;
        click(&mut terminal, &mut app, 5, body_y);
        assert_eq!(
            app.active().expanded_entries,
            HashSet::from([1]),
            "body click neither collapses nor copies"
        );

        // Selection starts on message text and crosses a header, as before.
        let from_y = screen
            .iter()
            .position(|l| l.contains("alpha beta"))
            .unwrap() as u16;
        let to_y = screen
            .iter()
            .position(|l| l.contains("gamma delta"))
            .unwrap() as u16;
        let from_x = screen[from_y as usize]
            .chars()
            .position(|c| c == 'a')
            .unwrap() as u16;
        let to_x = screen[to_y as usize]
            .chars()
            .collect::<Vec<_>>()
            .iter()
            .rposition(|&c| c == 'a')
            .unwrap() as u16;
        assert!(
            handle_mouse(
                &mut app,
                mouse(MouseEventKind::Down(MouseButton::Left), from_x, from_y)
            )
            .is_none()
        );
        assert!(
            handle_mouse(
                &mut app,
                mouse(MouseEventKind::Drag(MouseButton::Left), from_x, header.y)
            )
            .is_none()
        );
        let Some(MouseOutcome::Copy(copied)) = handle_mouse(
            &mut app,
            mouse(MouseEventKind::Up(MouseButton::Left), to_x, to_y),
        ) else {
            panic!("drag across header must copy");
        };
        // Headers remain excluded; the expanded tool body is now selectable.
        assert_eq!(copied, "alpha beta\nshell(echo one)\ngamma delta");
        assert_eq!(
            app.active().expanded_entries,
            HashSet::from([1]),
            "drag does not toggle"
        );
    }

    #[tokio::test]
    async fn local_only_frames_reuse_the_wrapped_transcript() {
        let (_instance, mut app) = app_with(transcript(200)).await;
        let mut terminal = Terminal::new(TestBackend::new(80, 30)).unwrap();
        terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
        let built = app.active().live.render.lines_ptr();

        // Typing, cursor motion, scrolling and status updates are local.
        app.input = "typing".into();
        app.cursor = 3;
        app.active_mut().scroll_offset = 40;
        terminal
            .draw(|f| ui_chat(f, &mut app, &["status".into()]))
            .unwrap();
        assert_eq!(app.active().live.render.lines_ptr(), built);

        // A transcript change, a width change and a display toggle rebuild.
        show_system_msg(&mut app, "new message".into());
        app.active_mut().scroll_offset = 0;
        terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
        let rebuilt = app.active().live.render.lines_ptr();
        assert_ne!(rebuilt, built);
        assert!(rows(&terminal, 0, 30).join("\n").contains("new message"));
        app.active_mut().expand_all = true;
        terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
        assert_ne!(app.active().live.render.lines_ptr(), rebuilt);
    }

    #[tokio::test]
    async fn markdown_reuse_tracks_source_and_width_and_matches_fresh_layout() {
        let entries = vec![
            entry("chaz", "```rs\nlet first = 1;\n```", EntryType::Message),
            entry("chaz", "```rs\n\tlet second = 2;\n```", EntryType::Message),
        ];
        let (_instance, mut app) = app_with(entries).await;
        app.active_mut().live.entry_ids = vec![Some("first".into()), Some("second".into())];
        let agents = HashSet::from(["chaz".to_owned()]);
        let rebuild = |app: &mut App, width, expected_misses| {
            let tab = app.active_mut();
            content::MARKDOWN_CALLS.with(|calls| calls.set(0));
            refresh_transcript(tab, &agents, false, false, width);
            assert_eq!(
                content::MARKDOWN_CALLS.with(|calls| calls.get()),
                expected_misses
            );

            let cached = std::mem::take(&mut tab.live.render);
            refresh_transcript(tab, &agents, false, false, width);
            let fresh = &tab.live.render;
            assert_eq!(cached.lines, fresh.lines);
            assert_eq!(cached.offsets, fresh.offsets);
            assert_eq!(cached.message_offsets, fresh.message_offsets);
            assert_eq!(cached.copy_text, fresh.copy_text);
            tab.live.render = cached;
        };
        rebuild(&mut app, 80, 2);

        // Historical messages have distinct bodies; only the appended one
        // should go through Markdown and syntax highlighting.
        show_system_msg(&mut app, "```rs\nlet appended = 3;\n```".into());
        rebuild(&mut app, 80, 1);

        // A same-slot update with unchanged metadata (including any row ID)
        // must invalidate just that projection, not use the old copy body.
        app.active_mut().entries[1].content = "```rs\n\tlet second = \"e\u{301}\";\n```".into();
        app.active_mut().touch_transcript();
        rebuild(&mut app, 80, 1);
        rebuild(&mut app, 22, 3);

        app.active_mut().entries.truncate(1);
        app.active_mut().touch_transcript();
        rebuild(&mut app, 22, 0);
        assert_eq!(app.active().live.render.markdown.entries.len(), 1);
    }

    #[test]
    fn markdown_cache_overflow_keeps_rendering() {
        let mut cache = MarkdownCache {
            bytes: MarkdownCache::MAX_BYTES - 1,
            ..Default::default()
        };
        let input = "```rs\nlet answer = 42;\n```";
        let rows = cache.project(&mut HashMap::new(), 0, input, 80);
        assert_eq!(rows, content::markdown(input, 80));
        assert!(cache.entries.is_empty());
    }

    /// Render cost by transcript size. Not a pass/fail gate; run with
    /// `--ignored --nocapture` to print per-frame timings.
    #[tokio::test]
    #[ignore]
    async fn render_cost_by_transcript_size() {
        for n in [500usize, 1000, 2000, 4000, 8000] {
            let (_instance, mut app) = app_with(transcript(n)).await;
            let mut terminal = Terminal::new(TestBackend::new(160, 48)).unwrap();
            terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
            let frames = 50;
            let start = std::time::Instant::now();
            for i in 0..frames {
                app.input.push('x');
                app.cursor = app.input.len();
                app.active_mut().scroll_offset = (i % 5) * 3;
                terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
            }
            let per_frame = start.elapsed() / frames as u32;
            let start = std::time::Instant::now();
            app.active_mut().touch_transcript();
            terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
            let rebuild = start.elapsed();
            println!(
                "entries={n} keystroke_frame={per_frame:?} transcript_rebuild_frame={rebuild:?}"
            );
        }
    }

    /// Compare cold and append-triggered rebuilds with and without a grammar.
    #[tokio::test]
    #[ignore]
    async fn render_cost_with_tagged_code() {
        let sample = "fn main() {\n    let name = \"Chaz\";\n    println!(\"{name}\");\n}\n";
        for n in [500, 2_000] {
            for tag in ["rs", "unknown-rs"] {
                let mut entries = transcript(n);
                for message in entries
                    .iter_mut()
                    .filter(|e| e.sender == "chaz" && e.entry_type == EntryType::Message)
                {
                    message
                        .content
                        .push_str(&format!("\n\n```{tag}\n{sample}```"));
                }
                let (_instance, mut app) = app_with(entries).await;
                let mut terminal = Terminal::new(TestBackend::new(160, 48)).unwrap();
                let start = std::time::Instant::now();
                terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
                let cold = start.elapsed();
                let mut incremental = Vec::new();
                for _ in 0..7 {
                    show_system_msg(&mut app, "new message".into());
                    let start = std::time::Instant::now();
                    terminal.draw(|f| ui_chat(f, &mut app, &[])).unwrap();
                    incremental.push(start.elapsed());
                }
                incremental.sort_unstable();
                println!("entries={n} tag={tag} cold={cold:?} append_frames={incremental:?}");
            }
        }
    }
}
