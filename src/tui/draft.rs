use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    layout::Position,
    style::Stylize,
    text::{Line, Span, Text},
};
use unicode_segmentation::UnicodeSegmentation;

use super::{T, plain_text};
use crate::session::Input;

#[derive(Default)]
pub(super) struct Draft {
    pub(super) text: String,
    pub(super) cursor: usize,
    // Sorted, non-overlapping byte ranges in the displayed text. A literal
    // "[Pasted …]" from the user must never substitute a stored payload.
    pastes: Vec<Paste>,
}

struct Paste {
    range: std::ops::Range<usize>,
    content: Content,
}

enum Content {
    Text(String),
    Image(Vec<u8>),
}

impl Draft {
    pub(super) fn edit(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('j') if ctrl => self.insert("\n"),
            KeyCode::Char('u') if ctrl => *self = Draft::default(),
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.insert(c.encode_utf8(&mut [0; 4]));
            }
            KeyCode::Left => self.cursor = self.previous(),
            KeyCode::Right => self.cursor = self.next(),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.len(),
            KeyCode::Backspace => self.remove(self.previous(), self.cursor),
            KeyCode::Delete => self.remove(self.cursor, self.next()),
            _ => {}
        }
    }

    pub(super) fn paste(&mut self, text: String) {
        let text = if text.contains('\r') {
            text.replace("\r\n", "\n").replace('\r', "\n")
        } else {
            text
        };
        let lines = text.lines().count();
        let label = if lines >= 10 {
            format!("[Pasted {lines} lines]")
        } else {
            let chars = text.chars().count();
            if chars < 2000 {
                return self.insert(&text);
            }
            format!("[Pasted {chars} chars]")
        };
        self.insert_paste(&label, Content::Text(text));
    }

    pub(super) fn paste_image(&mut self, png: Vec<u8>) {
        self.insert_paste("[Image]", Content::Image(png));
    }

    fn insert_paste(&mut self, label: &str, content: Content) {
        let start = self.cursor;
        let index = self.pastes.partition_point(|p| p.range.start < start);
        self.insert(label);
        self.pastes.insert(
            index,
            Paste {
                range: start..self.cursor,
                content,
            },
        );
    }

    pub(super) fn expanded(&self) -> Vec<Input<'_>> {
        let mut parts = Vec::new();
        let mut text = String::new();
        let mut start = 0;
        for paste in &self.pastes {
            text.push_str(&self.text[start..paste.range.start]);
            match &paste.content {
                Content::Text(original) => text.push_str(original),
                Content::Image(png) => {
                    if !text.is_empty() {
                        parts.push(Input::Text(std::mem::take(&mut text)));
                    }
                    parts.push(Input::Image(png));
                }
            }
            start = paste.range.end;
        }
        text.push_str(&self.text[start..]);
        if !text.is_empty() {
            parts.push(Input::Text(text));
        }
        parts
    }

    pub(super) fn insert(&mut self, text: &str) {
        for p in &mut self.pastes {
            if p.range.start >= self.cursor {
                p.range.start += text.len();
                p.range.end += text.len();
            }
        }
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    fn remove(&mut self, start: usize, end: usize) {
        self.pastes.retain_mut(|p| {
            if p.range.start >= end {
                p.range.start -= end - start;
                p.range.end -= end - start;
                return true;
            }
            p.range.end <= start
        });
        self.text.drain(start..end);
        self.cursor = start;
    }

    fn previous(&self) -> usize {
        let mut start = 0;
        if let Some(p) = self
            .pastes
            .iter()
            .rev()
            .find(|p| p.range.end <= self.cursor)
        {
            if p.range.end == self.cursor {
                return p.range.start;
            }
            start = p.range.end;
        }
        start
            + self.text[start..self.cursor]
                .grapheme_indices(true)
                .next_back()
                .map_or(0, |(i, _)| i)
    }

    fn next(&self) -> usize {
        let mut end = self.text.len();
        if let Some(p) = self.pastes.iter().find(|p| p.range.start >= self.cursor) {
            if p.range.start == self.cursor {
                return p.range.end;
            }
            end = p.range.start;
        }
        self.cursor
            + self.text[self.cursor..end]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }

    fn row(&self, start: usize, end: usize) -> Line<'_> {
        let mut line = Line::default();
        let mut pos = start;
        for paste in self
            .pastes
            .iter()
            .filter(|p| p.range.start < end && p.range.end > start)
        {
            let left = paste.range.start.max(start);
            if pos < left {
                line.push_span(plain_text(&self.text[pos..left]));
            }
            pos = paste.range.end.min(end);
            line.push_span(plain_text(&self.text[left..pos]).fg(T.accent).bold());
        }
        if pos < end {
            line.push_span(plain_text(&self.text[pos..end]));
        }
        line
    }

    pub(super) fn layout(&self, max_width: u16, max_height: u16) -> (Text<'_>, Position) {
        // Wrap at grapheme boundaries so the cursor tracks wide characters and pasted lines.
        let mut rows = Vec::new();
        let mut start = 0;
        let mut column = 0;
        let mut cursor = (0, 0);
        for (i, g) in self
            .text
            .grapheme_indices(true)
            .chain([(self.text.len(), " ")])
        {
            let width = Span::raw(g).width() as u16;
            if column + width > max_width {
                rows.push(self.row(start, i));
                start = i;
                column = 0;
            }
            if i <= self.cursor {
                cursor = (column, rows.len());
            }
            if g == "\n" {
                rows.push(self.row(start, i));
                start = i + 1;
                column = 0;
            } else {
                column += width;
            }
        }
        rows.push(self.row(start, self.text.len()));
        let offset = (cursor.1 + 1).saturating_sub(max_height as usize);
        let mut visible = rows.split_off(offset);
        visible.truncate(max_height as usize);
        (
            Text::from(visible),
            Position::new(cursor.0, (cursor.1 - offset) as u16),
        )
    }
}
