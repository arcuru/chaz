//! Display-only projection of the active tab's latest checklist.

use chaz_core::session::steps::{Step, StepStatus};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

use super::{content, theme};

pub(super) fn height(steps: &[Step], collapsed: bool, area: Rect, reserved: u16) -> u16 {
    if steps.is_empty() || area.width < 12 {
        return 0;
    }
    let wanted = if collapsed { 1 } else { 1 + steps.len() as u16 };
    wanted
        .min(area.height.saturating_sub(reserved))
        .min(area.height / 3)
}

fn marker(status: StepStatus) -> (&'static str, Style) {
    match status {
        StepStatus::Pending => ("○", theme::dim()),
        StepStatus::InProgress => ("▸", Style::default().fg(theme::ACCENT)),
        StepStatus::Done => ("✓", Style::default().fg(theme::SYSTEM)),
        StepStatus::Skipped => ("–", theme::dim()),
        StepStatus::Failed => ("×", Style::default().fg(theme::ERROR)),
    }
}

pub(super) fn render(f: &mut ratatui::Frame, area: Rect, steps: &[Step]) {
    if area.is_empty() || steps.is_empty() {
        return;
    }
    let done = steps
        .iter()
        .filter(|step| step.status == StepStatus::Done)
        .count();
    let shown = usize::from(area.height - 1).min(steps.len());
    let mut header = format!(" Steps {done}/{} · F3", steps.len());
    if let Some(active) = steps[shown..]
        .iter()
        .find(|s| s.status == StepStatus::InProgress)
    {
        header.push_str(" · ▸ ");
        header.push_str(&content::clipped(
            &active.title,
            area.width.saturating_sub(header.width() as u16),
        ));
    } else if shown > 0 && shown < steps.len() {
        header.push_str(&format!(" · +{} more", steps.len() - shown));
    }
    let mut lines = vec![Line::styled(header, theme::text_on_bar())];
    lines.extend(steps[..shown].iter().map(|step| {
        let (symbol, style) = marker(step.status);
        Line::from(vec![
            Span::styled(format!("  {symbol} "), style),
            Span::styled(
                content::clipped(&step.title, area.width.saturating_sub(4)),
                style,
            ),
        ])
    }));
    f.render_widget(Paragraph::new(lines), area);
}

#[cfg(test)]
mod tests {
    use super::super::{
        transcript_tests::{app_with, entry, rows},
        ui_chat,
    };
    use super::*;
    use crate::bridge::tui::{App, input};
    use chaz_core::session::EntryType;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{Terminal, backend::TestBackend};

    fn draw(app: &mut App, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| ui_chat(f, app, &[])).unwrap();
        rows(&terminal, 0, height)
    }

    #[tokio::test]
    async fn checklist_panel_collapses_and_quarantines_titles() {
        let (_instance, mut app) =
            app_with(vec![entry("user", "Transcript", EntryType::Message)]).await;
        app.input = "draft".into();
        app.cursor = app.input.len();
        assert!(!draw(&mut app, 60, 18).join("\n").contains("Steps"));
        app.active_mut().live.steps = vec![
            Step {
                title: "Read sources".into(),
                status: StepStatus::Done,
            },
            Step {
                title: "\x1b[31mRun tests\x1b[0m\u{202e}\nnow".into(),
                status: StepStatus::InProgress,
            },
        ];
        let expanded = draw(&mut app, 60, 18);
        let row = |needle: &str| {
            expanded
                .iter()
                .position(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("missing {needle:?} in:\n{}", expanded.join("\n")))
        };
        assert!(row("Transcript") < row("Steps 1/2"));
        assert!(row("Steps 1/2") < row("✓ Read sources"));
        // Quarantine neutralizes the escape introducer and bidi override, not
        // the visible text following the introducer; LF becomes a space here.
        let safe = "▸ �[31mRun tests�[0m� now";
        assert!(row("✓ Read sources") < row(safe));
        assert!(row(safe) < row("draft"));
        assert!(!expanded.join("\n").contains(['\x1b', '\u{202e}']));

        let rev = app.active().live.transcript_rev;
        input::handle_chat_key(&mut app, KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE));
        let collapsed = draw(&mut app, 60, 18).join("\n");
        assert!(collapsed.contains(&format!("Steps 1/2 · F3 · {safe}")));
        assert!(!collapsed.contains("Read sources"));
        assert_eq!(app.active().live.transcript_rev, rev);
        assert_eq!(app.input, "draft");
        assert!(!draw(&mut app, 10, 18).join("\n").contains("Steps"));
        let short = draw(&mut app, 60, 8).join("\n");
        assert!(!short.contains("Steps"));
        assert!(short.contains("draft"));
    }
}
