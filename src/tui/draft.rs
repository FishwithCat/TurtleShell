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
    range: std::ops::Range<usize>,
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
        match key.code {
            KeyCode::Char('j') if ctrl => self.insert("\n"),
            KeyCode::Char('u') if ctrl => *self = Draft::default(),
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.insert(c.encode_utf8(&mut [0; 4]));
            }
            KeyCode::Left => self.cursor = self.previous(),
            KeyCode::Right => self.cursor = self.next(),
            KeyCode::Home => {
                self.cursor = self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
            }
            KeyCode::End => {
                self.cursor += self.text[self.cursor..]
                    .find('\n')
                    .unwrap_or(self.text.len() - self.cursor);
            }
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
