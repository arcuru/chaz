//! Local picker and explicit confirmation. No slash command enters the DB.
use super::*;
use chaz_core::session::forks::Preview;
use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::Style,
    widgets::{Block, Clear, Paragraph, Wrap},
};

pub(in crate::bridge) struct Picker {
    replies: Vec<String>,
    selected: usize,
    pending: Option<u64>,
    preview: Option<Preview>,
    error: Option<String>,
    scroll: u16,
}

pub(super) fn open(app: &mut App) {
    let tab = app.active();
    let replies = tab
        .entries
        .iter()
        .zip(&tab.live.entry_ids)
        .filter_map(|(row, id)| {
            (row.entry_type == EntryType::Message
                && row.sender == tab.current_agent
                && row.routing.is_none())
            .then_some(id.as_ref())
            .flatten()
            .cloned()
        })
        .collect();
    app.selection.clear();
    app.overlay = Some(Overlay::Fork(Box::new(Picker {
        replies,
        selected: 0,
        pending: None,
        preview: None,
        error: None,
        scroll: 0,
    })));
}

impl Picker {
    pub(super) fn key(&mut self, code: KeyCode) -> Option<ChatAction> {
        if self.pending.is_some() {
            return None;
        }
        if self.preview.is_some() {
            match code {
                KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
                KeyCode::Down => self.scroll = self.scroll.saturating_add(1),
                KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(8),
                KeyCode::PageDown => self.scroll = self.scroll.saturating_add(8),
                KeyCode::Home => self.scroll = 0,
                KeyCode::Backspace => {
                    self.preview = None;
                    self.scroll = 0;
                }
                KeyCode::Enter => {
                    return self
                        .preview
                        .take()
                        .map(|preview| ChatAction::ConfirmFork(Box::new(preview)));
                }
                _ => {}
            }
            return None;
        }
        match code {
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => {
                self.selected = (self.selected + 1).min(self.replies.len().saturating_sub(1))
            }
            KeyCode::Enter => {
                return self
                    .replies
                    .get(self.selected)
                    .cloned()
                    .map(ChatAction::PreviewFork);
            }
            _ => {}
        }
        None
    }
}

pub(super) fn load_preview(app: &mut App, server: &Arc<Server>, reply: String) {
    let parent = app.active().session_db_id.clone();
    let server = server.clone();
    let ticket = operations::submit(app, false, None, async move {
        let preview = supervised::read(async move {
            server
                .registry()
                .preview_chat_fork(&parent, &reply, server.agent_index())
                .await
                .map_err(|e| e.to_string())
        })
        .await;
        Ok(operations::Effect::ForkPreview(Box::new(preview)))
    });
    if let Some(Overlay::Fork(picker)) = &mut app.overlay {
        picker.pending = ticket;
        picker.error = ticket
            .is_none()
            .then(|| "Backend unavailable or action queue full — preview not started".into());
    }
}

pub(super) fn preview_result(app: &mut App, ticket: u64, result: Result<Preview, String>) {
    if let Some(Overlay::Fork(picker)) = &mut app.overlay
        && picker.pending == Some(ticket)
    {
        picker.pending = None;
        match result {
            Ok(preview) => picker.preview = Some(preview),
            Err(error) => picker.error = Some(error),
        }
    }
}

pub(super) fn render(f: &mut ratatui::Frame, picker: &Picker, popup: Rect) {
    f.render_widget(Clear, popup);
    let block = Block::bordered()
        .title(" New chat from quoted dialogue through a reply ")
        .border_style(theme::accent());
    let inner = block.inner(popup);
    f.render_widget(block, popup);
    let parts = Layout::vertical([Constraint::Min(1), Constraint::Length(3)]).split(inner);
    let (body, footer, scroll) = if let Some(preview) = &picker.preview {
        (
            preview
                .excerpt()
                .lines()
                .map(view::content::safe_line)
                .collect::<Vec<_>>()
                .join("\n"),
            "Enter: Fork into new session\nSharing it shares this text.\nBackspace: Replies · Esc: Cancel",
            picker.scroll,
        )
    } else if picker.pending.is_some() {
        ("Checking the selected reply…".into(), "Esc: Cancel", 0)
    } else if picker.replies.is_empty() {
        (
            "No completed reply here; choose an earlier turn.".into(),
            "Esc: Cancel",
            0,
        )
    } else {
        let visible = usize::from(parts[0].height.saturating_sub(2)).max(1);
        let start = (picker.selected + 1).saturating_sub(visible);
        let mut lines = picker
            .replies
            .iter()
            .enumerate()
            .skip(start)
            .take(visible)
            .map(|(i, _)| {
                let cursor = if i == picker.selected { ">" } else { " " };
                format!("{cursor} Reply {} of {}", i + 1, picker.replies.len())
            })
            .collect::<Vec<_>>();
        if let Some(error) = &picker.error {
            lines.insert(0, view::content::safe_line(error));
        }
        (
            lines.join("\n"),
            "↑/↓: Select reply in transcript order · Enter: Preview\nEsc: Cancel",
            0,
        )
    };
    let paragraph = Paragraph::new(body)
        .style(Style::default())
        .wrap(Wrap { trim: false });
    let max_scroll = paragraph
        .line_count(parts[0].width)
        .saturating_sub(usize::from(parts[0].height));
    f.render_widget(
        paragraph.scroll((usize::from(scroll).min(max_scroll) as u16, 0)),
        parts[0],
    );
    f.render_widget(Paragraph::new(footer).wrap(Wrap { trim: false }), parts[1]);
}
