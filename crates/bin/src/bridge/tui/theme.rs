//! Configured at startup; the native palette can cycle this process-local selection.

use std::sync::atomic::{AtomicU8, Ordering};

use chaz_core::config::TuiTheme;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::{Block, Clear},
};

pub(super) struct Palette {
    pub canvas: Color,
    pub surface: Color,
    pub text: Color,
    pub subtle: Color,
    pub border: Color,
    pub user_gutter: Color,
    pub assistant_gutter: Color,
    pub tool: Color,
    pub diff_add: Color,
    pub diff_del: Color,
    pub warn: Color,
    pub error: Color,
    pub accent: Color,
    pub selected_fg: Color,
    pub selected_bg: Color,
}

const DARK: Palette = Palette {
    canvas: Color::Rgb(22, 24, 29),
    surface: Color::Rgb(32, 36, 44),
    text: Color::Rgb(223, 226, 233),
    subtle: Color::Rgb(158, 166, 180),
    border: Color::Rgb(102, 111, 127),
    user_gutter: Color::Rgb(139, 185, 199),
    assistant_gutter: Color::Rgb(188, 167, 212),
    tool: Color::Rgb(151, 172, 198),
    diff_add: Color::Rgb(142, 191, 154),
    diff_del: Color::Rgb(221, 151, 157),
    warn: Color::Rgb(218, 181, 123),
    error: Color::Rgb(242, 145, 154),
    accent: Color::Rgb(146, 184, 230),
    selected_fg: Color::Rgb(22, 29, 40),
    selected_bg: Color::Rgb(166, 192, 222),
};

const LIGHT: Palette = Palette {
    canvas: Color::Rgb(248, 249, 252),
    surface: Color::Rgb(232, 236, 243),
    text: Color::Rgb(34, 41, 53),
    subtle: Color::Rgb(81, 92, 111),
    border: Color::Rgb(124, 134, 152),
    user_gutter: Color::Rgb(34, 98, 117),
    assistant_gutter: Color::Rgb(110, 73, 143),
    tool: Color::Rgb(66, 93, 126),
    diff_add: Color::Rgb(41, 104, 64),
    diff_del: Color::Rgb(150, 62, 71),
    warn: Color::Rgb(125, 81, 26),
    error: Color::Rgb(157, 42, 55),
    accent: Color::Rgb(46, 86, 142),
    selected_fg: Color::Rgb(250, 251, 253),
    selected_bg: Color::Rgb(57, 82, 119),
};

// Leave unaccented text and backgrounds up to the terminal in ANSI mode.
const ANSI: Palette = Palette {
    canvas: Color::Reset,
    surface: Color::Reset,
    text: Color::Reset,
    subtle: Color::DarkGray,
    border: Color::DarkGray,
    user_gutter: Color::Cyan,
    assistant_gutter: Color::Magenta,
    tool: Color::Blue,
    diff_add: Color::Green,
    diff_del: Color::Red,
    warn: Color::Yellow,
    error: Color::LightRed,
    accent: Color::Cyan,
    selected_fg: Color::Black,
    selected_bg: Color::Cyan,
};

impl Palette {
    pub(super) const fn for_theme(theme: TuiTheme) -> &'static Self {
        match theme {
            TuiTheme::Dark => &DARK,
            TuiTheme::Light => &LIGHT,
            TuiTheme::Ansi => &ANSI,
        }
    }

    pub(super) fn canvas_style(&self) -> Style {
        Style::default().fg(self.text).bg(self.canvas)
    }

    fn surface_style(&self) -> Style {
        Style::default().fg(self.text).bg(self.surface)
    }

    fn selected_style(&self) -> Style {
        Style::default()
            .fg(self.selected_fg)
            .bg(self.selected_bg)
            .add_modifier(Modifier::BOLD)
    }

    fn diff_add_style(&self) -> Style {
        Style::default().fg(self.diff_add)
    }

    fn diff_del_style(&self) -> Style {
        Style::default().fg(self.diff_del)
    }
}

const THEMES: [TuiTheme; 3] = [TuiTheme::Dark, TuiTheme::Light, TuiTheme::Ansi];
static THEME: AtomicU8 = AtomicU8::new(u8::MAX);

pub(super) fn initialize(theme: TuiTheme) -> anyhow::Result<()> {
    THEME
        .compare_exchange(
            u8::MAX,
            THEMES
                .iter()
                .position(|&candidate| candidate == theme)
                .expect("configured theme has a palette") as u8,
            Ordering::Relaxed,
            Ordering::Relaxed,
        )
        .map(|_| ())
        .map_err(|_| anyhow::anyhow!("TUI theme is already initialized"))
}

pub(super) fn current() -> TuiTheme {
    #[cfg(test)]
    if let Some(theme) = TEST_THEME.get() {
        return theme;
    }
    THEMES
        .get(usize::from(THEME.load(Ordering::Relaxed)))
        .copied()
        .unwrap_or_default()
}

pub(super) fn palette() -> &'static Palette {
    Palette::for_theme(current())
}

#[cfg(test)]
thread_local! {
    static TEST_THEME: std::cell::Cell<Option<TuiTheme>> = const { std::cell::Cell::new(None) };
}

/// Override the palette only for a synchronous test draw on this thread.
#[cfg(test)]
pub(super) fn with_test_theme(theme: TuiTheme, draw: impl FnOnce()) {
    struct Reset(Option<TuiTheme>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_THEME.set(self.0);
        }
    }
    let _reset = Reset(TEST_THEME.replace(Some(theme)));
    draw();
}

pub(super) fn cycle() {
    let current = usize::from(THEME.load(Ordering::Relaxed));
    THEME.store(((current + 1) % THEMES.len()) as u8, Ordering::Relaxed);
}

pub(super) fn paint_canvas(f: &mut Frame) {
    f.render_widget(Block::default().style(palette().canvas_style()), f.area());
}

/// Erase the covered widgets and give the popup its own base colors.
pub(super) fn clear_surface(f: &mut Frame, area: Rect) {
    f.render_widget(Clear, area);
    f.render_widget(Block::default().style(text_on_bar()), area);
}

pub(super) fn text() -> Style {
    Style::default().fg(palette().text)
}

pub(super) fn dim() -> Style {
    Style::default().fg(palette().subtle)
}

pub(super) fn border() -> Style {
    Style::default().fg(palette().border)
}

pub(super) fn accent() -> Style {
    Style::default().fg(palette().accent)
}

pub(super) fn accent_bold() -> Style {
    accent().add_modifier(Modifier::BOLD)
}

pub(super) fn warn() -> Style {
    Style::default().fg(palette().warn)
}

pub(super) fn error() -> Style {
    Style::default().fg(palette().error)
}

pub(super) fn selected() -> Style {
    palette().selected_style()
}

pub(super) fn diff_add() -> Style {
    palette().diff_add_style()
}

pub(super) fn diff_del() -> Style {
    palette().diff_del_style()
}

/// Surface background only (no foreground set).
pub(super) fn bar() -> Style {
    Style::default().bg(palette().surface)
}

pub(super) fn dim_on_bar() -> Style {
    dim().bg(palette().surface)
}

pub(super) fn text_on_bar() -> Style {
    palette().surface_style()
}

#[cfg(test)]
mod tests {
    use ratatui::{
        Terminal,
        backend::TestBackend,
        text::{Line, Span},
        widgets::Paragraph,
    };

    use super::*;

    #[test]
    fn preset_styles_reach_rendered_cells() {
        for theme in [TuiTheme::Dark, TuiTheme::Light, TuiTheme::Ansi] {
            let p = Palette::for_theme(theme);
            let mut terminal = Terminal::new(TestBackend::new(5, 2)).unwrap();
            terminal
                .draw(|f| {
                    f.render_widget(Block::default().style(p.canvas_style()), f.area());
                    f.render_widget(
                        Paragraph::new(Line::from(vec![
                            Span::raw("x"),
                            Span::styled("*", p.selected_style()),
                            Span::styled("+", p.diff_add_style()),
                            Span::styled("-", p.diff_del_style()),
                        ]))
                        .style(p.surface_style()),
                        Rect::new(0, 1, 5, 1),
                    );
                })
                .unwrap();
            let buf = terminal.backend().buffer();
            assert_eq!((buf[(0, 0)].fg, buf[(0, 0)].bg), (p.text, p.canvas));
            assert_eq!((buf[(0, 1)].fg, buf[(0, 1)].bg), (p.text, p.surface));
            let selected = &buf[(1, 1)];
            assert_eq!((selected.fg, selected.bg), (p.selected_fg, p.selected_bg));
            assert_ne!(selected.fg, selected.bg);
            assert!(selected.modifier.contains(Modifier::BOLD));
            assert_eq!((buf[(2, 1)].fg, buf[(2, 1)].bg), (p.diff_add, p.surface));
            assert_eq!((buf[(3, 1)].fg, buf[(3, 1)].bg), (p.diff_del, p.surface));
            assert_ne!(p.diff_add, p.diff_del);

            match theme {
                TuiTheme::Dark => assert!(luminance(buf[(0, 0)].bg) < 0.1),
                TuiTheme::Light => assert!(luminance(buf[(0, 0)].bg) > 0.8),
                TuiTheme::Ansi => {
                    assert_eq!(
                        (buf[(0, 0)].fg, buf[(0, 0)].bg),
                        (Color::Reset, Color::Reset)
                    );
                    assert_eq!((selected.fg, selected.bg), (Color::Black, Color::Cyan));
                    continue;
                }
            }
            let (fg, bg) = (luminance(selected.fg), luminance(selected.bg));
            assert!((fg.max(bg) + 0.05) / (fg.min(bg) + 0.05) >= 4.5);
        }
    }

    fn luminance(color: Color) -> f64 {
        let Color::Rgb(r, g, b) = color else {
            panic!("expected RGB, got {color:?}");
        };
        fn linear(channel: u8) -> f64 {
            let s = f64::from(channel) / 255.0;
            if s <= 0.04045 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
    }
}
