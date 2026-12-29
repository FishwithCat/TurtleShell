use std::ops::Range;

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
    preferred_column: Option<u16>,
    // Sorted, non-overlapping byte ranges in the displayed text. A literal
    // "[Pasted …]" from the user must never substitute a stored payload.
    pastes: Vec<Paste>,
}

struct Paste {
    range: Range<usize>,
    content: Content,
}

enum Content {
    Text(String),
    Image(Vec<u8>),
}

impl Draft {
    pub(super) fn edit(&mut self, key: KeyEvent) {
        self.preferred_column = None;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('j') if ctrl => self.insert("\n"),
            KeyCode::Char('u') if ctrl => *self = Draft::default(),
            KeyCode::Char('k') if ctrl => self.delete_line(),
            KeyCode::Char('a') if ctrl => self.cursor = self.line_start(),
            KeyCode::Char('e') if ctrl => self.cursor = self.line_end(),
            KeyCode::Char('b') if alt => self.move_word(KeyCode::Left),
            KeyCode::Char('f') if alt => self.move_word(KeyCode::Right),
            KeyCode::Char('b') if ctrl => self.cursor = self.previous(),
            KeyCode::Char('f') if ctrl => self.cursor = self.next(),
            KeyCode::Char(c) if !ctrl && !alt => {
                self.insert(c.encode_utf8(&mut [0; 4]));
            }
            KeyCode::Left | KeyCode::Right if ctrl || alt => self.move_word(key.code),
            KeyCode::Left => self.cursor = self.previous(),
            KeyCode::Right => self.cursor = self.next(),
            KeyCode::Home => self.cursor = self.line_start(),
            KeyCode::End => self.cursor = self.line_end(),
            KeyCode::Backspace => self.remove(self.previous(), self.cursor),
            KeyCode::Delete => self.remove(self.cursor, self.next()),
            _ => {}
        }
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i)
    }

    fn delete_line(&mut self) {
        let start = self.line_start();
        let end = self.line_end();
        if end < self.text.len() {
            self.remove(start, end + 1);
        } else {
            self.remove(start.saturating_sub(1), end);
        }
    }

    fn move_word(&mut self, direction: KeyCode) {
        // Skip separators, then cross one word. Use the outer edge of each grapheme.
        fn edge<'a>(steps: impl Iterator<Item = (usize, &'a str)>) -> Option<usize> {
            let mut target = None;
            for (offset, g) in steps {
                if g.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
                    target = Some(offset);
                } else if target.is_some() {
                    break;
                }
            }
            target
        }

        // A folded paste is a word of its own, regardless of the text on its label.
        if direction == KeyCode::Left {
            let paste = self.previous_paste();
            let steps = self.text[paste.end..self.cursor]
                .grapheme_indices(true)
                .rev();
            self.cursor = edge(steps).map_or(paste.start, |i| paste.end + i);
        } else {
            let paste = self.next_paste();
            let steps = self.text[self.cursor..paste.start]
                .grapheme_indices(true)
                .map(|(i, g)| (self.cursor + i + g.len(), g));
            self.cursor = edge(steps).unwrap_or(paste.end);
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
        self.preferred_column = None;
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

    // With no paste in the way, motion can reach the edge of the draft.
    fn previous_paste(&self) -> Range<usize> {
        let index = self.pastes.partition_point(|p| p.range.end <= self.cursor);
        self.pastes[..index]
            .last()
            .map_or(0..0, |p| p.range.clone())
    }

    fn next_paste(&self) -> Range<usize> {
        let index = self.pastes.partition_point(|p| p.range.start < self.cursor);
        let end = self.text.len();
        self.pastes.get(index).map_or(end..end, |p| p.range.clone())
    }

    fn previous(&self) -> usize {
        let paste = self.previous_paste();
        self.text[paste.end..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(paste.start, |(i, _)| paste.end + i)
    }

    fn next(&self) -> usize {
        let paste = self.next_paste();
        self.text[self.cursor..paste.start]
            .graphemes(true)
            .next()
            .map_or(paste.end, |g| self.cursor + g.len())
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

    // Byte offset, visual row and cell column for both drawing and cursor movement.
    fn positions(&self, width: u16) -> impl Iterator<Item = (usize, usize, u16)> + '_ {
        let width = if width == 0 { u16::MAX } else { width };
        let mut row = 0;
        let mut column = 0;
        self.text
            .grapheme_indices(true)
            .chain([(self.text.len(), " ")])
            .map(move |(i, g)| {
                // A hard break after a full row must not introduce a second, soft break.
                if g == "\n" {
                    let position = (i, row, column);
                    row += 1;
                    column = 0;
                    return position;
                }
                let cells = Span::raw(g).width().min(usize::from(width)) as u16;
                if cells > width - column {
                    row += 1;
                    column = 0;
                }
                let position = (i, row, column);
                column += cells;
                position
            })
    }

    pub(super) fn move_vertical(&mut self, code: KeyCode, width: u16) -> bool {
        let (_, row, column) = self
            .positions(width)
            .take_while(|&(i, _, _)| i <= self.cursor)
            .last()
            .unwrap();
        let goal = self.preferred_column.unwrap_or(column);
        let up = code == KeyCode::Up;
        let target = self
            .positions(width)
            .filter(|&(_, y, _)| if up { y < row } else { y > row })
            .filter(|&(i, _, _)| {
                // A folded paste can span several rows. Only its edges are editable.
                let index = self.pastes.partition_point(|p| p.range.end <= i);
                self.pastes.get(index).is_none_or(|p| i <= p.range.start)
            })
            .min_by_key(|&(_, y, x)| (y.abs_diff(row), x.abs_diff(goal)));
        if let Some((i, _, _)) = target {
            self.cursor = i;
            self.preferred_column = Some(goal);
            true
        } else {
            false
        }
    }

    pub(super) fn layout(&self, max_width: u16, max_height: u16) -> (Text<'_>, Position) {
        let mut rows = Vec::new();
        let mut start = 0;
        let mut cursor = (0, 0);
        for (i, row, column) in self.positions(max_width) {
            if row > rows.len() {
                let end = i - usize::from(self.text[..i].ends_with('\n'));
                rows.push((start, end));
                start = i;
            }
            if i <= self.cursor {
                cursor = (column.min(max_width.saturating_sub(1)), row);
            }
        }
        rows.push((start, self.text.len()));
        let height = usize::from(max_height);
        let offset = cursor
            .1
            .saturating_sub(height / 2)
            .min(rows.len().saturating_sub(height));
        let visible = rows
            .into_iter()
            .skip(offset)
            .take(height)
            .map(|(start, end)| self.row(start, end))
            .collect::<Vec<_>>();
        (
            Text::from(visible),
            Position::new(cursor.0, (cursor.1 - offset) as u16),
        )
    }
}
