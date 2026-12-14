//! A fold is a display range over the real draft, never a placeholder in it.
use std::{fmt::Write, ops::Range};

use crossterm::event::{KeyCode, KeyEvent};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Default)]
pub(super) struct Paste {
    folds: Vec<Fold>,
    // A slash supplied by the clipboard at the start of a draft is message text.
    literal_slash: Option<usize>,
}

struct Fold {
    range: Range<usize>,
    lines: usize,
}

impl Paste {
    pub fn literal(&self) -> bool {
        self.literal_slash == Some(0)
    }

    pub fn intersects(&self, range: &Range<usize>) -> bool {
        self.folds
            .iter()
            .any(|f| f.range.start < range.end && range.start < f.range.end)
    }

    pub fn insert(&mut self, input: &mut String, cursor: &mut usize, text: &str) {
        if text.is_empty() {
            return;
        }
        self.replace(*cursor..*cursor, text.len());
        if *cursor == 0 && text.starts_with('/') {
            self.literal_slash = Some(0);
        }
        let lines = 1 + text.bytes().filter(|&b| b == b'\n').count();
        if text.len() >= 512 || lines >= 6 {
            let i = self.folds.partition_point(|f| f.range.start < *cursor);
            self.folds.insert(
                i,
                Fold {
                    range: *cursor..*cursor + text.len(),
                    lines,
                },
            );
        }
        input.insert_str(*cursor, text);
        *cursor += text.len();
    }

    /// Keep remaining folds anchored across a byte-range replacement.
    pub fn replace(&mut self, range: Range<usize>, len: usize) {
        let shift = |i| i - (range.end - range.start) + len;
        self.literal_slash = self.literal_slash.and_then(|i| {
            if i < range.start {
                Some(i)
            } else if i >= range.end {
                Some(shift(i))
            } else {
                None
            }
        });
        self.folds.retain_mut(|fold| {
            if fold.range.end <= range.start {
                true
            } else if fold.range.start >= range.end {
                fold.range = shift(fold.range.start)..shift(fold.range.end);
                true
            } else {
                false
            }
        });
    }

    pub fn edit(&mut self, input: &mut String, cursor: &mut usize, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::F(3) if !self.folds.is_empty() => {
                self.folds.clear();
                return true;
            }
            KeyCode::Backspace if !self.folds.is_empty() => {
                let previous = input[..*cursor]
                    .grapheme_indices(true)
                    .next_back()
                    .map_or(0, |(i, _)| i);
                if let Some(i) = self
                    .folds
                    .iter()
                    .position(|f| f.range.end > previous && f.range.start < *cursor)
                {
                    self.folds.remove(i);
                    return true;
                }
            }
            KeyCode::Left | KeyCode::Right => {
                if let Some(fold) = self.folds.iter().find(|f| {
                    (key.code == KeyCode::Left && f.range.end == *cursor)
                        || (key.code == KeyCode::Right && f.range.start == *cursor)
                }) {
                    *cursor = if key.code == KeyCode::Left {
                        fold.range.start
                    } else {
                        fold.range.end
                    };
                    return true;
                }
            }
            _ => {}
        }
        let (before, len) = (*cursor, input.len());
        if !super::input::edit_text(input, cursor, key) {
            return false;
        }
        if input.len() > len {
            self.replace(before..before, input.len() - len);
        } else if input.len() < len {
            self.replace(*cursor..before, 0);
        } else if let Some(fold) = self
            .folds
            .iter()
            .find(|f| f.range.start < *cursor && *cursor < f.range.end)
        {
            *cursor = if key.code == KeyCode::Left {
                fold.range.start
            } else {
                fold.range.end
            };
        }
        true
    }

    /// Copy only visible draft pieces; the hidden bytes aren't shaped or wrapped.
    pub fn project(&self, input: &str, cursor: usize) -> Option<(String, usize)> {
        if self.folds.is_empty() {
            return None;
        }
        let mut display = String::new();
        let mut projected = None;
        let mut last = 0;
        for fold in &self.folds {
            if projected.is_none() && cursor <= fold.range.start {
                projected = Some(display.len() + cursor - last);
            }
            display.push_str(&input[last..fold.range.start]);
            let _ = write!(display, "[Pasted {} lines · F3 expand]", fold.lines);
            if projected.is_none() && cursor <= fold.range.end {
                projected = Some(display.len());
            }
            last = fold.range.end;
        }
        let cursor = projected.unwrap_or_else(|| display.len() + cursor - last);
        display.push_str(&input[last..]);
        Some((display, cursor))
    }
}
