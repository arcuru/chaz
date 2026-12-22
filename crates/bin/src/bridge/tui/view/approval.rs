//! Read-only presentation of the already-redacted approval payload.
use super::*;
use chaz_core::security::approval_display::{DISPLAY_CAP, quarantine_capped};
use crossterm::event::KeyCode;
use serde_json::Value;

const MAX_PREVIEW_BYTES: usize = 16 * 1024;

#[derive(Default)]
pub(in crate::bridge::tui) struct Scroll {
    pub body: Rect,
    offset: u16,
    max: u16,
}

impl Scroll {
    fn step(&mut self, delta: i32) {
        self.offset = (i32::from(self.offset) + delta).clamp(0, i32::from(self.max)) as u16;
    }

    pub fn wheel(&mut self, down: bool) {
        self.step(if down { 3 } else { -3 });
    }

    pub fn key(&mut self, code: KeyCode, composing: bool) -> bool {
        if self.body.is_empty() {
            return false;
        }
        let page = i32::from(self.body.height);
        match code {
            KeyCode::Up => self.step(-1),
            KeyCode::Down => self.step(1),
            KeyCode::PageUp => self.step(-page),
            KeyCode::PageDown => self.step(page),
            KeyCode::Home if !composing => self.offset = 0,
            KeyCode::End if !composing => self.offset = self.max,
            _ => return false,
        }
        true
    }
}

fn preview(info: &chaz_core::tool::ToolApprovalInfo) -> (Vec<Line<'static>>, bool, bool) {
    let name = quarantine_capped(&info.name, DISPLAY_CAP);
    let mut altered = name.altered;
    let raw = &info.arguments_display;
    let end = raw.floor_char_boundary(raw.len().min(MAX_PREVIEW_BYTES));
    let mut lines = vec![Line::from(format!(
        "Tool: {} ({})",
        name.text, info.risk_level
    ))];
    let mut truncated = name.truncated || end < raw.len();
    if end == raw.len() {
        if let Some((diff, escaped)) = file_diff::approval_preview(&info.name, raw) {
            lines.extend(diff);
            return (lines, altered || escaped, truncated);
        }
        if info.name == "shell"
            && let Ok(Value::Object(mut args)) = serde_json::from_str::<Value>(raw)
            && args.get("command").is_some_and(Value::is_string)
            && let Some(Value::String(command)) = args.remove("command")
        {
            for (i, fragment) in command.split('\n').enumerate() {
                let safe = quarantine_capped(fragment, MAX_PREVIEW_BYTES);
                altered |= safe.altered;
                truncated |= safe.truncated;
                let prefix = if i == 0 { "Command: " } else { "  " };
                lines.push(Line::from(format!(
                    "{prefix}{}",
                    if fragment.is_empty() && i > 0 {
                        ""
                    } else {
                        &safe.text
                    }
                )));
            }
            if !args.is_empty() {
                let safe = quarantine_capped(&Value::Object(args).to_string(), MAX_PREVIEW_BYTES);
                lines.push(Line::from(format!("Arguments: {}", safe.text)));
                altered |= safe.altered;
                truncated |= safe.truncated;
            }
            return (lines, altered, truncated);
        }
    }
    let safe = quarantine_capped(&raw[..end], MAX_PREVIEW_BYTES);
    lines.push(Line::from(format!("args: {}", safe.text)));
    (lines, altered || safe.altered, truncated || safe.truncated)
}

pub(super) fn draw(f: &mut ratatui::Frame, app: &mut App) {
    app.approval_scroll.body = Rect::default();
    if app.approval_context().is_none() {
        return;
    }
    let Some(exchange) = app.current().and_then(|tab| tab.pending_approval.as_ref()) else {
        return;
    };
    let (lines, altered, truncated) = preview(&exchange.info);
    let risk = exchange.info.risk_level.to_string();
    app.click_regions.clear();
    let screen = f.area();
    if screen.width < 16 || screen.height < 6 {
        theme::clear_surface(f, screen);
        widgets::status_strip(f, screen, "Approval: resize to review");
        return;
    }
    let width = if screen.width < 52 {
        screen.width
    } else {
        (screen.width.saturating_mul(9) / 10).min(130)
    };
    let height = (screen.height.saturating_mul(3) / 4)
        .clamp(6, 30)
        .min(screen.height);
    let area = Rect::new(
        screen.x + (screen.width - width) / 2,
        screen.y + (screen.height - height) / 2,
        width,
        height,
    );
    theme::clear_surface(f, area);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::warn())
        .title(if width >= 26 {
            format!(" Tool approval ({risk}) ")
        } else {
            " Tool approval ".into()
        });
    let inner = block.inner(area);
    f.render_widget(block, area);
    // Notices and controls stay visible at every scroll position.
    let notice = match (altered, truncated) {
        (true, true) => Some("Preview escaped and truncated"),
        (true, false) => Some("Preview escaped for display"),
        (false, true) => Some("Preview truncated"),
        _ => None,
    };
    let body = Rect {
        y: inner.y + u16::from(notice.is_some()),
        height: inner.height - 2 - u16::from(notice.is_some()),
        ..inner
    };
    if let Some(notice) = notice {
        let note = if inner.width < 29 {
            match (altered, truncated) {
                (true, true) => "Escaped + cut",
                (true, false) => "Preview escaped",
                _ => "Preview cut",
            }
        } else {
            notice
        };
        f.render_widget(
            Paragraph::new(note).style(theme::warn()),
            Rect { height: 1, ..inner },
        );
    }
    let reader = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .style(theme::text());
    let total = reader.line_count(body.width);
    let scroll = &mut app.approval_scroll;
    scroll.body = body;
    scroll.max = total
        .saturating_sub(usize::from(body.height))
        .min(u16::MAX as usize) as u16;
    scroll.offset = scroll.offset.min(scroll.max);
    f.render_widget(reader.scroll((scroll.offset, 0)), body);
    let first = usize::from(scroll.offset) + 1;
    let last = first
        .saturating_add(usize::from(body.height) - 1)
        .min(total);
    widgets::status_strip(
        f,
        Rect {
            y: body.bottom(),
            height: 1,
            ..inner
        },
        &format!("{first}–{last}/{total} · ↑↓ PgUp/PgDn"),
    );
    render_controls(
        f,
        app,
        Rect {
            y: inner.bottom() - 1,
            height: 1,
            ..inner
        },
        body.height >= 2,
    );
}

fn render_controls(f: &mut ratatui::Frame, app: &mut App, row: Rect, can_approve: bool) {
    let controls = [
        (
            "[y] approve",
            "approve",
            theme::palette().accent,
            ClickTarget::ApprovalApprove,
        ),
        (
            "[n] deny",
            "deny",
            theme::palette().error,
            ClickTarget::ApprovalDeny,
        ),
        (
            "[a] approve all",
            "approve all",
            theme::palette().warn,
            ClickTarget::ApprovalApproveAll,
        ),
    ];
    let width = usize::from(row.width);
    let full = controls
        .iter()
        .map(|(label, ..)| label.len())
        .sum::<usize>()
        + 4
        <= width;
    let compact = can_approve
        && controls
            .iter()
            .map(|(_, label, ..)| label.len())
            .sum::<usize>()
            + 2
            <= width;
    let mut buttons = Vec::new();
    let row_y = row.y;
    let mut x = row.x;
    if let Some(code) = &app.approval_code {
        // The deny hit region also signals that the entire code was painted.
        let label = if code.approve_all {
            "Approve all"
        } else {
            "Approve"
        };
        let mut prompt = format!("{label}: type {}  ", code.digits);
        let mut deny = "[n] deny";
        if prompt.len() + deny.len() > width {
            prompt = format!(
                "{}: {}  ",
                if code.approve_all { "all" } else { "y" },
                code.digits
            );
            deny = "[n]";
        }
        if can_approve && prompt.len() + deny.len() <= width {
            app.click_regions.push(ClickRegion {
                x: x + prompt.len() as u16,
                y: row_y,
                w: deny.len() as u16,
                h: 1,
                target: ClickTarget::ApprovalDeny,
            });
            buttons.push(Span::styled(prompt, theme::accent()));
            buttons.push(Span::styled(deny, theme::error()));
        }
    } else {
        for (long, short, color, target) in controls {
            // Without room for both the argument preview and compact controls,
            // keep refusal available but never offer blind approval.
            if !compact && !matches!(target, ClickTarget::ApprovalDeny) {
                continue;
            }
            let label = if full || (!compact && long.len() <= width) {
                long
            } else {
                short
            };
            let gap = if full { "  " } else { " " };
            let gap_width = if buttons.is_empty() {
                0
            } else {
                gap.len() as u16
            };
            let start = x.saturating_add(gap_width);
            let end = start.saturating_add(label.len() as u16);
            if end > row.right() {
                continue;
            }
            app.click_regions.push(ClickRegion {
                x: start,
                y: row_y,
                w: label.len() as u16,
                h: 1,
                target,
            });
            if gap_width != 0 {
                buttons.push(Span::raw(gap));
            }
            buttons.push(Span::styled(
                label,
                Style::default()
                    .fg(theme::palette().selected_fg)
                    .bg(color)
                    .add_modifier(Modifier::BOLD),
            ));
            x = end;
        }
    }
    f.render_widget(
        Paragraph::new(Line::from(buttons)).style(theme::text()),
        row,
    );
}
