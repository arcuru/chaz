//! Settings-page rendering for the TUI. Extracted from `view/mod.rs`.
//!
//! Pure functions over the shared widget primitives: a category sidebar
//! plus per-category Peer/Session detail renderers. Child module of `view`
//! so it can use the parent's render helpers via `use super::*`.

use super::super::SettingsLayout;
use super::*;

/// No hidden page or modal publishes actions below the supported floor.
pub(super) fn ui_too_small(f: &mut ratatui::Frame, app: &App) {
    let scope = match app.mode {
        TuiMode::Settings(scope) => scope,
        _ => match app.model_picker_caller {
            TuiMode::Settings(scope) => scope,
            _ => return,
        },
    };
    let title = match scope {
        SettingsScope::Peer => "Peer Settings",
        SettingsScope::Session => "Session Settings",
    };
    f.render_widget(
        Paragraph::new(vec![
            Line::from(title),
            Line::from("Too small: need 40×8"),
            Line::from("Resize or Esc back"),
        ]),
        f.area(),
    );
}

/// Compact lists spend only one row on their title, not blank/dash decoration.
fn list_header(lines: &mut Vec<Line<'static>>, compact: bool) -> usize {
    if compact {
        lines.remove(0);
        lines.truncate(1);
    }
    lines.len()
}

/// Compact swaps list and body instead of creating a second reader.
fn list_content_areas(area: Rect, app: &App, nonempty: bool) -> (Rect, Rect) {
    if app.settings_layout == SettingsLayout::Compact {
        if nonempty && app.settings_focus != SettingsFocus::Content {
            (area, Rect::default())
        } else {
            (Rect::default(), area)
        }
    } else {
        let list_h = ((area.height as usize / 3).max(3) as u16).min(area.height.saturating_sub(2));
        let chunks =
            Layout::vertical([Constraint::Length(list_h.max(1)), Constraint::Min(1)]).split(area);
        (chunks[0], chunks[1])
    }
}

/// Reserve hints where feasible, but give the selected row precedence when
/// the post-header space cannot hold both. An oversized row may still clip.
fn list_row_budget(height: u16, header: usize, footer: usize, selected_height: usize) -> usize {
    let available = (height as usize).saturating_sub(header);
    available
        .saturating_sub(footer)
        .max(available.min(selected_height))
}

/// Both painting and input use these row slots, including blank slots.
fn list_viewport(area: Rect, header: u16, budget: usize) -> Option<Rect> {
    let height = area.height.saturating_sub(header).min(budget as u16);
    (area.width > 0 && height > 0).then_some(Rect {
        y: area.y + header.min(area.height),
        height,
        ..area
    })
}

/// Preserve fitting decoration. Overflow replaces it with a pinned identity/range
/// row and reads the existing fields, using identical native wrap measurement.
fn render_content(
    f: &mut ratatui::Frame,
    area: Rect,
    app: &mut App,
    label: &str,
    lines: Vec<Line<'static>>,
    header: usize,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let paragraph = Paragraph::new(lines.clone()).wrap(Wrap { trim: false });
    let compact = app.settings_layout == SettingsLayout::Compact;
    let overflow = compact || paragraph.line_count(area.width) > area.height as usize;
    let header = header.min(lines.len());
    let header_rows = if overflow {
        1
    } else {
        Paragraph::new(lines[..header].to_vec())
            .wrap(Wrap { trim: false })
            .line_count(area.width)
    }
    .min(area.height as usize) as u16;
    let body_area = Rect {
        y: area.y + header_rows,
        height: area.height - header_rows,
        ..area
    };
    let reader = &mut app.settings_reader;
    reader.visible_rows = body_area.height;
    reader.viewport = (body_area.height > 0).then_some(body_area);
    if overflow {
        let body = Paragraph::new(lines[header..].to_vec()).wrap(Wrap { trim: false });
        let count = body.line_count(body_area.width);
        reader.max_offset = count
            .saturating_sub(body_area.height as usize)
            .min(u16::MAX as usize) as u16;
        reader.offset = reader.offset.min(reader.max_offset);
        let start = reader.offset as usize + 1;
        let end = (reader.offset as usize + body_area.height as usize).min(count);
        let range_style = if app.settings_focus == SettingsFocus::Content {
            theme::selected()
        } else {
            theme::accent()
        };
        let range = format!("DETAILS [{start}–{end}/{count}]");
        let cue = if compact {
            Line::from(vec![
                Span::styled(format!("{label} · "), theme::accent_bold()),
                Span::styled(range, range_style),
            ])
        } else {
            Line::from(vec![
                Span::styled(format!("{range} · "), range_style),
                Span::styled(label.to_string(), theme::accent_bold()),
            ])
        };
        f.render_widget(Paragraph::new(cue), Rect { height: 1, ..area });
        f.render_widget(body.scroll((reader.offset, 0)), body_area);
    } else {
        reader.max_offset = 0;
        reader.offset = 0;
        f.render_widget(paragraph, area);
    }
    if let Some(viewport) = reader.viewport {
        app.click_regions.push(ClickRegion {
            x: viewport.x,
            y: viewport.y,
            w: viewport.width,
            h: viewport.height,
            target: ClickTarget::SettingsContent,
        });
    }
}

/// Settings page — sidebar of categories + per-category detail.
/// Composition style A (pure functions over the shared widget primitives).
/// Peer inspectors and existing controls share the same Content reader.
pub(super) fn ui_settings(
    f: &mut ratatui::Frame,
    app: &mut App,
    scope: SettingsScope,
    server: &Arc<Server>,
    backend: &BackendManager,
    config: &Config,
) {
    app.sync_settings_reader(scope);
    if app.field_sheet.is_some() {
        app.click_regions.clear();
        app.settings_list_area = None;
        app.settings_reader.viewport = None;
        render_field_sheet(f, f.area(), app, scope);
        render_settings_approval(f, app);
        return;
    }
    let chunks = Layout::vertical([
        Constraint::Length(1), // header
        Constraint::Min(1),    // sidebar + detail
        Constraint::Length(1), // status strip
    ])
    .split(f.area());

    let (title, subtitle): (&str, Option<String>) = match scope {
        SettingsScope::Peer => ("Peer Settings", None),
        SettingsScope::Session => ("Session Settings", app.current().map(|tab| tab.title())),
    };

    let hint = if app.overlay.is_none()
        && app.agent_diff.is_none()
        && app.settings_prompt.is_none()
        && app.settings_picker.is_none()
        && !app.has_pending_approval()
    {
        "[F1 Help · Esc back]"
    } else {
        "[Esc back]"
    };
    widgets::header(f, chunks[0], title, subtitle.as_deref(), Some(hint));

    let compact = app.settings_layout == SettingsLayout::Compact;
    let selected = app.settings_index(scope);
    let labels: Vec<&str> = match scope {
        SettingsScope::Peer => PeerSettingsCategory::ALL
            .iter()
            .map(|c| c.label())
            .collect(),
        SettingsScope::Session => SessionSettingsCategory::ALL
            .iter()
            .map(|c| c.label())
            .collect(),
    };
    let detail_area = if compact {
        let band = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(chunks[1]);
        let label = format!(" {} {}/{} ", labels[selected], selected + 1, labels.len());
        let label_width = Line::from(label.clone()).width() as u16;
        let focus = match app.settings_focus {
            SettingsFocus::Category => "CATEGORY",
            SettingsFocus::List => "LIST",
            SettingsFocus::Content => "READ",
        };
        f.render_widget(
            Paragraph::new(format!("‹{label}›  {focus}")).style(theme::accent()),
            band[0],
        );
        for (x, w, index) in [
            (band[0].x, 1, (selected + labels.len() - 1) % labels.len()),
            (band[0].x + 1, label_width, selected),
            (
                band[0].x + 1 + label_width,
                1,
                (selected + 1) % labels.len(),
            ),
        ] {
            app.click_regions.push(ClickRegion {
                x,
                y: band[0].y,
                w,
                h: 1,
                target: ClickTarget::SettingsSidebarItem(index),
            });
        }
        band[1]
    } else {
        let (sidebar_area, detail_area) =
            widgets::sidebar_detail_layout(chunks[1], super::super::SETTINGS_SIDEBAR_W);
        widgets::sidebar(
            f,
            sidebar_area,
            &labels,
            selected,
            app.settings_focus == SettingsFocus::Category,
        );
        for i in 0..labels.len().min(sidebar_area.height as usize) {
            app.click_regions.push(ClickRegion {
                x: sidebar_area.x,
                y: sidebar_area.y + i as u16,
                w: sidebar_area.width,
                h: 1,
                target: ClickTarget::SettingsSidebarItem(i),
            });
        }
        detail_area
    };

    match scope {
        SettingsScope::Peer => {
            let category = PeerSettingsCategory::ALL
                .get(selected)
                .copied()
                .unwrap_or(PeerSettingsCategory::About);
            render_peer_category(f, detail_area, app, category, server, backend, config);
        }
        SettingsScope::Session => {
            let category = SessionSettingsCategory::ALL
                .get(selected)
                .copied()
                .unwrap_or(SessionSettingsCategory::Overview);
            render_session_category(f, detail_area, app, category, server, backend);
        }
    }

    // No background Settings region is actionable while another owner has input.
    if app.agent_diff.is_some()
        || app.settings_prompt.is_some()
        || app.settings_picker.is_some()
        || app.overlay.is_some()
        || app.has_pending_approval()
    {
        app.click_regions.clear();
        app.settings_list_area = None;
        app.settings_reader.viewport = None;
    }

    if render_settings_approval(f, app) {
        return;
    }

    // Bottom strip is normally the status hints; an inline prompt
    // takes over while typing, and a one-shot status message wins over
    // hints when set (until the next nav keypress clears it). When a
    // picker is open (multi-line, rendered inside the detail area), the
    // strip degrades to a static hint reminder.
    let operation = app.operations.indicator();
    let refresh = app
        .current()
        .map(|t| {
            if t.live.error.is_some() {
                " | ⚠ refresh failed (cached)"
            } else if t.live.pending() {
                " | ⟳ refreshing (cached)"
            } else {
                ""
            }
        })
        .unwrap_or_default();
    match (
        &app.settings_prompt,
        app.settings_picker.is_some(),
        &app.operations
            .notice
            .as_ref()
            .or(app.settings_status.as_ref()),
    ) {
        (Some(prompt), _, _) => {
            widgets::inline_edit_prompt(f, chunks[2], &prompt.label, &prompt.input, prompt.cursor)
        }
        (None, true, _) => {
            widgets::status_strip(
                f,
                chunks[2],
                " type to filter · ↑↓ select · enter add · esc cancel ",
            );
        }
        (None, false, Some(msg)) => {
            widgets::status_strip(f, chunks[2], &format!("{msg}{operation}{refresh}"))
        }
        (None, false, None) => {
            let hint = settings_status_hint(app, scope);
            widgets::status_strip(f, chunks[2], &format!("{hint}{operation}{refresh}"));
        }
    }
}

/// Per-category status hint shown at the bottom of the Settings page.
/// Categories that own action keys advertise them here so users don't
/// have to remember which page exposes which actions. Wording varies
/// by focus so the user sees which keys are live right now.
fn settings_status_hint(app: &App, scope: SettingsScope) -> &'static str {
    let cur = app.settings_index(scope);
    match scope {
        SettingsScope::Session
            if SessionSettingsCategory::ALL.get(cur)
                == Some(&SessionSettingsCategory::Overview) =>
        {
            return " g generate now · ↑↓ browse · Esc ";
        }
        SettingsScope::Peer
            if PeerSettingsCategory::ALL.get(cur) == Some(&PeerSettingsCategory::Extensions) =>
        {
            return " Enter edit · → read catalog · Esc ";
        }
        SettingsScope::Session
            if SessionSettingsCategory::ALL.get(cur)
                == Some(&SessionSettingsCategory::Extensions) =>
        {
            return " Enter edit · Esc back ";
        }
        _ => {}
    }
    if app.settings_layout == SettingsLayout::Compact {
        return match app.settings_focus {
            SettingsFocus::Content if scope == SettingsScope::Peer && cur == 0 => {
                " ↑↓/Pg read · ← list · Enter model · Esc "
            }
            SettingsFocus::Content => " ↑↓ read · Pg page · ← back · Esc ",
            SettingsFocus::Category => " ↑↓/Tab cat · → open · 1-9 · Esc ",
            SettingsFocus::List => match (scope, cur) {
                (SettingsScope::Peer, 0 | 5) => " ↑↓ select · → read · Tab cat · Esc ",
                (SettingsScope::Peer, 2) => " ↑↓ select · a/d · Ctrl+↑↓ · Esc ",
                (SettingsScope::Session, 1) => " ↑↓ select · a/d · Tab cat · Esc ",
                (SettingsScope::Session, 2) => " ↑↓ scope · Enter model · Tab cat · Esc ",
                _ => " ← category · Tab cat · Esc ",
            },
        };
    }
    if app.settings_focus == super::super::SettingsFocus::Content {
        return if scope == SettingsScope::Peer && cur == 0 {
            " ↑↓ read · PgUp/Dn · Home/End · Enter model · ← list · Tab category · Esc "
        } else {
            " ↑↓ read · PgUp/Dn page · Home/End · ← back · Tab category · Esc back "
        };
    }
    let detail = matches!(app.settings_focus, super::super::SettingsFocus::List);
    match scope {
        SettingsScope::Session => match SessionSettingsCategory::ALL.get(cur) {
            Some(SessionSettingsCategory::Agents) => {
                if detail {
                    " ↑↓ select · ← back · [a] add · [d] remove · Esc back "
                } else {
                    " ↑↓/Tab category · → list · [a] add · [d] remove · Esc back "
                }
            }
            Some(SessionSettingsCategory::Models) => {
                if detail {
                    " ↑↓ scope · ← category · Enter model · Tab category · Esc back "
                } else {
                    " ↑↓/Tab category · → scopes · Enter open picker · Esc back "
                }
            }
            _ => " ↑↓/Tab category · → read · 1-9 jump · Esc back ",
        },
        SettingsScope::Peer => match PeerSettingsCategory::ALL.get(cur) {
            Some(PeerSettingsCategory::Agents) => {
                if detail {
                    " ↑↓ select · → read · ← category · Enter model · [r] reload · Esc back "
                } else {
                    " ↑↓/Tab category · → list · [r] folder diff · [p] project DB · Esc back "
                }
            }
            Some(PeerSettingsCategory::Defaults) => {
                if detail {
                    " ↑↓ select · ← back · [a]/[d] · Ctrl+↑↓ reorder · Esc back "
                } else {
                    " ↑↓/Tab category · → list · [a]/[d] · Ctrl+↑↓ reorder · Esc back "
                }
            }
            Some(PeerSettingsCategory::Mcp) => {
                if detail {
                    " ↑↓ select · → read · ← category · Tab category · Esc back "
                } else {
                    " ↑↓/Tab category · → list · 1-9 jump · Esc back "
                }
            }
            _ => " ↑↓/Tab category · → read · 1-9 jump · Esc back ",
        },
    }
}

/// Right-pane router for all Peer categories.
fn render_peer_category(
    f: &mut ratatui::Frame,
    area: Rect,
    app: &mut App,
    category: PeerSettingsCategory,
    server: &Arc<Server>,
    backend: &BackendManager,
    config: &Config,
) {
    match category {
        PeerSettingsCategory::About => render_peer_about(f, area, app, server, backend, config),
        PeerSettingsCategory::Agents => render_peer_agents(f, area, app, server, backend),
        PeerSettingsCategory::Backends => render_peer_backends(f, area, app, backend, config),
        PeerSettingsCategory::Bridges => render_peer_bridges(f, area, app, config),
        PeerSettingsCategory::Defaults => render_peer_defaults(f, area, app, server),
        PeerSettingsCategory::Mcp => render_peer_mcp(f, area, app),
        PeerSettingsCategory::Extensions
        | PeerSettingsCategory::Groups
        | PeerSettingsCategory::Identity => {
            let lines = super::super::peer_pages::lines(category, app.peer_pages.snapshot.as_ref())
                .into_iter()
                .map(Line::from)
                .collect();
            let area = if category == PeerSettingsCategory::Extensions {
                extension_edit_entry(f, area, "Edit agent defaults")
            } else {
                area
            };
            render_content(f, area, app, category.label(), lines, 1);
        }
    }
}

// Keep the primary keyboard action visible while the information pane scrolls.
fn extension_edit_entry(f: &mut ratatui::Frame, area: Rect, label: &str) -> Rect {
    let parts = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).split(area);
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" Enter ", theme::selected()),
            Span::styled(format!(" {label}"), theme::accent_bold()),
        ])),
        parts[0],
    );
    parts[1]
}

/// Peer → Defaults — ordered editable list of agents auto-attached to
/// every new session. First entry is the routing host. Edits persist
/// to chaz_peer; reads come from the live `peer_defaults` cache that
/// `ui()` refreshes each frame.
fn render_peer_defaults(f: &mut ratatui::Frame, area: Rect, app: &mut App, server: &Arc<Server>) {
    let known: std::collections::HashSet<String> = server.agents().names().into_iter().collect();
    let defaults_count = app.peer_defaults.len();
    let cursor = app
        .peer_defaults_cursor
        .min(defaults_count.saturating_sub(1));

    let mut lines: Vec<Line> = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled("  Default agents", theme::accent_bold()),
            Span::styled(
                format!("    {} configured", app.peer_defaults.len()),
                Style::default().fg(theme::DIM),
            ),
        ]),
        Line::from(vec![Span::styled(
            "  ─────",
            Style::default().fg(theme::DIM),
        )]),
        Line::from(""),
    ];

    let compact = app.settings_layout == SettingsLayout::Compact;
    let header = list_header(&mut lines, compact);
    let window = ListWindow::uniform(
        defaults_count,
        1,
        Some(cursor),
        list_row_budget(area.height, header, if compact { 0 } else { 3 }, 1),
        app.scroll.peer_defaults,
    );
    app.scroll.peer_defaults = window.offset;
    if defaults_count > 0 {
        app.settings_list_area = list_viewport(area, header as u16, window.rows().len());
    }
    if app.peer_defaults.is_empty() {
        lines.push(Line::from(vec![Span::styled(
            "  (none — falls back to first registered agent on new sessions)",
            Style::default().fg(theme::DIM),
        )]));
    } else {
        for i in window.rows() {
            let name = &app.peer_defaults[i];
            let is_selected = i == cursor;
            let is_host = i == 0;
            let marker = if is_selected { "> " } else { "  " };
            let host_tag = if is_host { "  [host]" } else { "" };
            let missing_tag = if known.contains(name) {
                ""
            } else {
                "  (unregistered)"
            };
            let style = if is_selected {
                theme::selected()
            } else if !known.contains(name) {
                theme::error()
            } else {
                Style::default().fg(Color::White)
            };
            lines.push(Line::from(vec![Span::styled(
                format!("{marker}{i:>2}. {name}{host_tag}{missing_tag}"),
                style,
            )]));
        }
    }

    lines.push(Line::from(""));
    lines.push(Line::from(vec![Span::styled(
        "  [a] add · [d] remove · Ctrl+↑↓ reorder",
        Style::default().fg(theme::DIM),
    )]));
    lines.push(Line::from(vec![Span::styled(
        "  Persisted to chaz_peer; survives restart.",
        Style::default().fg(theme::DIM),
    )]));

    if defaults_count == 0 {
        render_content(f, area, app, "Default agents", lines, header);
    } else {
        f.render_widget(Paragraph::new(lines), area);
    }

    // Each default is one line below the actual title/decorations.
    let rows_y0 = area.y.saturating_add(header as u16);
    for i in window.rows() {
        let y = rows_y0.saturating_add((i - window.first) as u16);
        if y >= area.y.saturating_add(area.height) {
            break;
        }
        app.click_regions.push(ClickRegion {
            x: area.x,
            y,
            w: area.width,
            h: 1,
            target: ClickTarget::SettingsDetailRow(i),
        });
    }
}

/// Peer → Backends (read-only). One row per configured backend: name,
/// api_base, configured-model count, known-model count from the manager.
fn render_peer_backends(
    f: &mut ratatui::Frame,
    area: Rect,
    app: &mut App,
    backend: &BackendManager,
    config: &Config,
) {
    let known = backend.list_known_backends();
    let known_models = backend.list_known_models();
    let configured = config.backends.as_deref().unwrap_or(&[]);

    let mut lines: Vec<Line> = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled("  Backends", theme::accent_bold()),
            Span::styled(
                format!("    {} configured", configured.len()),
                Style::default().fg(theme::DIM),
            ),
        ]),
        Line::from(vec![Span::styled(
            "  ─────",
            Style::default().fg(theme::DIM),
        )]),
        Line::from(""),
    ];

    if configured.is_empty() {
        lines.push(Line::from(vec![Span::styled(
            "  (no backends configured)",
            Style::default().fg(theme::DIM),
        )]));
    } else {
        for b in configured {
            let name = b.name.clone().unwrap_or_else(|| "(unnamed)".to_string());
            let api_base = b
                .api_base
                .clone()
                .unwrap_or_else(|| "(backend default)".to_string());
            let configured_models = b.models.as_ref().map(|m| m.len()).unwrap_or(0);
            // Live count: models the BackendManager reports for this backend
            // name. In multi-backend setups the manager prefixes ids; in
            // single-backend setups it doesn't.
            let live_count = if known.len() <= 1 {
                known_models.len()
            } else {
                let prefix = format!("{name}:");
                known_models
                    .iter()
                    .filter(|m| m.starts_with(&prefix))
                    .count()
            };

            lines.push(Line::from(vec![Span::styled(
                format!("  {name}"),
                theme::accent(),
            )]));
            lines.push(about_kv("    api_base", &api_base));
            lines.push(about_kv(
                "    models",
                &format!("{configured_models} configured · {live_count} known"),
            ));
            lines.push(Line::from(""));
        }
    }

    lines.push(Line::from(vec![Span::styled(
        "  (view-only in v1)",
        Style::default().fg(theme::DIM),
    )]));

    render_content(f, area, app, "Backends", lines, 4);
}

/// Peer → Bridges (read-only). v1: tui + cli are always-on, in-process.
/// Matrix and Discord are their own standalone peer binaries (`chaz-matrix`,
/// `chaz-discord`), external to this process, so they show as external.
fn render_peer_bridges(f: &mut ratatui::Frame, area: Rect, app: &mut App, _config: &Config) {
    let lines = vec![
        Line::from(""),
        Line::from(vec![Span::styled("  Bridges", theme::accent_bold())]),
        Line::from(vec![Span::styled(
            "  ─────",
            Style::default().fg(theme::DIM),
        )]),
        Line::from(""),
        bridge_row("tui", "active"),
        bridge_row("cli", "available (`chaz -p`)"),
        bridge_row("matrix", "external (`chaz-matrix`)"),
        bridge_row("discord", "external (`chaz-discord`)"),
        Line::from(""),
        Line::from(vec![Span::styled(
            "  (view-only in v1)",
            Style::default().fg(theme::DIM),
        )]),
    ];
    render_content(f, area, app, "Bridges", lines, 4);
}

/// One row in the bridges list: name in accent, status in white.
fn bridge_row(name: &str, status: &str) -> Line<'static> {
    let active = status == "active" || status.starts_with("active ");
    let status_style = if active {
        theme::accent()
    } else {
        Style::default().fg(theme::DIM)
    };
    Line::from(vec![
        Span::styled(format!("  {name:<10}"), Style::default().fg(Color::White)),
        Span::styled(status.to_string(), status_style),
    ])
}

/// Peer → Agents (read-only). Top half is a one-line-per-agent list with
/// a selection marker; bottom half is the expanded detail of the selected
/// agent. ↑↓ moves the cursor (see `input::handle_settings_key`).
fn render_peer_agents(
    f: &mut ratatui::Frame,
    area: Rect,
    app: &mut App,
    server: &Arc<Server>,
    backend: &BackendManager,
) {
    // The diff/merge modal, when open, takes over the whole Agents detail
    // pane (keyboard-driven; no click regions).
    if let Some(view) = app.agent_diff.as_ref() {
        render_agent_diff(f, area, view);
        return;
    }

    // Use the per-frame cache populated by `ui()` so this matches what
    // the input handler indexed when computing `[r]`.
    let names = app.peer_agents_names.clone();

    let cursor = app.peer_agents_cursor.min(names.len().saturating_sub(1));

    let compact = app.settings_layout == SettingsLayout::Compact;
    let (list_area, content_area) = list_content_areas(area, app, !names.is_empty());

    let mut lines: Vec<Line> = Vec::with_capacity(names.len() + 3);
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled("  Agents", theme::accent_bold()),
        Span::styled(
            format!("    {} known", names.len()),
            Style::default().fg(theme::DIM),
        ),
    ]));
    lines.push(Line::from(vec![Span::styled(
        "  ─────",
        Style::default().fg(theme::DIM),
    )]));

    // Map each agent index to the line offset where its row lands, so
    // click regions can target the right row even with variable-height
    // worker nesting.
    let mut agent_line_offsets: Vec<u16> = Vec::with_capacity(names.len());

    let header = list_header(&mut lines, compact) as u16;
    let budget = list_area.height.saturating_sub(header) as usize;
    app.settings_list_area = list_viewport(list_area, header, budget);
    let heights: Vec<usize> = names
        .iter()
        .map(|n| {
            let height = server.agents().get(n).map_or(1, |a| 1 + a.workers.len());
            if compact || height > budget {
                1
            } else {
                height
            }
        })
        .collect();
    let window = ListWindow::new(&heights, Some(cursor), budget, app.scroll.peer_agents);
    app.visible_peer_agents = window.rows();
    if list_area.height > 0 {
        app.scroll.peer_agents = window.offset;
    }
    if names.is_empty() {
        lines.push(Line::from(vec![Span::styled(
            "  (no agents configured)",
            Style::default().fg(theme::DIM),
        )]));
    } else {
        for i in window.rows() {
            let name = &names[i];
            let agent = server.agents().get(name);
            let model_label = match super::super::components::default_model(app, server, name) {
                Some(default) => match backend.resolve_model_name(default.as_deref()) {
                    model if model.is_empty() => "(no model)".to_string(),
                    model => model,
                },
                None => "(config unavailable)".to_string(),
            };
            let is_selected = i == cursor;
            let marker = if is_selected { "> " } else { "  " };
            let style = if is_selected {
                theme::selected()
            } else {
                Style::default().fg(Color::White)
            };
            let worker_count = agent.as_ref().map(|a| a.workers.len()).unwrap_or(0);
            let worker_badge = if worker_count == 0 {
                String::new()
            } else if compact || 1 + worker_count > budget {
                format!("[{worker_count} workers → details]")
            } else {
                format!("  [{worker_count} workers]")
            };
            agent_line_offsets.push(lines.len() as u16);
            lines.push(Line::from(vec![Span::styled(
                if worker_count > 0 && (compact || 1 + worker_count > budget) {
                    // The overflow cue wins space over the model or a long name.
                    format!(
                        "{marker}{worker_badge} {}",
                        ellipsize(
                            name,
                            list_area
                                .width
                                .saturating_sub(worker_badge.len() as u16 + 3)
                                as usize
                        )
                    )
                } else {
                    format!("{marker}{name:<14}  {model_label}{worker_badge}")
                },
                style,
            )]));
            // Render Workers as nested decorative rows. Cursor still indexes
            // Agents only — these don't move the selection.
            if let Some(agent) = agent.filter(|a| !compact && a.workers.len() < budget) {
                let mut worker_names: Vec<&str> =
                    agent.workers.keys().map(String::as_str).collect();
                worker_names.sort_unstable();
                for wname in worker_names {
                    lines.push(Line::from(vec![Span::styled(
                        format!("      └ {wname}"),
                        Style::default().fg(theme::DIM),
                    )]));
                }
            }
        }
    }

    f.render_widget(Paragraph::new(lines), list_area);

    // Per-agent click regions. Skip rows that fall outside the list pane
    // (the Paragraph clips them too — no point in a hit region you can't
    // see).
    let list_bottom = list_area.bottom();
    for (i, offset) in window.rows().zip(agent_line_offsets.iter()) {
        let y = list_area.y.saturating_add(*offset);
        if y >= list_bottom {
            break;
        }
        app.click_regions.push(ClickRegion {
            x: list_area.x,
            y,
            w: list_area.width,
            h: 1,
            target: ClickTarget::SettingsDetailRow(i),
        });
    }

    // Detail pane — selected agent's fields, or a hint when no agents.
    let mut detail = names
        .get(cursor)
        .and_then(|name| server.agents().get(name).map(|agent| (name, agent)))
        .map(|(name, agent)| {
            let default = super::super::components::default_model(app, server, name);
            let model = match default.as_ref() {
                Some(model) => model.as_deref().unwrap_or("(backend default)"),
                None => "(config unavailable)",
            };
            agent_detail_lines(&agent, model)
        })
        .unwrap_or_else(|| {
            vec![Line::from(vec![Span::styled(
                "  (select an agent)",
                Style::default().fg(theme::DIM),
            )])]
        });
    if let Some(name) = names.get(cursor)
        && server.agent_folders().is_some()
    {
        let status = match server.resolve_agent_folder_name(name) {
            Ok(entry) => server.agent_folder_status(&entry.db_id),
            Err(error) => error.to_string(),
        };
        detail.insert(0, Line::from(status));
    }
    detail.push(Line::from(""));
    detail.push(Line::from(vec![Span::styled(
        "  Enter model · r folder diff · p project",
        Style::default().fg(theme::DIM),
    )]));
    render_content(
        f,
        content_area,
        app,
        names.get(cursor).map(String::as_str).unwrap_or("Agents"),
        detail,
        if names.is_empty() { 0 } else { 3 },
    );
}

/// Per-agent detail block — Agent fields then a nested sub-block for each
/// Worker template the Agent owns. Workers inherit the Agent's defaults
/// where their own fields are unset; "(inherit)" is shown so the
/// resolution path is visible.
fn agent_detail_lines(a: &chaz_core::agent::Agent, default_model: &str) -> Vec<Line<'static>> {
    let tools = match &a.allowed_tools {
        None => "all".to_string(),
        Some(v) if v.is_empty() => "(none)".to_string(),
        Some(v) => v.join(", "),
    };
    let prompt_preview = if a.system_prompt.is_empty() {
        "(empty)".to_string()
    } else {
        let first = a
            .system_prompt
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("");
        ellipsize(first.trim(), 80)
    };
    let spawn_depth = format!("{}", a.max_spawn_depth);
    let autonomous = if a.autonomous { "yes" } else { "no" };

    let mut lines = vec![
        Line::from(""),
        Line::from(vec![Span::styled(
            format!("  {}", a.name),
            theme::accent_bold(),
        )]),
        Line::from(""),
        about_kv("  default model", default_model),
        about_kv("  spawn depth", &spawn_depth),
        about_kv("  autonomous", autonomous),
        about_kv("  tools", &tools),
        Line::from(""),
        Line::from(vec![Span::styled(
            "  system prompt",
            Style::default().fg(theme::DIM),
        )]),
        Line::from(vec![Span::styled(
            format!("    {prompt_preview}"),
            Style::default().fg(Color::White),
        )]),
    ];

    // Workers sub-block — each Worker rendered as a small indented detail
    // group. Unset override fields render as "(inherit)" to show the
    // fallback path to the Agent.
    lines.push(Line::from(""));
    let worker_header = if a.workers.is_empty() {
        "  workers  (none)".to_string()
    } else {
        format!("  workers  ({})", a.workers.len())
    };
    lines.push(Line::from(vec![Span::styled(
        worker_header,
        Style::default().fg(theme::DIM),
    )]));

    let mut worker_names: Vec<&str> = a.workers.keys().map(String::as_str).collect();
    worker_names.sort_unstable();
    for wname in worker_names {
        let w = match a.workers.get(wname) {
            Some(w) => w,
            None => continue,
        };
        let w_model = w
            .default_model
            .as_deref()
            .map(|s| s.to_string())
            .unwrap_or_else(|| "(inherit)".to_string());
        let w_tools = match &w.allowed_tools {
            None => "(inherit)".to_string(),
            Some(v) if v.is_empty() => "(none)".to_string(),
            Some(v) => v.join(", "),
        };
        let w_spawn_depth = w
            .max_spawn_depth
            .map(|n| n.to_string())
            .unwrap_or_else(|| "(inherit)".to_string());
        let w_prompt_preview = if w.system_prompt.is_empty() {
            "(inherit)".to_string()
        } else {
            let first = w
                .system_prompt
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("");
            ellipsize(first.trim(), 76)
        };

        lines.push(Line::from(""));
        lines.push(Line::from(vec![Span::styled(
            format!("    └ {wname}"),
            theme::accent_bold(),
        )]));
        lines.push(about_kv("        model", &w_model));
        lines.push(about_kv("        spawn depth", &w_spawn_depth));
        lines.push(about_kv("        tools", &w_tools));
        lines.push(about_kv("        prompt", &w_prompt_preview));
    }

    lines
}

/// Peer→Agents yaml↔DB diff/merge modal. Takes over the entire Agents
/// detail pane while [`App::agent_diff`] is `Some`. Renders the diff rows
/// with field-level color coding (dim/green/yellow/accent), includes
/// display-only worker diffs, and adapts the bottom hint strip for the
/// active sub-mode ([`AgentDiffMode`]).
fn render_agent_diff(f: &mut ratatui::Frame, area: Rect, view: &AgentDiffView) {
    use chaz_core::agent_diff::FieldStatus;

    let chunks = Layout::vertical([
        Constraint::Length(1), // header
        Constraint::Min(1),    // diff body
        Constraint::Length(1), // hints
    ])
    .split(area);

    let status_style = |s: FieldStatus| -> Style {
        match s {
            FieldStatus::Unchanged => Style::default().fg(theme::DIM),
            FieldStatus::Added => Style::default().fg(Color::Green),
            FieldStatus::Removed => Style::default().fg(Color::Yellow),
            FieldStatus::Changed => Style::default().fg(theme::ACCENT),
        }
    };

    let status_symbol = |s: FieldStatus| -> &str {
        match s {
            FieldStatus::Unchanged => " ",
            FieldStatus::Added => "+",
            FieldStatus::Removed => "-",
            FieldStatus::Changed => "~",
        }
    };

    // ── header ──────────────────────────────────────────────────────
    let header_text = match view.mode {
        AgentDiffMode::View => format!("{} — folder ↔ accepted DB", view.agent_name),
        AgentDiffMode::ConfirmReload => format!(
            "{} — replace ALL scoped settings from folder? (y=yes, n=no)",
            view.agent_name
        ),
    };
    let header_line = Line::from(vec![Span::styled(header_text, theme::accent_bold())]);
    f.render_widget(Paragraph::new(header_line), chunks[0]);

    // ── body ────────────────────────────────────────────────────────
    // Three header lines, then four lines per field. Keep the cursor's label
    // and both values visible, including the last (workers) field.
    let scroll = (3 + view.cursor * 4 + 3).saturating_sub(chunks[1].height as usize);

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(""));

    // Field header
    lines.push(Line::from(vec![
        Span::styled("  Field", Style::default().fg(theme::DIM)),
        Span::styled("          folder draft", Style::default().fg(theme::DIM)),
        Span::styled("          db actual", Style::default().fg(theme::DIM)),
    ]));
    lines.push(Line::from(""));

    for (i, row) in view.diff.rows.iter().enumerate() {
        let sty = status_style(row.status);
        let sym = status_symbol(row.status);
        let cursor = if i == view.cursor { "▸" } else { " " };

        lines.push(Line::from(vec![Span::styled(
            format!("{cursor} {sym} {}", row.label),
            sty,
        )]));
        lines.push(Line::from(vec![Span::styled(
            format!("         file: {}", row.yaml),
            sty,
        )]));
        lines.push(Line::from(vec![Span::styled(
            format!("         db:   {}", row.db),
            sty,
        )]));
        lines.push(Line::from(""));
    }

    // Per-template detail; the selectable workers row applies the whole list.
    if !view.diff.workers.is_empty() {
        lines.push(Line::from(vec![Span::styled(
            "  worker templates (included in full reload)",
            Style::default().fg(theme::DIM),
        )]));
        for w in &view.diff.workers {
            let sty = status_style(w.status);
            let sym = status_symbol(w.status);
            lines.push(Line::from(vec![Span::styled(
                format!("    {sym} {name}", name = w.name),
                sty,
            )]));
        }
        lines.push(Line::from(""));
    }

    if view.diff.rows.is_empty() && view.diff.workers.is_empty() {
        lines.push(Line::from(vec![Span::styled(
            "  (no fields to diff)",
            Style::default().fg(theme::DIM),
        )]));
    }

    let para = Paragraph::new(lines).scroll((scroll as u16, 0));
    f.render_widget(para, chunks[1]);

    // ── hints ───────────────────────────────────────────────────────
    let hint_text = match view.mode {
        AgentDiffMode::View => {
            "[R] reload entire scope (confirm) · [Esc] close — no automatic import"
        }
        AgentDiffMode::ConfirmReload => {
            "[y] confirm reload · [n] cancel — omitted settings reset to defaults"
        }
    };
    let hint_line = Line::from(vec![Span::styled(
        hint_text,
        Style::default().fg(theme::DIM),
    )]);
    f.render_widget(Paragraph::new(hint_line), chunks[2]);
}

/// Peer → MCP (read-only). Top half is a one-line-per-server list with
/// a selection marker; bottom half is the expanded detail of the
/// selected server. Mirrors the Peer → Agents structure. Failed servers
/// surface in red so operators can spot a misconfigured server without
/// digging through logs.
fn render_peer_mcp(f: &mut ratatui::Frame, area: Rect, app: &mut App) {
    let servers = app.peer_mcp_servers.clone();
    let cursor = app.peer_mcp_cursor.min(servers.len().saturating_sub(1));

    let compact = app.settings_layout == SettingsLayout::Compact;
    let (list_area, content_area) = list_content_areas(area, app, !servers.is_empty());

    let running = servers
        .iter()
        .filter(|e| matches!(e.status, McpServerStatus::Running { .. }))
        .count();
    let starting = servers
        .iter()
        .filter(|e| matches!(e.status, McpServerStatus::Starting))
        .count();
    let failed = servers.len() - running - starting;
    let mut header_count = format!("    {running} running");
    if starting > 0 {
        header_count.push_str(&format!(" · {starting} starting"));
    }
    if failed > 0 {
        header_count.push_str(&format!(" · {failed} failed"));
    }

    let mut lines: Vec<Line> = Vec::with_capacity(servers.len() + 3);
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled("  MCP servers", theme::accent_bold()),
        Span::styled(header_count, Style::default().fg(theme::DIM)),
    ]));
    lines.push(Line::from(vec![Span::styled(
        "  ─────",
        Style::default().fg(theme::DIM),
    )]));

    let header = list_header(&mut lines, compact) as u16;
    let mut row_offsets: Vec<u16> = Vec::with_capacity(servers.len());

    let window = ListWindow::uniform(
        servers.len(),
        1,
        Some(cursor),
        list_area.height.saturating_sub(header) as usize,
        app.scroll.peer_mcp,
    );
    if list_area.height > 0 {
        app.scroll.peer_mcp = window.offset;
    }
    app.settings_list_area = list_viewport(
        list_area,
        header,
        list_area.height.saturating_sub(header) as usize,
    );
    if servers.is_empty() {
        lines.push(Line::from(vec![Span::styled(
            "  (no MCP servers configured)",
            Style::default().fg(theme::DIM),
        )]));
    } else {
        for i in window.rows() {
            let entry = &servers[i];
            let is_selected = i == cursor;
            let marker = if is_selected { "> " } else { "  " };
            let style = if is_selected {
                theme::selected()
            } else if matches!(entry.status, McpServerStatus::Failed { .. }) {
                theme::error()
            } else {
                Style::default().fg(Color::White)
            };
            let suffix = match &entry.status {
                McpServerStatus::Starting => "  starting…".to_string(),
                McpServerStatus::Running {
                    discovery_error: Some(_),
                    ..
                } => "  running · no tools".to_string(),
                McpServerStatus::Running { server, .. } => mcp_row_suffix(server),
                McpServerStatus::Failed { .. } => "  failed".to_string(),
            };
            row_offsets.push(lines.len() as u16);
            lines.push(Line::from(vec![Span::styled(
                format!("{marker}{name:<14}{suffix}", name = entry.name),
                style,
            )]));
        }
    }

    f.render_widget(Paragraph::new(lines), list_area);

    // Per-server click regions; same clamp pattern as Peer → Agents.
    let list_bottom = list_area.bottom();
    for (i, offset) in window.rows().zip(row_offsets.iter()) {
        let y = list_area.y.saturating_add(*offset);
        if y >= list_bottom {
            break;
        }
        app.click_regions.push(ClickRegion {
            x: list_area.x,
            y,
            w: list_area.width,
            h: 1,
            target: ClickTarget::SettingsDetailRow(i),
        });
    }

    // Detail pane — selected server's status + capabilities + tools.
    let mut detail = if let Some(entry) = servers.get(cursor) {
        mcp_detail_lines(entry)
    } else {
        vec![
            Line::from(""),
            Line::from(vec![Span::styled(
                "  No MCP servers configured. Add servers via `mcp_servers:` in chaz.yaml \
                 or drop manifests in the directory pointed at by `mcp_server_dir:`.",
                Style::default().fg(theme::DIM),
            )]),
        ]
    };
    detail.push(Line::from(""));
    detail.push(Line::from(vec![Span::styled(
        "  (view-only in v1)",
        Style::default().fg(theme::DIM),
    )]));
    render_content(
        f,
        content_area,
        app,
        servers
            .get(cursor)
            .map(|e| e.name.as_str())
            .unwrap_or("MCP"),
        detail,
        if servers.is_empty() { 1 } else { 3 },
    );
}

/// One-line capability summary for a running server's list row.
/// Tool count comes from the live cache; resources/prompts are shown as
/// presence badges (live counts would need an async call we don't run
/// from a render frame).
fn mcp_row_suffix(server: &chaz_core::mcp::server::McpServer) -> String {
    let caps = server.capabilities();
    let mut badges: Vec<String> = Vec::new();
    if caps.tools {
        badges.push(format!("tools:{}", server.tool_count()));
    }
    if caps.resources {
        badges.push("resources".to_string());
    }
    if caps.prompts {
        badges.push("prompts".to_string());
    }
    if badges.is_empty() {
        "  (no capabilities advertised)".to_string()
    } else {
        format!("  [{}]", badges.join(", "))
    }
}

/// Detail block for a selected MCP server. Running servers show advertised
/// capabilities + cached tool names; failed servers show the start error
/// so operators can act on it without grepping logs.
fn mcp_detail_lines(entry: &McpRegistryEntry) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    lines.push(Line::from(""));
    lines.push(Line::from(vec![Span::styled(
        format!("  {}", entry.name),
        theme::accent_bold(),
    )]));
    lines.push(Line::from(""));

    match &entry.status {
        McpServerStatus::Starting => {
            lines.push(about_kv("    status", "starting"));
            lines.push(Line::from(""));
            lines.push(Line::from(vec![Span::styled(
                "    Connecting in the background. Its tools join the next turn",
                Style::default().fg(theme::DIM),
            )]));
            lines.push(Line::from(vec![Span::styled(
                "    once it is ready.",
                Style::default().fg(theme::DIM),
            )]));
        }
        McpServerStatus::Running {
            server,
            discovery_error,
        } => {
            let caps = server.capabilities();
            let tool_count = server.tool_count();
            // A discovery failure and a genuinely tool-less server both
            // show zero tools, so name the failure rather than let the
            // count imply the server simply has none.
            let tools_value = if let Some(e) = discovery_error {
                format!("discovery failed · {e}")
            } else if caps.tools {
                format!("supported · {tool_count} cached")
            } else {
                "not supported".to_string()
            };
            let resources_value = if caps.resources {
                "supported"
            } else {
                "not supported"
            };
            let prompts_value = if caps.prompts {
                "supported"
            } else {
                "not supported"
            };
            lines.push(about_kv("    status", "running"));
            lines.push(about_kv("    tools", &tools_value));
            lines.push(about_kv("    resources", resources_value));
            lines.push(about_kv("    prompts", prompts_value));

            let names = server.tool_names();
            if !names.is_empty() {
                lines.push(Line::from(""));
                lines.push(Line::from(vec![Span::styled(
                    "    Tools",
                    Style::default().fg(theme::DIM),
                )]));
                for n in names {
                    lines.push(Line::from(vec![Span::styled(
                        format!("      · {n}"),
                        Style::default().fg(Color::White),
                    )]));
                }
            }
        }
        McpServerStatus::Failed { error } => {
            lines.push(about_kv("    status", "failed"));
            lines.push(Line::from(""));
            lines.push(Line::from(vec![Span::styled(
                "    Error",
                Style::default().fg(theme::DIM),
            )]));
            lines.push(Line::from(vec![Span::styled(
                format!("      {error}"),
                theme::error(),
            )]));
        }
    }

    lines
}

/// Static peer info — version, paths, env summary. Pure read; refresh is
/// implicit per-frame.
fn render_peer_about(
    f: &mut ratatui::Frame,
    area: Rect,
    app: &mut App,
    server: &Arc<Server>,
    backend: &BackendManager,
    config: &Config,
) {
    let version = env!("CARGO_PKG_VERSION");
    let state_dir = config
        .state_dir
        .as_deref()
        .unwrap_or("~/.local/share/chaz (default)");

    let agent_count = server.agents().names().len();
    let backend_count = backend.list_known_backends().len();
    let model_count = backend.list_known_models().len();
    let default_agents = config
        .default_agents
        .as_ref()
        .map(|v| v.join(", "))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "(none — falls back to first agent)".to_string());

    // Configured `/new <group>` rosters. Read-only here: groups are yaml
    // only, with no runtime editor and no peer-DB override.
    let agent_groups = {
        let mut names: Vec<&str> = config
            .agent_groups
            .as_ref()
            .map(|g| g.keys().map(String::as_str).collect())
            .unwrap_or_default();
        names.sort_unstable();
        if names.is_empty() {
            "(none)".to_string()
        } else {
            names.join(", ")
        }
    };

    // Only the in-process bridges count here; Matrix/Discord are external
    // standalone peer binaries (`chaz-matrix`, `chaz-discord`).
    let bridges = "tui, cli";

    let agent_count_s = agent_count.to_string();
    let backend_s = format!("{backend_count} ({model_count} known models)");
    let lines = vec![
        Line::from(""),
        Line::from(vec![Span::styled("  About", theme::accent_bold())]),
        Line::from(vec![Span::styled(
            "  ─────",
            Style::default().fg(theme::DIM),
        )]),
        Line::from(""),
        about_kv("  version", version),
        about_kv("  state dir", state_dir),
        about_kv("  bridges", bridges),
        Line::from(""),
        about_kv("  agents", &agent_count_s),
        about_kv("  backends", &backend_s),
        about_kv("  default agents", &default_agents),
        about_kv("  agent groups", &agent_groups),
    ];
    render_content(f, area, app, "About", lines, 4);
}

/// Single labelled row used by the About / agent-detail panes. Owns its
/// content (returns a `'static` line) so callers can build a vec of these
/// without lifetime games with their local Strings.
fn about_kv(label: &str, value: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{label:<20}"), Style::default().fg(theme::DIM)),
        Span::styled(value.to_string(), Style::default().fg(Color::White)),
    ])
}

/// Right-pane router for Session categories. Reads the seeded snapshot
/// from `app.session_settings_snapshot`; falls through to placeholder when
/// no snapshot is present (shouldn't happen in normal flow — page is only
/// reachable after seed_session_settings_snapshot ran).
fn render_session_category(
    f: &mut ratatui::Frame,
    area: Rect,
    app: &mut App,
    category: SessionSettingsCategory,
    _server: &Arc<Server>,
    backend: &BackendManager,
) {
    match category {
        SessionSettingsCategory::Overview => render_session_overview(f, area, app),
        SessionSettingsCategory::Models => render_session_models(f, area, app, backend),
        SessionSettingsCategory::Agents => render_session_agents(f, area, app, backend),
        SessionSettingsCategory::Extensions => {
            let area = extension_edit_entry(f, area, "Edit session overrides");
            let lines = vec![
                Line::from(vec![Span::styled("  Extensions", theme::accent_bold())]),
                Line::from("  Session overrides apply to every agent in this session."),
                Line::from("  Unset fields inherit each agent's default, then the extension's."),
                Line::from("  Pick an agent to preview its inherited values."),
                Line::from("  /extensions settings inspects raw session state."),
            ];
            render_content(f, area, app, "Extensions", lines, 1);
        }
        SessionSettingsCategory::Routing
        | SessionSettingsCategory::History
        | SessionSettingsCategory::Sharing => {
            let lines = super::super::session_pages::lines(app, category)
                .into_iter()
                .map(Line::from)
                .collect();
            let id = app
                .current()
                .and_then(|tab| eidetica::entry::ID::parse(&tab.session_db_id).ok())
                .filter(|id| !id.is_empty())
                .map(|id| super::super::short_session_id(&id.to_string()))
                .unwrap_or_else(|| "unavailable".into());
            render_content(
                f,
                area,
                app,
                &format!("{} {id}", category.label()),
                lines,
                1,
            );
        }
    }
}

/// Session → Agents — `meta.agents` list with [a]/[d] add/remove via the
/// bottom-strip prompt and direct dispatch respectively.
fn render_session_agents(
    f: &mut ratatui::Frame,
    area: Rect,
    app: &mut App,
    backend: &BackendManager,
) {
    let compact = app.settings_layout == SettingsLayout::Compact;
    if compact && app.settings_picker.is_some() {
        render_session_agents_picker(f, area, app);
        return;
    }
    // If a picker is open, carve the bottom of the detail area for it.
    // The agents list renders into the top region.
    let (list_area, picker_area) = if app.settings_picker.is_some() {
        let picker_h = 8u16
            .min(area.height.saturating_sub(1))
            .max(3)
            .min(area.height);
        let list_h = area.height.saturating_sub(picker_h);
        (
            Rect {
                x: area.x,
                y: area.y,
                width: area.width,
                height: list_h,
            },
            Some(Rect {
                x: area.x,
                y: area.y.saturating_add(list_h),
                width: area.width,
                height: picker_h,
            }),
        )
    } else {
        (area, None)
    };
    let area = list_area;

    let snapshot = match app.session_settings_snapshot.as_ref() {
        Some(s) => s,
        None => {
            render_settings_detail_placeholder(f, area, app, "Agents");
            if let Some(p_area) = picker_area {
                render_session_agents_picker(f, p_area, app);
            }
            return;
        }
    };
    let agent_count = snapshot.agents.len();
    let cursor = app.session_agents_cursor.min(agent_count.saturating_sub(1));

    let mut lines: Vec<Line> = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled("  Agents", theme::accent_bold()),
            Span::styled(
                format!("    {} attached", snapshot.agents.len()),
                Style::default().fg(theme::DIM),
            ),
        ]),
        Line::from(vec![Span::styled(
            "  ─────",
            Style::default().fg(theme::DIM),
        )]),
        Line::from(""),
    ];

    let header = list_header(&mut lines, compact);
    let window = ListWindow::uniform(
        agent_count,
        1,
        Some(cursor),
        list_row_budget(area.height, header, if compact { 0 } else { 2 }, 1),
        app.scroll.session_agents,
    );
    app.scroll.session_agents = window.offset;
    if agent_count > 0 {
        app.settings_list_area = list_viewport(area, header as u16, window.rows().len());
    }
    if snapshot.agents.is_empty() {
        lines.push(Line::from(vec![Span::styled(
            "  (no agents attached — press [a] to add)",
            Style::default().fg(theme::DIM),
        )]));
    } else {
        for i in window.rows() {
            let agent = &snapshot.agents[i];
            let resolved_override = snapshot
                .agent_models
                .get(&agent.display_name)
                .cloned()
                .or_else(|| snapshot.model_pin.clone())
                .map(|m| backend.resolve_model_name(Some(m.as_str())))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "(no model)".to_string());
            let is_selected = i == cursor;
            let marker = if is_selected { "> " } else { "  " };
            let style = if is_selected {
                theme::selected()
            } else {
                Style::default().fg(Color::White)
            };
            let is_host = snapshot
                .host_agent_db_id
                .as_deref()
                .is_some_and(|h| h == agent.db_id);
            let host_tag = if is_host { "  [host]" } else { "" };
            lines.push(Line::from(vec![Span::styled(
                format!(
                    "{marker}{name:<14}  {resolved_override}{host_tag}",
                    name = agent.display_name,
                ),
                style,
            )]));
        }
    }

    lines.push(Line::from(""));
    lines.push(Line::from(vec![Span::styled(
        "  [a] add agent · [d] remove selected",
        Style::default().fg(theme::DIM),
    )]));

    if agent_count == 0 {
        render_content(f, area, app, "Agents", lines, header);
    } else {
        f.render_widget(Paragraph::new(lines), area);
    }

    // Click focuses the list and moves the cursor; decoration is not a row.
    let rows_y0 = area.y.saturating_add(header as u16);
    for i in window.rows() {
        let y = rows_y0.saturating_add((i - window.first) as u16);
        if y >= area.y.saturating_add(area.height) {
            break;
        }
        app.click_regions.push(ClickRegion {
            x: area.x,
            y,
            w: area.width,
            h: 1,
            target: ClickTarget::SettingsDetailRow(i),
        });
    }

    if let Some(p_area) = picker_area {
        render_session_agents_picker(f, p_area, app);
    }
}

/// Render the "add agent" picker into the carved-out bottom of the
/// Session→Agents detail area. Sources the visible candidate slice from
/// the live filter so the displayed list always matches what Enter would
/// commit.
fn render_session_agents_picker(f: &mut ratatui::Frame, area: Rect, app: &mut App) {
    let Some(picker) = app.settings_picker.as_mut() else {
        return;
    };
    let filtered_indices = picker.filtered();
    let items: Vec<&str> = filtered_indices
        .iter()
        .filter_map(|i| picker.candidates.get(*i).map(|s| s.as_str()))
        .collect();
    picker.selected = picker.selected.min(items.len().saturating_sub(1));
    picker.viewport = widgets::picker(
        f,
        area,
        &picker.label,
        &picker.filter,
        picker.cursor,
        &items,
        picker.selected,
    );
}

/// Static snapshot of the active session — name, id, created_at, message
/// count, attached agents, current agent + effective model. All values
/// come from the per-tab `Tab` plus the seeded session meta snapshot.
fn render_session_overview(f: &mut ratatui::Frame, area: Rect, app: &mut App) {
    let tab = app.active();
    let snapshot = app.session_settings_snapshot.as_ref();

    let id_short = super::short_session_id(&tab.session_db_id);
    let name = tab
        .session_name
        .clone()
        .unwrap_or_else(|| "(unnamed)".to_string());
    let created = snapshot
        .and_then(|s| s.created_at)
        .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| "(unknown)".to_string());
    let message_count = snapshot
        .map(|s| s.entry_count.to_string())
        .unwrap_or_else(|| tab.entries.len().to_string());
    let attached_agents = snapshot.map(|s| s.agents.len()).unwrap_or(0).to_string();
    let host_agent = snapshot
        .and_then(|s| s.host_agent_db_id.as_deref())
        .unwrap_or("(routes to first attached agent)")
        .to_string();
    let current_agent = if tab.current_agent.is_empty() {
        "(none)".to_string()
    } else {
        tab.current_agent.clone()
    };
    let effective_model = if tab.effective_model.is_empty() {
        "(no model configured)".to_string()
    } else {
        tab.effective_model.clone()
    };

    let lines = vec![
        Line::from(""),
        Line::from(vec![Span::styled("  Overview", theme::accent_bold())]),
        Line::from(vec![Span::styled(
            "  ─────",
            Style::default().fg(theme::DIM),
        )]),
        Line::from(""),
        about_kv("  name", &name),
        about_kv("  id", &id_short),
        about_kv("  created", &created),
        about_kv("  messages", &message_count),
        Line::from(""),
        about_kv("  attached agents", &attached_agents),
        about_kv("  current agent", &current_agent),
        about_kv("  effective model", &effective_model),
        about_kv("  host agent", &host_agent),
        Line::from(""),
        Line::from(vec![
            Span::styled("  g", theme::accent_bold()),
            Span::raw("  Generate name and description now"),
        ]),
    ];
    render_content(f, area, app, "Overview", lines, 4);
}

const MODEL_LABEL_WIDTH: u16 = 16;

/// Keep the value edge fixed even for long or wide agent names.
fn model_register_row(
    name: &str,
    value: String,
    selected: bool,
    list_focused: bool,
    value_style: Style,
) -> Line<'static> {
    let name = content::clipped(name, MODEL_LABEL_WIDTH - 2);
    let padding = " ".repeat(MODEL_LABEL_WIDTH as usize - name.width());
    let marker = match (selected, list_focused) {
        (true, true) => "> ",
        (true, false) => "= ",
        _ => "  ",
    };
    let label_style = if selected && list_focused {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    Line::from(vec![
        Span::styled(marker, theme::accent()),
        Span::styled(name, label_style),
        Span::raw(padding),
        Span::styled(value, value_style),
    ])
}

/// Session → Models — cursor list of scopes (row 0 = Session pin,
/// rows 1..n = each attached agent). The selected row's scope is what
/// Enter opens the picker for.
pub(super) fn render_session_models(
    f: &mut ratatui::Frame,
    area: Rect,
    app: &mut App,
    backend: &BackendManager,
) {
    let snapshot = match app.session_settings_snapshot.as_ref() {
        Some(s) => s,
        None => {
            render_settings_detail_placeholder(f, area, app, "Models");
            return;
        }
    };

    let total_rows = 1 + snapshot.agents.len();
    let cursor = app.session_models_cursor.min(total_rows.saturating_sub(1));

    let session_pin_label = snapshot
        .model_pin
        .clone()
        .unwrap_or_else(|| "(unset)".to_string());
    let session_resolved = {
        let effective = backend.resolve_model_name(snapshot.model_pin.as_deref());
        if effective.is_empty() {
            "(no backend default)".to_string()
        } else {
            effective
        }
    };

    let compact = app.settings_layout == SettingsLayout::Compact;
    let mut lines = vec![Line::styled("  Models", theme::accent_bold())];
    if !compact {
        lines.push(Line::from(""));
    }
    let header = lines.len();
    let heights: Vec<usize> = (0..total_rows)
        .map(|i| {
            if compact {
                1
            } else if i == 0 {
                3 + usize::from(snapshot.agents.is_empty())
            } else if i == 1 {
                2
            } else {
                1
            }
        })
        .collect();
    let window = ListWindow::new(
        &heights,
        Some(cursor),
        list_row_budget(
            area.height,
            header,
            if compact { 0 } else { 2 },
            heights[cursor],
        ),
        app.scroll.session_models,
    );
    app.scroll.session_models = window.offset;
    app.settings_list_area =
        list_viewport(area, header as u16, window.rows().map(|i| heights[i]).sum());
    let mut row_offsets = Vec::new();
    let list_focused = app.settings_focus == SettingsFocus::List;
    if window.first == 0 {
        row_offsets.push((0, lines.len() as u16));
        lines.push(model_register_row(
            "Session pin",
            session_pin_label,
            cursor == 0,
            list_focused,
            Style::default(),
        ));
        if !compact {
            let indent = MODEL_LABEL_WIDTH as usize + 2;
            lines.push(Line::styled(
                format!("{:indent$}Resolves to {session_resolved}", ""),
                theme::dim(),
            ));
            lines.push(Line::from(""));
        }
    }
    // Rows 1..n — per-agent overrides. Display the override id when set
    // or "(uses session pin)" otherwise.
    if snapshot.agents.is_empty() {
        lines.push(Line::from(vec![Span::styled(
            "  (no agents attached — only Session is editable)",
            Style::default().fg(theme::DIM),
        )]));
    } else {
        if !compact && window.first <= 1 && window.end > 1 {
            lines.push(Line::from(vec![Span::styled(
                "  Per-agent overrides",
                Style::default().fg(theme::DIM),
            )]));
        }
        for row in window.rows().filter(|&i| i > 0) {
            let agent = &snapshot.agents[row - 1];
            row_offsets.push((row, lines.len() as u16));
            let (value, style) = match snapshot.agent_models.get(&agent.display_name) {
                Some(model) => (model.clone(), Style::default()),
                None if snapshot.model_pin.is_some() => {
                    ("Uses session pin".to_string(), theme::dim())
                }
                None => ("Agent/backend default".to_string(), theme::dim()),
            };
            lines.push(model_register_row(
                &agent.display_name,
                value,
                row == cursor,
                list_focused,
                style,
            ));
        }
    }

    lines.push(Line::from(""));
    lines.push(Line::from(vec![Span::styled(
        "  Enter — open picker for selected scope",
        Style::default().fg(theme::DIM),
    )]));

    f.render_widget(Paragraph::new(lines), area);

    let bottom = area.y.saturating_add(area.height);
    for (row, offset) in row_offsets {
        let y = area.y.saturating_add(offset);
        if y < bottom {
            app.click_regions.push(ClickRegion {
                x: area.x,
                y,
                w: area.width,
                h: 1,
                target: ClickTarget::SettingsDetailRow(row),
            });
        }
    }
}

/// Placeholder right-pane: shows the active category's name and a
/// `(coming soon)` line. Replaced category-by-category in subsequent
/// stages.
fn render_settings_detail_placeholder(
    f: &mut ratatui::Frame,
    area: Rect,
    app: &mut App,
    category: &str,
) {
    let lines = vec![
        Line::from(""),
        Line::from(vec![Span::styled(
            format!("  {category}"),
            theme::accent_bold(),
        )]),
        Line::from(vec![Span::styled(
            "  ─────",
            Style::default().fg(theme::DIM),
        )]),
        Line::from(""),
        Line::from(vec![Span::styled(
            "  (coming soon)",
            Style::default().fg(theme::DIM),
        )]),
    ];
    render_content(f, area, app, category, lines, 4);
}

/// A keyboard-only overlay: reserve scope, selected row and prompt before
/// windowing the list, even when resized to 40×8.
fn render_field_sheet(f: &mut ratatui::Frame, area: Rect, app: &App, scope: SettingsScope) {
    use super::super::field_sheet::{self as sheet, Draft, Mode, Target};
    let Some(s) = app.field_sheet.as_ref() else {
        return;
    };
    let compact = app.settings_layout == SettingsLayout::Compact;
    let title = match scope {
        SettingsScope::Peer => "Peer Settings / Extensions".into(),
        SettingsScope::Session => {
            let name = app.current().map(|t| t.title()).unwrap_or_default();
            format!("Session: {}", sheet::one_line(&name))
        }
    };
    let mut lines = vec![Line::from(Span::styled(title, theme::accent_bold()))];
    let notice = s.notice.as_ref().or(app.operations.notice.as_ref());
    let (hints, detail) = if let Some(target) = &s.target {
        let name = sheet::one_line(target.label());
        lines.push(Line::from(match target {
            Target::Agent { .. } => format!("Agent defaults: {name}"),
            Target::Session { .. } if compact => format!("Session overrides (all) · As: {name}"),
            Target::Session { .. } => {
                format!("Session overrides (all agents) · Viewing as: {name}")
            }
        }));
        let selected = s.selected();
        let (hints, detail) = match (&s.mode, selected) {
            (Mode::Edit(draft), Some(_)) => match draft {
                Draft::Bool(on) => (
                    "Space toggle · Enter save · Esc cancel",
                    Some(format!("Draft: {}", if *on { "On" } else { "Off" })),
                ),
                Draft::Model {
                    turn_model: true, ..
                } => (
                    "Tab model · Enter save · Esc cancel",
                    Some("Draft: Use turn model".into()),
                ),
                Draft::Model { input, .. } => (
                    "Tab turn model · Enter save · Esc cancel",
                    Some(format!("Draft model: {}_", sheet::one_line(input))),
                ),
                Draft::Number(input) => (
                    "Enter save · Esc cancel",
                    Some(format!("Draft bytes: {}_", sheet::one_line(input))),
                ),
            },
            (Mode::ConfirmReset, Some(_)) => {
                let subject = if matches!(target, Target::Agent { .. }) {
                    "agent default"
                } else {
                    "session override"
                };
                (
                    "y / Enter remove · Esc cancel",
                    Some(format!("Remove {subject} and inherit?")),
                )
            }
            (_, _) if s.pending.is_some() => (
                "Esc back",
                Some(
                    if s.rows.is_some() {
                        "Saving…"
                    } else {
                        "Loading…"
                    }
                    .into(),
                ),
            ),
            (_, Some(row)) => (
                if row.editable {
                    if row.present {
                        "↑↓ select · Enter edit · r reset · Esc"
                    } else {
                        "↑↓ select · Enter edit · Esc back"
                    }
                } else {
                    "↑↓ select · Read only · Esc back"
                },
                Some(row.field.help.to_owned()),
            ),
            _ => ("Esc back", None),
        };
        match &s.rows {
            Some(Err(error)) => lines.push(Line::from(error.clone())),
            Some(Ok(rows)) if rows.is_empty() => lines.push(Line::from("No declared preferences")),
            Some(Ok(rows)) => {
                // Reserve the effective value, source, contextual detail,
                // notice and actions before putting fields in the viewport.
                let reserved = lines.len()
                    + 2
                    + usize::from(detail.is_some())
                    + usize::from(notice.is_some())
                    + 1;
                let room = usize::from(area.height).saturating_sub(reserved);
                let start = s.cursor.saturating_sub(room.saturating_sub(1));
                for (i, row) in rows.iter().enumerate().skip(start).take(room) {
                    let active = i == s.cursor;
                    let marker = if active { '>' } else { ' ' };
                    let label = format!("{marker} {} ", row.field.label);
                    lines.push(Line::from(vec![
                        if active {
                            Span::styled(label, theme::selected())
                        } else {
                            Span::raw(label)
                        },
                        Span::styled(format!(" · {}", row.extension), theme::dim()),
                    ]));
                }
                if let Some(row) = selected {
                    lines.push(Line::from(vec![
                        Span::raw("Effective: "),
                        Span::styled(sheet::display(row), theme::accent_bold()),
                    ]));
                    lines.push(Line::from(format!(
                        "From: {}",
                        sheet::source_label(row, target)
                    )));
                }
            }
            None => {}
        }
        (hints, detail)
    } else {
        lines.push(Line::from(match scope {
            SettingsScope::Peer => "Choose a hosted agent to edit:",
            SettingsScope::Session => "Choose an agent to preview inheritance:",
        }));
        let room = usize::from(area.height.saturating_sub(4));
        let start = s.pick_cursor.saturating_sub(room.saturating_sub(1));
        for (i, pick) in s.picks.iter().enumerate().skip(start).take(room) {
            let active = i == s.pick_cursor;
            let marker = if active { '>' } else { ' ' };
            let text = format!("{marker} {} ", sheet::one_line(pick.label()));
            lines.push(Line::from(if active {
                Span::styled(text, theme::selected())
            } else {
                Span::raw(text)
            }));
        }
        if s.pending.is_some() {
            ("Esc back", Some("Loading authorized agents…".into()))
        } else if s.picks.is_empty() {
            ("Esc back", None)
        } else {
            ("↑↓ select · Enter open · Esc back", None)
        }
    };
    if let Some(detail) = detail {
        lines.push(Line::from(detail));
    }
    if let Some(notice) = notice {
        lines.push(Line::from(notice.clone()));
    }
    let hint_y = area.y + (lines.len() as u16).min(area.height.saturating_sub(1));
    f.render_widget(
        Paragraph::new(lines),
        Rect {
            height: area.height.saturating_sub(1),
            ..area
        },
    );
    widgets::status_strip(
        f,
        Rect {
            y: hint_y,
            height: 1,
            ..area
        },
        hints,
    );
}

fn render_settings_approval(f: &mut ratatui::Frame, app: &mut App) -> bool {
    // Approval keys must never act on an unseen request. Reuse the chat panel
    // over the bottom rows without discarding the underlying reader or draft.
    let pending = app.current().and_then(|tab| tab.pending_approval.as_ref());
    let hit_area = if let Some(exchange) = pending {
        let info = exchange.info.clone();
        let frame = f.area();
        let panel = Rect {
            y: frame.bottom().saturating_sub(frame.height.min(4)),
            height: frame.height.min(4),
            ..frame
        };
        f.render_widget(Clear, panel);
        super::render_approval_panel(
            f,
            &mut app.click_regions,
            panel,
            &info.name,
            &info.risk_level.to_string(),
            &info.arguments_display,
        );
        panel
    } else {
        f.area()
    };
    app.click_regions.retain(|r| {
        r.w > 0
            && r.h > 0
            && r.x >= hit_area.x
            && r.y >= hit_area.y
            && r.x.saturating_add(r.w) <= hit_area.right()
            && r.y.saturating_add(r.h) <= hit_area.bottom()
    });
    app.has_pending_approval()
}
