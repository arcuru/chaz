//! Display-only projections of message Markdown and tool output.
//! Stored entries and runtime/wire serialization remain untouched.

use std::sync::LazyLock;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;
use syntect::{
    easy::HighlightLines,
    highlighting::{self, StyleModifier, Theme, ThemeItem},
    parsing::SyntaxSet,
};
use tui_markdown::{AlertKind, Options, StyleSheet};
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::theme;

/// Reuse the peer-text quarantine, but keep transcript newlines and indentation.
/// Sanitizing after decoding also neutralizes JSON-escaped terminal controls.
pub(in crate::bridge::tui) fn safe_line(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    chaz_core::security::approval_display::quarantine_capped(
        &text.replace('\t', "    "),
        usize::MAX,
    )
    .text
}

/// Fit single-line labels in a fixed cell budget without splitting a grapheme.
pub(super) fn clipped(text: &str, width: u16) -> String {
    let safe = safe_line(&text.replace(['\n', '\r'], " "));
    if safe.width() <= width as usize {
        return safe;
    }
    let mut out = String::new();
    let budget = width.saturating_sub(1) as usize;
    let mut used = 0;
    for glyph in safe.graphemes(true) {
        if used + glyph.width() > budget {
            break;
        }
        used += glyph.width();
        out.push_str(glyph);
    }
    if width > 0 {
        out.push('…');
    }
    out
}

/// Preserve source spelling for normalization/tab-only display changes. Other
/// quarantine changes must also reach the clipboard, not reveal hidden controls.
pub(super) fn copy_line(text: &str, safe: &str) -> String {
    if text.replace('\t', "    ").nfc().collect::<String>() == safe {
        text.to_owned()
    } else {
        safe.to_owned()
    }
}

/// Copy command output before Markdown can join lines or interpret values.
pub(in crate::bridge::tui) fn plain_command_text(text: &str) -> String {
    text.split('\n')
        .map(|line| copy_line(line, &safe_line(line)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A complete JSON value is a serialization boundary. Decode string values
/// once; never interpret escapes in plain text or try to repair clipped JSON.
pub(super) fn tool_output(body: &str) -> String {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return body.to_owned();
    };
    let mut output = String::new();
    write_value(&value, 0, &mut output);
    output
}

/// An indented outline, not a JSON reserialization: string values are text.
fn write_value(value: &Value, depth: usize, output: &mut String) {
    let indent = "  ".repeat(depth);
    match value {
        Value::String(text) => {
            if text.is_empty() {
                output.push_str("\"\"");
            } else {
                for (i, line) in text.split('\n').enumerate() {
                    if i > 0 {
                        output.push('\n');
                        output.push_str(&indent);
                    }
                    output.push_str(line);
                }
            }
        }
        Value::Object(fields) if !fields.is_empty() => {
            output.push_str("{\n");
            for (key, value) in fields {
                output.push_str(&format!("{indent}  {}: ", Value::String(key.clone())));
                write_value(value, depth + 1, output);
                output.push('\n');
            }
            output.push_str(&format!("{indent}}}"));
        }
        Value::Array(items) if !items.is_empty() => {
            output.push_str("[\n");
            for value in items {
                output.push_str(&format!("{indent}  "));
                write_value(value, depth + 1, output);
                output.push('\n');
            }
            output.push_str(&format!("{indent}]"));
        }
        _ => output.push_str(&value.to_string()),
    }
}

// Only the renderer's fence hook can put a literal LF in a code-block span:
// code bodies are split into lines first. Strip both markers before projection.
// Avoid tui-markdown's own highlighter, which round-trips untrusted code via ANSI.
const FENCE_MARKER: &str = "\n";

#[derive(Clone, Copy)]
struct ChazStyles(&'static theme::Palette);

impl StyleSheet for ChazStyles {
    fn heading(&self, _level: u8) -> Style {
        Style::new().fg(self.0.accent).add_modifier(Modifier::BOLD)
    }
    fn heading_marker(&self, _level: u8) -> &str {
        ""
    }
    fn code(&self) -> Style {
        Style::new().fg(self.0.accent).bg(self.0.surface)
    }
    fn code_block_fence(&self) -> &str {
        FENCE_MARKER
    }
    fn link(&self) -> Style {
        Style::new()
            .fg(self.0.accent)
            .add_modifier(Modifier::UNDERLINED)
    }
    fn blockquote(&self) -> Style {
        Style::default()
    }
    fn list_marker(&self) -> Style {
        Style::new().fg(self.0.subtle)
    }
    fn table_header(&self) -> Style {
        self.heading(1)
    }
    fn table_border(&self) -> Style {
        self.list_marker()
    }
    fn metadata_block(&self) -> Style {
        Style::new().fg(self.0.subtle)
    }
    fn math_inline(&self) -> Style {
        self.math_display().add_modifier(Modifier::ITALIC)
    }
    fn math_display(&self) -> Style {
        Style::new().fg(self.0.assistant_gutter)
    }
    fn alert(&self, kind: AlertKind) -> Style {
        Style::new().fg(match kind {
            AlertKind::Note => self.0.accent,
            AlertKind::Tip => self.0.diff_add,
            AlertKind::Important => self.0.assistant_gutter,
            AlertKind::Warning => self.0.warn,
            AlertKind::Caution => self.0.error,
        })
    }
    fn html(&self) -> Style {
        Style::default()
    }
}

static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(SyntaxSet::load_defaults_newlines);
static CODE_THEME: LazyLock<Theme> = LazyLock::new(|| {
    let mut code = Theme::default();
    // Encode semantic slots rather than RGB so ANSI colors survive syntect.
    code.settings.foreground = Some(highlighting::Color::BLACK);
    code.scopes = [
        "keyword, storage",
        "entity.name",
        "string",
        "constant",
        "comment",
    ]
    .into_iter()
    .enumerate()
    .map(|(index, scope)| ThemeItem {
        scope: scope.parse().expect("static syntax scope"),
        style: StyleModifier {
            foreground: Some(highlighting::Color {
                r: index as u8 + 1,
                ..highlighting::Color::BLACK
            }),
            ..StyleModifier::default()
        },
    })
    .collect();
    code
});

// On a cache miss, bound the total grammar input per message (including empty
// lines) and the maximum line size. Rendering and copying still keep all text.
const HIGHLIGHT_BYTES: usize = 16 * 1024;
const HIGHLIGHT_LINE_BYTES: usize = 1024;

fn fence_info<'a>(line: &'a Line<'_>, styles: ChazStyles) -> Option<&'a str> {
    if line.style != styles.code() {
        return None;
    }
    line.spans.last()?.content.strip_prefix(FENCE_MARKER)
}

fn project_line(line: Line<'_>) -> (Line<'static>, String) {
    let mut copy = String::new();
    let mut spans = Vec::with_capacity(line.spans.len() + 1);
    if !line.spans.is_empty() {
        spans.push(Span::raw("  "));
    }
    for span in line.spans {
        let safe = safe_line(&span.content);
        copy.push_str(&copy_line(&span.content, &safe));
        spans.push(Span::styled(safe, span.style));
    }
    (Line::from(spans).style(line.style), copy)
}

fn highlight_code(
    highlighter: &mut HighlightLines<'_>,
    span: &Span<'_>,
    p: &theme::Palette,
) -> Result<Option<Vec<Span<'static>>>, syntect::Error> {
    let input = format!("{}\n", span.content);
    let parts = highlighter.highlight_line(&input, &SYNTAXES)?;
    // Ratatui segments each span independently. If a grammar cuts a grapheme
    // (e.g. at a combining mark), keep this line in its intact fallback span.
    let mut boundaries = input.grapheme_indices(true).map(|(i, _)| i).peekable();
    let mut offset = 0;
    for (_, part) in &parts {
        while boundaries.peek().is_some_and(|&i| i < offset) {
            boundaries.next();
        }
        if boundaries.peek() != Some(&offset) {
            return Ok(None);
        }
        offset += part.len();
    }
    Ok(Some(
        parts
            .into_iter()
            .filter_map(|(style, part)| {
                let part = part.strip_suffix('\n').unwrap_or(part);
                let fg = match style.foreground.r {
                    1 => p.accent,
                    2 => p.tool,
                    3 => p.warn,
                    4 => p.assistant_gutter,
                    5 => p.subtle,
                    _ => p.text,
                };
                (!part.is_empty()).then(|| Span::styled(part.to_owned(), span.style.fg(fg)))
            })
            .collect(),
    ))
}

/// Library output is still untrusted display text: quarantine decoded entities,
/// link targets and code, then retain safe original spelling for clipboard use.
/// The caller's width-keyed transcript cache owns resize invalidation.
pub(super) fn markdown(content: &str, width: u16) -> Vec<(Line<'static>, String)> {
    #[cfg(test)]
    MARKDOWN_CALLS.with(|calls| calls.set(calls.get() + 1));
    markdown_with_styles(content, width, ChazStyles(theme::palette()))
}

#[cfg(test)]
thread_local! {
    pub(super) static MARKDOWN_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn markdown_with_styles(
    content: &str,
    width: u16,
    styles: ChazStyles,
) -> Vec<(Line<'static>, String)> {
    let options = Options::new(styles).table_width(width.saturating_sub(2));
    let mut lines = tui_markdown::from_str_with_options(content, &options)
        .lines
        .into_iter();
    let mut projected = Vec::with_capacity(lines.len());
    let mut budget = HIGHLIGHT_BYTES;
    while let Some(line) = lines.next() {
        let Some(info) = fence_info(&line, styles) else {
            projected.push(project_line(line));
            continue;
        };
        let token = info.split_whitespace().next().unwrap_or_default();
        let mut highlighter = None;
        if !token.is_empty() && token.len() <= 32 && budget > 0 {
            // Tabs and quarantine replacements can expand the input up to 4x.
            let cost = lines
                .as_slice()
                .iter()
                .take_while(|line| fence_info(line, styles).is_none())
                .try_fold(0usize, |total, line| {
                    let bytes = line.spans.last()?.content.len();
                    if bytes >= HIGHLIGHT_LINE_BYTES {
                        return None;
                    }
                    // Charge fixed per-line work as well as input bytes.
                    let total = total + bytes * 4 + 64;
                    (total <= budget).then_some(total)
                });
            if let Some(cost) = cost.filter(|&bytes| bytes > 0)
                && let Some(syntax) = SYNTAXES.find_syntax_by_token(token)
            {
                budget -= cost;
                highlighter = Some(HighlightLines::new(syntax, &CODE_THEME));
            }
        }
        for (index, line) in lines
            .by_ref()
            .take_while(|line| fence_info(line, styles).is_none())
            .enumerate()
        {
            let (mut display, copy) = project_line(line);
            if let Some(active) = &mut highlighter
                && let Some(code) = display.spans.last()
            {
                match highlight_code(active, code, styles.0) {
                    Ok(Some(spans)) => {
                        display.spans.pop();
                        display.spans.extend(spans);
                    }
                    Ok(None) => {}
                    Err(_) => highlighter = None,
                }
            }
            // Keep decoration on the same row only when it fits: no extra
            // wrapped rows or logical clipboard lines, even at narrow widths.
            if index == 0 && !token.is_empty() {
                let label = clipped(&token[..token.floor_char_boundary(96)], 24);
                let badge = format!("[{label}]");
                if display.width() + 2 + badge.width() <= width as usize {
                    display.spans.push(Span::raw("  "));
                    display.spans.push(Span::styled(
                        badge,
                        styles.list_marker().bg(styles.0.surface),
                    ));
                }
            }
            projected.push((display, copy));
        }
    }
    projected
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::tui::selection::{CopyText, Selection};
    use ratatui::{
        Terminal,
        backend::TestBackend,
        text::Text,
        widgets::{Paragraph, Wrap},
    };
    use unicode_width::UnicodeWidthStr;

    fn draw(input: &str, width: u16) -> (Terminal<TestBackend>, CopyText) {
        draw_with_palette(input, width, theme::palette())
    }

    fn draw_with_palette(
        input: &str,
        width: u16,
        palette: &'static theme::Palette,
    ) -> (Terminal<TestBackend>, CopyText) {
        let mut sources = CopyText::default();
        let mut row = 0;
        let text = Text::from(
            markdown_with_styles(input, width, ChazStyles(palette))
                .into_iter()
                .enumerate()
                .map(|(index, (line, copy))| {
                    sources.add(index, row, &copy, width);
                    row += Paragraph::new(line.clone())
                        .wrap(Wrap { trim: false })
                        .line_count(width);
                    line
                })
                .collect::<Vec<_>>(),
        );
        let mut terminal = Terminal::new(TestBackend::new(width, row as u16)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(
                    Paragraph::new(text)
                        .style(palette.canvas_style())
                        .wrap(Wrap { trim: false }),
                    frame.area(),
                );
            })
            .unwrap();
        (terminal, sources)
    }

    #[test]
    fn light_markdown_uses_palette_colors_in_rendered_cells() {
        static LIGHT: theme::Palette =
            theme::Palette::for_theme(chaz_core::config::TuiTheme::Light);
        let input = "---\ntitle: Demo\n---\n\n> [!WARNING]\n> Warning body\n\nMath $x$ and `code`.";
        let (terminal, _) = draw_with_palette(input, 80, &LIGHT);
        let buffer = terminal.backend().buffer();
        for (symbol, fg, bg) in [
            ("t", LIGHT.subtle, LIGHT.canvas),
            ("W", LIGHT.warn, LIGHT.canvas),
            ("$", LIGHT.assistant_gutter, LIGHT.canvas),
            ("c", LIGHT.accent, LIGHT.surface),
        ] {
            let cell = buffer
                .content
                .iter()
                .find(|cell| cell.symbol() == symbol)
                .unwrap();
            assert_eq!((cell.fg, cell.bg), (fg, bg), "{symbol}");
        }
    }

    #[test]
    fn fenced_rust_styles_and_badge_do_not_change_copy() {
        let input = "~~~rs extra info\nlet s = \"cafe\u{301}\"; /* open\n\tinside */\nlet n = 42; // \u{1b}[2J\n~~~";
        for width in [16, 48] {
            let (terminal, copy) = draw(input, width);
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer[(2, 0)].symbol(), "l");
            assert_eq!(buffer[(2, 0)].fg, theme::palette().accent);
            assert_eq!(buffer[(2, 0)].bg, theme::palette().surface);
            if width == 48 {
                assert_eq!(buffer[(10, 0)].symbol(), "\"");
                assert_eq!(buffer[(10, 0)].fg, theme::palette().warn);
                assert_eq!(buffer[(6, 1)].symbol(), "i");
                assert_eq!(buffer[(6, 1)].fg, theme::palette().subtle);
                assert_eq!(buffer[(27, 0)].symbol(), "[");
                assert_eq!(buffer[(28, 0)].symbol(), "r");
                assert_eq!(buffer[(28, 0)].fg, theme::palette().subtle);

                let mut selection = Selection::default();
                selection.viewport("test", 0, buffer.area, 0);
                assert!(selection.begin(&copy, 2, 0));
                assert_eq!(
                    selection.finish(&copy, 28, 0).as_deref(),
                    Some("let s = \"cafe\u{301}\"; /* open"),
                );
            }

            let mut selection = Selection::default();
            selection.viewport("test", 0, buffer.area, 0);
            assert!(selection.begin(&copy, 2, 0));
            assert_eq!(
                selection
                    .finish(&copy, width - 1, buffer.area.height - 1)
                    .as_deref(),
                Some("let s = \"cafe\u{301}\"; /* open\n\tinside */\nlet n = 42; // �[2J"),
            );
        }
    }

    #[test]
    fn unknown_untagged_and_over_budget_fences_keep_plain_code() {
        let long = "x".repeat(HIGHLIGHT_LINE_BYTES);
        for (info, tail) in [("not-a-syntax", ""), ("", ""), ("rs", long.as_str())] {
            let input = format!("```{info}\nlet n = 42;\n{tail}\n```");
            let (terminal, _) = draw(&input, 40);
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer[(10, 0)].symbol(), "4");
            assert_eq!(buffer[(10, 0)].fg, theme::palette().accent);
            assert_eq!(buffer[(10, 0)].bg, theme::palette().surface);
            let copies = markdown(&input, 40)
                .into_iter()
                .map(|(_, copy)| copy)
                .collect::<Vec<_>>();
            assert_eq!(copies, ["let n = 42;", tail]);
        }
    }

    #[test]
    fn command_copy_preserves_lines_and_quarantines_terminal_controls() {
        assert_eq!(
            plain_command_text("Session: literal_*\nName: cafe\u{301}\u{1b}[31m\u{202e}\n"),
            "Session: literal_*\nName: café�[31m�\n"
        );
    }

    fn screen(input: &str, width: u16) -> String {
        let (terminal, _) = draw(input, width);
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                let mut row = String::new();
                let mut x = 0;
                while x < width {
                    let symbol = buffer[(x, y)].symbol();
                    row.push_str(symbol);
                    x += symbol.width().max(1) as u16;
                }
                row.trim_end().to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn library_output_is_quarantined_for_display_and_copy() {
        for cell in [
            "&#27;[2J",
            "&#10;next",
            "&#9;tab",
            "[link](a&#27;b)",
            "[link](a&#x202e;b)",
            "`a\tb`",
            "a\u{1b}[31m",
        ] {
            let input = format!("| Head | Other |\n|---|---|\n| {cell} | END |");
            for width in [12, 24, 80] {
                let display = screen(&input, width);
                assert!(!display.chars().any(|c| c.is_control() && c != '\n'));
                assert!(!display.contains('\u{202e}'));
                let copy = markdown(&input, width)
                    .into_iter()
                    .map(|(_, copy)| copy)
                    .collect::<Vec<_>>()
                    .join("\n");
                if width == 80 {
                    assert!(copy.contains("END"), "{cell:?}: {copy:?}");
                }
                assert!(
                    !copy
                        .chars()
                        .any(|c| c.is_control() && c != '\n' && c != '\t')
                );
                assert!(!copy.contains('\u{202e}'));
            }
        }
        // Outside tables the final projection still quarantines decoded text,
        // code and link destinations, not just the raw Markdown source.
        let display = screen("safe &#27;[2J [link](a&#x202e;b) `a\u{1b}b`", 80);
        assert!(
            display.contains("�[2J") && display.contains("a�b"),
            "{display}"
        );
    }
}
