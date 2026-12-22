//! Visual layout of the chat composer. Cursor offsets in `App` remain UTF-8
//! byte boundaries; the terminal coordinates are measured in display cells.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub(super) struct Composer {
    pub lines: Vec<String>,
    pub cursor_row: usize,
    pub cursor_col: u16,
}

pub(super) fn draft(
    input: &str,
    cursor: usize,
    paste: &super::super::paste::Paste,
    width: u16,
) -> Composer {
    match paste.project(input, cursor) {
        Some((display, cursor)) => layout(&display, cursor, width),
        None => layout(input, cursor, width),
    }
}

fn layout(input: &str, cursor: usize, width: u16) -> Composer {
    let width = width.max(1) as usize;
    let mut lines = vec![String::new()];
    let (mut row, mut col) = (0, 0);
    let mut position = None;
    for (offset, grapheme) in input.grapheme_indices(true) {
        if matches!(grapheme, "\n" | "\r\n") {
            if offset == cursor {
                position = Some((row, col));
            }
            lines.push(String::new());
            row += 1;
            col = 0;
            continue;
        }
        // Terminal control bytes are never rendered verbatim. Keep the draft
        // unchanged so the display projection cannot change what is sent.
        let escaped;
        let grapheme = if grapheme.chars().any(char::is_control) {
            escaped = super::content::safe_line(grapheme);
            escaped.as_str()
        } else {
            grapheme
        };
        let cells = UnicodeWidthStr::width(grapheme);
        if col > 0 && col + cells > width {
            lines.push(String::new());
            row += 1;
            col = 0;
        }
        if offset == cursor {
            position = Some((row, col));
        }
        lines[row].push_str(grapheme);
        col += cells;
    }
    if cursor == input.len() {
        if col >= width {
            lines.push(String::new());
            row += 1;
            col = 0;
        }
        position = Some((row, col));
    }
    let (cursor_row, cursor_col) = position.unwrap_or((row, col));
    Composer {
        lines,
        cursor_row,
        cursor_col: cursor_col.min(width - 1) as u16,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_line_and_resize() {
        let input = "abcdefghij";
        let at_ten = layout(input, 7, 4);
        assert_eq!(at_ten.lines, ["abcd", "efgh", "ij"]);
        assert_eq!((at_ten.cursor_row, at_ten.cursor_col), (1, 3));
        let resized = layout(input, input.len(), 5);
        assert_eq!(resized.lines, ["abcde", "fghij", ""]);
        assert_eq!((resized.cursor_row, resized.cursor_col), (2, 0));
    }

    #[test]
    fn multiline_and_edit_boundary() {
        let input = "abcd\néf";
        let before_newline = layout(input, 4, 4);
        assert_eq!(before_newline.lines, ["abcd", "éf"]);
        assert_eq!(
            (before_newline.cursor_row, before_newline.cursor_col),
            (0, 3)
        );
        let after_newline = layout(input, 5, 4);
        assert_eq!((after_newline.cursor_row, after_newline.cursor_col), (1, 0));
        assert_eq!(layout("abc\néf", 3, 4).lines, ["abc", "éf"]);
    }

    #[test]
    fn unicode_cells_and_grapheme_cursor() {
        let input = "a界e\u{301}👍🏽z";
        let before_emoji = input.find('👍').unwrap();
        let at_emoji = layout(input, before_emoji, 4);
        assert_eq!(at_emoji.lines, ["a界e\u{301}", "👍🏽z"]);
        assert_eq!((at_emoji.cursor_row, at_emoji.cursor_col), (1, 0));
        let after_emoji = before_emoji + "👍🏽".len();
        let at_z = layout(input, after_emoji, 4);
        assert_eq!((at_z.cursor_row, at_z.cursor_col), (1, 2));
    }
}
pub(super) fn file_popup(
    f: &mut ratatui::Frame,
    app: &mut super::super::App,
    top: u16,
    input: ratatui::layout::Rect,
) {
    use super::super::{ClickRegion, ClickTarget, theme};
    use ratatui::{
        layout::Rect,
        text::Line,
        widgets::{Block, Paragraph},
    };

    let rows = app.files.rows();
    let available = input.y.saturating_sub(top);
    if available == 0 || input.width == 0 {
        return;
    }
    if available < 3 || rows.is_empty() {
        let area = Rect::new(input.x, input.y - 1, input.width, 1);
        theme::clear_surface(f, area);
        let label = rows
            .get(app.files.selected)
            .copied()
            .unwrap_or_else(|| app.files.status());
        f.render_widget(
            Paragraph::new(super::content::clipped(label, area.width)).style(theme::dim()),
            area,
        );
        if !rows.is_empty() {
            app.click_regions.push(ClickRegion {
                x: area.x,
                y: area.y,
                w: area.width,
                h: 1,
                target: ClickTarget::FileSelect(app.files.selected),
            });
        }
        return;
    }
    let visible = rows.len().min(usize::from(available - 2));
    let start = app.files.selected.saturating_sub(visible - 1);
    let height = visible as u16 + 2;
    let area = Rect::new(input.x, input.y - height, input.width, height);
    theme::clear_surface(f, area);
    let block = Block::bordered()
        .border_style(theme::border())
        .title(format!(
            " {} · ↑↓ select · Tab insert · Esc dismiss ",
            app.files.status()
        ));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let lines: Vec<_> = rows
        .iter()
        .enumerate()
        .skip(start)
        .take(visible)
        .map(|(i, path)| {
            let selected = i == app.files.selected;
            let marker = if selected { "▸ " } else { "  " };
            Line::styled(
                super::content::clipped(&format!("{marker}{path}"), inner.width),
                if selected {
                    theme::accent()
                } else {
                    theme::dim()
                },
            )
        })
        .collect();
    f.render_widget(Paragraph::new(lines), inner);
    for row in 0..visible {
        app.click_regions.push(ClickRegion {
            x: inner.x,
            y: inner.y + row as u16,
            w: inner.width,
            h: 1,
            target: ClickTarget::FileSelect(start + row),
        });
    }
}
