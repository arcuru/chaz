//! Read-only preview of the already-redacted approval payload.

use chaz_core::security::approval_display::{DISPLAY_CAP, quarantine_capped};
use chaz_core::tool::{RiskLevel, ToolApprovalInfo};
use crossterm::event::KeyCode;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph, Wrap};
use serde_json::Value;

use super::{App, ClickRegion, ClickTarget, centered_rect, theme};

// Bound parsing, normalization and wrapping even for a request without line breaks.
const PREVIEW_CAP: usize = 16 * 1024;

#[derive(Default)]
pub(in crate::bridge::tui) struct Scroll {
    pub(in crate::bridge::tui) body: Rect,
    offset: u16,
    max: u16,
}

impl Scroll {
    fn step(&mut self, rows: i32) {
        self.offset = (i32::from(self.offset) + rows).clamp(0, i32::from(self.max)) as u16;
    }

    pub(in crate::bridge::tui) fn wheel(&mut self, down: bool) {
        self.step(if down { 3 } else { -3 });
    }

    pub(in crate::bridge::tui) fn key(&mut self, code: KeyCode) {
        let page = i32::from(self.body.height);
        match code {
            KeyCode::Up => self.step(-1),
            KeyCode::Down => self.step(1),
            KeyCode::PageUp => self.step(-page),
            KeyCode::PageDown => self.step(page),
            KeyCode::Home => self.offset = 0,
            KeyCode::End => self.offset = self.max,
            _ => {}
        }
    }
}

#[derive(Default)]
struct Preview {
    lines: Vec<Line<'static>>,
    altered: bool,
    truncated: bool,
}

impl Preview {
    fn text(&mut self, raw: &str, cap: usize) -> String {
        let safe = quarantine_capped(raw, cap);
        self.altered |= safe.altered;
        self.truncated |= safe.truncated;
        // Preserve actual blank diff lines, not the placeholder for stripped text.
        if raw.is_empty() {
            String::new()
        } else {
            safe.text
        }
    }

    fn arguments(&mut self, info: &ToolApprovalInfo) {
        let raw = &info.arguments_display;
        let mut end = raw.len().min(PREVIEW_CAP);
        while !raw.is_char_boundary(end) {
            end -= 1;
        }
        self.truncated |= end < raw.len();
        if end == raw.len()
            && let Ok(mut args) = serde_json::from_str::<Value>(raw)
        {
            match info.name.as_str() {
                "shell" => {
                    if let Some(obj) = args.as_object_mut()
                        && obj.get("command").is_some_and(Value::is_string)
                        && let Some(Value::String(command)) = obj.remove("command")
                    {
                        let command = self.text(&command, PREVIEW_CAP);
                        self.lines.push(format!("Command: {command}").into());
                        if !obj.is_empty() {
                            self.other_args(&args.to_string());
                        }
                        return;
                    }
                }
                "edit_file" if self.edit_diff(&args) => return,
                _ => {}
            }
        }
        self.other_args(&raw[..end]);
    }

    fn other_args(&mut self, raw: &str) {
        let args = self.text(raw, PREVIEW_CAP);
        self.lines.push(format!("Arguments: {args}").into());
    }

    fn edit_diff(&mut self, args: &Value) -> bool {
        fn pair(edit: &Value) -> Option<(&str, &str)> {
            Some((
                edit.get("old_text")?.as_str()?,
                edit.get("new_text")?.as_str()?,
            ))
        }
        let Some(path) = args.get("path").and_then(Value::as_str) else {
            return false;
        };
        let edits = match args.get("edits") {
            Some(Value::Array(edits)) => edits.iter().map(pair).collect::<Option<Vec<_>>>(),
            None => pair(args).map(|edit| vec![edit]),
            _ => None,
        };
        let Some(edits) = edits.filter(|edits| !edits.is_empty()) else {
            return false;
        };
        let path = self.text(path, PREVIEW_CAP);
        self.lines
            .push("Edit preview (replacement fragments)".into());
        self.lines.push(format!("--- {path}").into());
        self.lines.push(format!("+++ {path}").into());
        for (i, (old, new)) in edits.into_iter().enumerate() {
            let old_len = old.split_inclusive('\n').count();
            let new_len = new.split_inclusive('\n').count();
            let old_start = usize::from(old_len != 0);
            let new_start = usize::from(new_len != 0);
            self.lines.push(Line::styled(
                format!(
                    "@@ -{old_start},{old_len} +{new_start},{new_len} @@ replacement {}",
                    i + 1
                ),
                Style::default().fg(theme::TOOL),
            ));
            self.diff_lines(old, '-', theme::ERROR);
            self.diff_lines(new, '+', theme::ACCENT);
        }
        true
    }

    fn diff_lines(&mut self, raw: &str, sign: char, color: Color) {
        // Only the renderer inserts line breaks and diff markers; the peer
        // cannot supply a header, hunk marker or action outside the body.
        for line in raw.split_inclusive('\n') {
            let text = self.text(line.strip_suffix('\n').unwrap_or(line), PREVIEW_CAP);
            self.lines.push(Line::styled(
                format!("{sign}{text}"),
                Style::default().fg(color),
            ));
        }
        if !raw.is_empty() && !raw.ends_with('\n') {
            self.lines.push(Line::styled(
                "\\ No newline at end of fragment",
                theme::dim(),
            ));
        }
    }
}

pub(super) fn draw(f: &mut ratatui::Frame, app: &mut App) {
    if !app.approval_owns_input() {
        if let Some(tab) = app.current_mut() {
            tab.live.approval_view.body = Rect::default();
        }
        return;
    }
    app.click_regions.clear();
    let tab = &mut app.tabs[app.active_tab];
    let info = &tab
        .pending_approval
        .as_ref()
        .expect("pending approval")
        .info;
    let scroll = &mut tab.live.approval_view;
    let frame = f.area();
    if frame.width < 16 || frame.height < 5 {
        scroll.body = Rect::default();
        f.render_widget(Clear, frame);
        f.render_widget(
            Paragraph::new("Approval: resize to review").wrap(Wrap { trim: true }),
            frame,
        );
        return;
    }
    let area = centered_rect(frame, if frame.width < 52 { 100 } else { 88 }, 76);
    let risk_color = match info.risk_level {
        RiskLevel::Low => theme::ACCENT,
        RiskLevel::Medium => theme::SYSTEM,
        RiskLevel::High => theme::ERROR,
    };
    let badge = format!(
        "[{}]",
        quarantine_capped(&info.risk_level.to_string(), DISPLAY_CAP)
    );
    let title = match area.width {
        26.. => " Tool approval ",
        20..=25 => " Approval ",
        _ => " ",
    };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .style(theme::text_on_bar())
        .border_style(Style::default().fg(theme::SYSTEM))
        .title(Line::from(vec![
            Span::raw(title),
            Span::styled(badge, badge_style(risk_color)),
        ]));
    let inner = block.inner(area);
    let mut body = inner;
    body.height -= if inner.height >= 3 { 2 } else { 1 };

    let mut preview = Preview::default();
    let name = preview.text(&info.name, DISPLAY_CAP);
    preview.lines.push(format!("Tool: {name}").into());
    preview.arguments(info);
    if preview.altered || preview.truncated {
        let note = match (preview.altered, preview.truncated) {
            (true, true) => "Preview escaped for display and truncated",
            (true, false) => "Preview escaped for display",
            _ => "Preview truncated",
        };
        preview
            .lines
            .insert(0, Line::styled(note, Style::default().fg(theme::SYSTEM)));
    }
    let reader = Paragraph::new(preview.lines).wrap(Wrap { trim: false });
    let total = reader.line_count(body.width);
    scroll.body = body;
    scroll.max = total
        .saturating_sub(body.height as usize)
        .min(u16::MAX as usize) as u16;
    scroll.offset = scroll.offset.min(scroll.max);

    f.render_widget(Clear, area);
    f.render_widget(block, area);
    f.render_widget(reader.scroll((scroll.offset, 0)), body);
    if inner.bottom() - body.bottom() == 2 {
        let first = usize::from(scroll.offset) + 1;
        let last = (first + usize::from(body.height) - 1).min(total);
        f.render_widget(
            Paragraph::new(format!("{first}–{last}/{total} · ↑↓ PgUp/PgDn")),
            Rect::new(inner.x, body.bottom(), inner.width, 1),
        );
    }
    let mut x = inner.x;
    let y = inner.bottom() - 1;
    for (long, short, color, target) in [
        (
            "[y] approve",
            "[y]",
            theme::ACCENT,
            ClickTarget::ApprovalApprove,
        ),
        ("[n] deny", "[n]", theme::ERROR, ClickTarget::ApprovalDeny),
        (
            "[a] approve all",
            "[a]",
            theme::SYSTEM,
            ClickTarget::ApprovalApproveAll,
        ),
    ] {
        let label = if inner.width >= 36 { long } else { short };
        let w = label.len() as u16;
        f.render_widget(
            Paragraph::new(label).style(badge_style(color)),
            Rect::new(x, y, w, 1),
        );
        app.click_regions.push(ClickRegion {
            x,
            y,
            w,
            h: 1,
            target,
        });
        x += w + 1;
    }
}

fn badge_style(color: Color) -> Style {
    Style::default()
        .fg(Color::Black)
        .bg(color)
        .add_modifier(Modifier::BOLD)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::tui::{
        input,
        view::list_tests::{draw, fixture, send_mouse},
    };
    use chaz_core::bridge::{ApprovalDecision, ApprovalExchange};
    use crossterm::event::{KeyEvent, KeyModifiers, MouseEventKind};
    use ratatui::{Terminal, backend::TestBackend};
    use serde_json::json;
    use tokio::sync::oneshot;

    fn request(
        app: &mut App,
        name: &str,
        arguments_display: String,
    ) -> oneshot::Receiver<ApprovalDecision> {
        let (decision_tx, rx) = oneshot::channel();
        let tab = app.active_mut();
        tab.live.approval_view = Scroll::default();
        tab.pending_approval = Some(ApprovalExchange {
            info: ToolApprovalInfo {
                name: name.into(),
                arguments_display,
                risk_level: RiskLevel::High,
            },
            decision_tx,
        });
        rx
    }

    fn key(app: &mut App, code: KeyCode) {
        input::handle_approval_overlay_key(app, KeyEvent::new(code, KeyModifiers::NONE));
    }

    #[tokio::test]
    async fn approval_scrolls_wrapped_command_without_moving_chat() {
        let (_instance, server, backend, mut app) = fixture().await;
        let mut terminal = Terminal::new(TestBackend::new(48, 12)).unwrap();
        app.input = "unsent draft".into();
        let mut rx = request(
            &mut app,
            "shell",
            json!({
                "command": format!("echo FIRST {} LAST", "word ".repeat(200)),
            })
            .to_string(),
        );
        key(&mut app, KeyCode::Char('y'));
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));

        let rows = draw(&mut terminal, &mut app, &server, &backend).join("\n");
        assert!(rows.contains("[HIGH]") && rows.contains("echo FIRST") && !rows.contains("LAST"));
        let chat_offset = app.active().scroll_offset;
        let body = app.active().live.approval_view.body;
        send_mouse(&mut app, MouseEventKind::ScrollDown, body.x, body.y);
        let rows = draw(&mut terminal, &mut app, &server, &backend).join("\n");
        assert!(!rows.contains("echo FIRST") && !rows.contains("LAST"));
        key(&mut app, KeyCode::PageDown);
        let paged = draw(&mut terminal, &mut app, &server, &backend).join("\n");
        assert_ne!(paged, rows, "page down must advance the visible row range");
        key(&mut app, KeyCode::End);
        let rows = draw(&mut terminal, &mut app, &server, &backend).join("\n");
        assert!(rows.contains("LAST") && rows.contains("[n] deny"));
        key(&mut app, KeyCode::Home);
        assert!(
            draw(&mut terminal, &mut app, &server, &backend)
                .join("\n")
                .contains("echo FIRST")
        );
        key(&mut app, KeyCode::Char('a'));
        assert!(matches!(rx.try_recv(), Ok(ApprovalDecision::ApproveAll)));
        assert_eq!(app.active().scroll_offset, chat_offset);
        assert_eq!(app.input, "unsent draft");
        server.shutdown().await;
    }

    #[tokio::test]
    async fn approval_quarantines_decoded_edit_fragments_and_caps_fallback() {
        let (_instance, server, backend, mut app) = fixture().await;
        let mut terminal = Terminal::new(TestBackend::new(80, 26)).unwrap();
        let mut rx = request(
            &mut app,
            "edit_file",
            json!({
                "path": "a\nforged\u{202e}.txt",
                "edits": [
                    { "old_text": "before\n", "new_text": "\u{1b}[2Jafter\n@@ fake hunk\n" },
                    { "old_text": "old suffix", "new_text": "new suffix" },
                ],
            })
            .to_string(),
        );
        let rows = draw(&mut terminal, &mut app, &server, &backend).join("\n");
        for expected in [
            "Preview escaped for display",
            "--- a\\nforged�.txt",
            "-before",
            "+�[2Jafter",
            "+@@ fake hunk",
            "@@ -1,1 +1,1 @@ replacement 2",
            "-old suffix",
            "+new suffix",
        ] {
            assert!(rows.contains(expected), "missing {expected:?}: {rows}");
        }
        assert!(!rows.contains(['\u{202e}', '\u{1b}']));
        key(&mut app, KeyCode::Char('n'));
        assert!(matches!(rx.try_recv(), Ok(ApprovalDecision::Deny)));

        let _rx = request(
            &mut app,
            "odd\u{9b}\nname",
            format!("{}TAIL", "x".repeat(PREVIEW_CAP)),
        );
        let rows = draw(&mut terminal, &mut app, &server, &backend).join("\n");
        assert!(
            rows.contains("Tool: odd�\\nname")
                && rows.contains("escaped for display and truncated")
        );
        key(&mut app, KeyCode::End);
        let rows = draw(&mut terminal, &mut app, &server, &backend).join("\n");
        assert!(!rows.contains("TAIL"));
        server.shutdown().await;
    }
}
