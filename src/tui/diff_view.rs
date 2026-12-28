use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Position, Rect},
    style::Stylize,
    text::Line,
    widgets::{Paragraph, Wrap},
};
use similar::{DiffTag, TextDiff};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::plain_text;
use super::theme::{self, THEME as T};
use crate::diff::{Compact, FileDiff, FileStatus, Report, Row};

const GUTTER: u16 = 8;
const MIN_CODE_WIDTH: u16 = 80;
const BOTH_LINE_NUMBERS: u16 = 56;
const MAX_ALIGNED_PATH: usize = 48;
const DIFF_TITLE: &str = " Git diff";

#[derive(Default)]
enum Scan {
    #[default]
    Hidden,
    Ready,
    Failed(String),
}

#[derive(Clone, Copy, Default)]
struct Source {
    row: usize,
    after: bool,
    byte: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Added,
    Unified,
    Split,
    Single,
}

impl Mode {
    fn for_file(file: &FileDiff, width: u16) -> Self {
        match file.status {
            FileStatus::Added => Self::Added,
            FileStatus::Modified | FileStatus::Renamed(_)
                if matches!(file.rows.first(), Some(Row::Lines { .. })) =>
            {
                // One column separates the two panes.
                if width > 2 * (GUTTER + MIN_CODE_WIDTH) {
                    Self::Split
                } else {
                    Self::Unified
                }
            }
            _ => Self::Single,
        }
    }
}

struct FileLayout {
    start: usize,
    mode: Mode,
    // Index visual rows only for unified diffs and added files with long lines.
    wrapped: Vec<Source>,
    full: bool,
}

impl FileLayout {
    fn compact<'a>(&self, file: &'a FileDiff) -> Option<&'a Compact> {
        file.compact.as_ref().filter(|_| !self.full)
    }

    fn row_count(&self, file: &FileDiff) -> usize {
        self.compact(file).map_or(file.rows.len(), Compact::len)
    }

    fn height(&self, file: &FileDiff) -> usize {
        if self.wrapped.is_empty() {
            self.row_count(file)
        } else {
            self.wrapped.len()
        }
    }

    fn width(&self, file: &FileDiff) -> u16 {
        self.compact(file)
            .map_or(file.width, |compact| compact.width)
    }

    fn row<'a>(&self, file: &'a FileDiff, offset: usize) -> &'a Row {
        match self.compact(file) {
            Some(compact) => compact.row(&file.rows, offset),
            None => &file.rows[offset],
        }
    }

    fn source(&self, offset: usize) -> Source {
        self.wrapped.get(offset).copied().unwrap_or(Source {
            row: offset,
            ..Source::default()
        })
    }

    fn offset(&self, source: Source) -> usize {
        if self.wrapped.is_empty() {
            return source.row;
        }
        // Replacements are grouped by sign, so row indices need not be sorted.
        let mut first = None;
        for (i, pos) in self.wrapped.iter().enumerate() {
            if pos.row != source.row {
                continue;
            }
            first.get_or_insert(i);
            if pos.after == source.after {
                let continuation = self.wrapped[i + 1..]
                    .iter()
                    .take_while(|p| {
                        p.row == pos.row && p.after == pos.after && p.byte <= source.byte
                    })
                    .count();
                return i + continuation;
            }
        }
        first.unwrap_or(self.wrapped.len() - 1)
    }

    fn wrap(&mut self, file: &FileDiff, width: u16) {
        // No width is available until the first draw.
        if width == 0 {
            return;
        }
        let cells = usize::from(width.saturating_sub(self.gutter(file, width)).max(2));
        if self.mode == Mode::Added && usize::from(file.width) <= cells {
            return;
        }
        let count = self.row_count(file);
        let mut row = 0;
        while row < count {
            let mut end = row + 1;
            let changed = |i| matches!(self.row(file, i), Row::Lines { changed: true, .. });
            if self.mode == Mode::Unified && changed(row) {
                // Show all removals in a hunk before its additions.
                while end < count && changed(end) {
                    end += 1;
                }
            }
            for after in [false, true] {
                for i in row..end {
                    let text = match self.row(file, i) {
                        Row::Note(_) if !after => "",
                        Row::Lines {
                            before: Some((_, text)),
                            ..
                        } if !after => text,
                        Row::Lines {
                            after: Some((_, text)),
                            changed: true,
                            ..
                        } if after => text,
                        _ => continue,
                    };
                    self.wrap_line(i, after, text, cells);
                }
            }
            row = end;
        }
    }

    fn wrap_line(&mut self, row: usize, after: bool, text: &str, cells: usize) {
        let source = Source {
            row,
            after,
            byte: 0,
        };
        self.wrapped.push(source);
        if text.len() <= cells {
            return;
        }
        if text.is_ascii() {
            self.wrapped.extend(
                (cells..text.len())
                    .step_by(cells)
                    .map(|byte| Source { byte, ..source }),
            );
            return;
        }
        let mut column = 0;
        for (byte, grapheme) in text.grapheme_indices(true) {
            let size = grapheme.width();
            if column + size > cells {
                self.wrapped.push(Source { byte, ..source });
                column = 0;
            }
            column += size;
        }
    }

    fn gutter(&self, file: &FileDiff, width: u16) -> u16 {
        if self.mode == Mode::Added {
            return added_gutter(file);
        }
        let digits = line_digits(file) as u16;
        if width >= BOTH_LINE_NUMBERS {
            digits * 2 + 5
        } else if width >= digits + 6 {
            digits + 4
        } else {
            2
        }
    }

    fn draw_wrapped(&self, frame: &mut Frame, line: Rect, file: &FileDiff, offset: usize) {
        let Source { row, after, byte } = self.source(offset);
        let added = self.mode == Mode::Added;
        let (old, new, changed) = match self.row(file, row) {
            Row::Note(note) => {
                frame.render_widget(format!("   {note}").fg(T.muted), line);
                return;
            }
            Row::Lines {
                before,
                after,
                changed,
            } => (before, after, *changed),
        };
        let Some((number, text)) = (if added || after { new } else { old }) else {
            return;
        };
        let end = match self.wrapped.get(offset + 1) {
            Some(next) if next.row == row && next.after == after => next.byte,
            _ => text.len(),
        };
        let gutter = self.gutter(file, line.width);
        let content = if changed || added {
            let positive = added || after;
            let other = if positive { old } else { new };
            tint(frame, line, positive);
            changed_line(text, other.as_ref().map(|(_, s)| &**s), positive, byte..end)
        } else {
            Line::from(plain_text(&text[byte..end]))
        };
        if added {
            if byte == 0 {
                let digits = usize::from(gutter - 2);
                frame.render_widget(format!("{number:>digits$}").fg(T.muted), line);
            }
        } else {
            let (sign, color) = match (changed, after) {
                (true, false) => ("-", T.removed),
                (true, true) => ("+", T.added),
                _ => (" ", T.muted),
            };
            if byte == 0 {
                let digits = line_digits(file);
                let numbers = if gutter == 2 {
                    String::new()
                } else if line.width >= BOTH_LINE_NUMBERS {
                    let left = old
                        .as_ref()
                        .filter(|_| !after)
                        .map_or(String::new(), |(n, _)| n.to_string());
                    let right = new
                        .as_ref()
                        .filter(|_| !changed || after)
                        .map_or(String::new(), |(n, _)| n.to_string());
                    format!(" {left:>digits$} {right:>digits$} ")
                } else {
                    format!(" {number:>digits$} ")
                };
                frame.render_widget(
                    Line::from(vec![numbers.fg(color), sign.fg(color).bold()]),
                    line,
                );
            }
        }
        if line.width > gutter {
            frame.render_widget(
                content,
                Rect::new(line.x + gutter, line.y, line.width - gutter, 1),
            );
        }
    }
}

fn line_digits(file: &FileDiff) -> usize {
    file.rows.len().max(1).ilog10() as usize + 1
}

#[derive(Default)]
pub(super) struct DiffView {
    pub focused: bool,
    root: PathBuf,
    titles: Vec<(Rect, usize)>,
    // While viewing one file, remember the list viewport relative to its header.
    // Positive offsets mean the list was scrolled into an inline preview.
    list_offset: Option<isize>,
    show_all: bool,
    files: Vec<Arc<FileDiff>>,
    expanded: BTreeSet<PathBuf>,
    layouts: Vec<FileLayout>,
    width: u16,
    selected: usize,
    scan: Scan,
    scroll: usize,
    height: usize,
    horizontal: u16,
    widest_single: u16,
    widest_split: u16,
    rows: usize,
    max_pan: u16,
    summary: DiffSummary,
}

impl DiffView {
    pub fn path_at(&self, pointer: Position) -> Option<PathBuf> {
        let (_, index) = self
            .titles
            .iter()
            .find(|(area, _)| area.contains(pointer))?;
        Some(self.root.join(&self.files.get(*index)?.path))
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    fn empty_status(&self) -> String {
        match &self.scan {
            Scan::Hidden => String::new(),
            Scan::Ready => "Working tree clean".into(),
            Scan::Failed(error) => format!("Diff unavailable · {error}"),
        }
    }

    pub fn footer_error(&self, available: usize) -> Option<String> {
        if !matches!(self.scan, Scan::Failed(_)) || available < "Diff unavailable".width() {
            return None;
        }
        let status = self.empty_status();
        Some(if plain_text(&status).width() <= available {
            status
        } else {
            "Diff unavailable".into()
        })
    }

    pub fn update(&mut self, result: anyhow::Result<Report>) {
        match result {
            Ok(Report { root: None, .. }) => *self = Self::default(),
            Ok(Report {
                root: Some(root),
                files,
            }) => {
                self.root = root;
                // Anchor the viewport to a path when earlier files change size or disappear.
                let mut source = Source::default();
                let mut above = 0;
                if let Some(old) = self.files.get(self.selected) {
                    let start = self.layouts[self.selected].start;
                    above = start.saturating_sub(self.scroll);
                    self.selected = match files.binary_search_by(|f| f.path.cmp(&old.path)) {
                        Ok(index) => {
                            source = self.layouts[self.selected]
                                .source(self.scroll.saturating_sub(start));
                            index
                        }
                        Err(index) => {
                            if let Some(offset) = self.list_offset.take() {
                                above = offset.min(0).unsigned_abs();
                            }
                            self.horizontal = 0;
                            index.min(files.len().saturating_sub(1))
                        }
                    };
                }
                self.expanded.retain(|path| {
                    files
                        .binary_search_by(|f| f.path.cmp(path))
                        .is_ok_and(|index| !files[index].rows.is_empty())
                });
                if files
                    .get(self.selected)
                    .is_some_and(|file| file.rows.is_empty())
                {
                    self.list_offset = None;
                    self.horizontal = 0;
                }
                self.scan = Scan::Ready;
                if files.is_empty() && !self.files.is_empty() {
                    self.focused = false;
                }
                self.summary = DiffSummary::new(&files);
                self.files = files;
                self.show_all &= self.in_content() && self.files[self.selected].compact.is_some();
                self.reflow();
                self.scroll = self.files.get(self.selected).map_or(0, |file| {
                    let layout = &self.layouts[self.selected];
                    layout.start.saturating_sub(above)
                        + layout
                            .offset(source)
                            .min(layout.height(file).saturating_sub(1))
                });
            }
            Err(error) => {
                *self = Self {
                    focused: self.focused,
                    scan: Scan::Failed(error.to_string()),
                    ..Self::default()
                };
            }
        }
    }

    fn in_content(&self) -> bool {
        self.list_offset.is_some()
    }

    fn is_expanded(&self, index: usize) -> bool {
        if self.in_content() {
            index == self.selected
        } else {
            self.expanded.contains(&self.files[index].path)
        }
    }

    fn reflow(&mut self) {
        self.layouts.clear();
        self.rows = 0;
        self.widest_single = 0;
        self.widest_split = 0;
        for (index, file) in self.files.iter().enumerate() {
            let mut layout = FileLayout {
                start: self.rows,
                mode: Mode::for_file(file, self.width),
                wrapped: Vec::new(),
                full: self.show_all && index == self.selected,
            };
            self.rows += 1;
            if self.is_expanded(index) {
                if matches!(layout.mode, Mode::Added | Mode::Unified) {
                    layout.wrap(file, self.width);
                } else if layout.mode == Mode::Split {
                    self.rows += 1; // HEAD / Current labels
                    self.widest_split = self.widest_split.max(layout.width(file));
                } else {
                    self.widest_single = self.widest_single.max(file.width);
                }
                self.rows += layout.height(file);
            }
            self.layouts.push(layout);
        }
    }

    fn top_file(&self) -> usize {
        self.layouts
            .partition_point(|layout| layout.start <= self.scroll)
            .saturating_sub(1)
    }

    fn scroll_bounds(&self) -> (usize, usize) {
        if !self.in_content() {
            return (0, self.rows.saturating_sub(self.height));
        }
        let start = self.layouts[self.selected].start;
        let end = self
            .layouts
            .get(self.selected + 1)
            .map_or(self.rows, |layout| layout.start);
        (start, end.saturating_sub(self.height).max(start))
    }

    pub fn toggle_focus(&mut self) {
        if matches!(self.scan, Scan::Hidden) {
            return;
        }
        self.focused = !self.focused;
        self.show_list();
    }

    fn show_list(&mut self) {
        if let Some(offset) = self.list_offset.take() {
            self.show_all = false;
            self.reflow();
            let layout = &self.layouts[self.selected];
            let last = layout.height(&self.files[self.selected]).saturating_sub(1);
            self.scroll = layout
                .start
                .saturating_add_signed(offset.min(last as isize));
        }
        self.horizontal = 0;
    }

    pub fn handle(&mut self, code: KeyCode) {
        let n = self.files.len();
        match code {
            KeyCode::Enter | KeyCode::Esc if self.in_content() => self.show_list(),
            KeyCode::Esc => self.focused = false,
            KeyCode::Char('a') if self.in_content() => {
                if let Some(compact) = &self.files[self.selected].compact {
                    let start = self.layouts[self.selected].start;
                    let offset = self.scroll.saturating_sub(start);
                    let mut source = self.layouts[self.selected].source(offset);
                    source.row = if self.show_all {
                        compact.compact_index(source.row)
                    } else {
                        compact.full_index(source.row)
                    };
                    self.show_all = !self.show_all;
                    self.reflow();
                    self.scroll = start + self.layouts[self.selected].offset(source);
                }
            }
            _ if self.in_content() => self.handle_scroll(code),
            KeyCode::Up | KeyCode::Down if n > 0 => {
                self.selected = if code == KeyCode::Down {
                    (self.selected + 1) % n
                } else {
                    (self.selected + n - 1) % n
                };
                let start = self.layouts[self.selected].start;
                self.scroll = self
                    .scroll
                    .clamp(start.saturating_sub(self.height.saturating_sub(1)), start);
                self.horizontal = 0;
            }
            KeyCode::Enter | KeyCode::Right
                if n > 0 && self.files[self.selected].rows.is_empty() => {}
            KeyCode::Enter if n > 0 => {
                let start = self.layouts[self.selected].start;
                self.list_offset = Some(self.scroll as isize - start as isize);
                self.reflow();
                self.scroll = self.layouts[self.selected].start;
                self.horizontal = 0;
            }
            KeyCode::Left | KeyCode::Right if n > 0 => {
                let path = &self.files[self.selected].path;
                let changed = if code == KeyCode::Right {
                    self.expanded.insert(path.clone())
                } else {
                    self.expanded.remove(path)
                };
                if changed {
                    self.reflow();
                    self.scroll = self.layouts[self.selected].start;
                }
                self.horizontal = 0;
            }
            _ => self.handle_scroll(code),
        }
    }

    // Wheel events always scroll, even when the arrow keys navigate file headers.
    pub fn handle_scroll(&mut self, code: KeyCode) {
        let (top, bottom) = self.scroll_bounds();
        let page = self.height.saturating_sub(2).max(1);
        let row = match code {
            KeyCode::Up => self.scroll.saturating_sub(1),
            KeyCode::Down => self.scroll + 1,
            KeyCode::PageUp => self.scroll.saturating_sub(page),
            KeyCode::PageDown => self.scroll + page,
            KeyCode::Home => {
                self.horizontal = 0;
                self.scroll = top;
                if !self.in_content() {
                    self.selected = 0;
                }
                return;
            }
            KeyCode::End => {
                self.scroll = bottom;
                if !self.in_content() {
                    self.selected = self.files.len().saturating_sub(1);
                }
                return;
            }
            KeyCode::Left => {
                self.horizontal = self.horizontal.saturating_sub(8);
                return;
            }
            KeyCode::Right => {
                self.horizontal = self.horizontal.saturating_add(8).min(self.max_pan);
                return;
            }
            _ => return,
        };
        let row = row.clamp(top, bottom);
        if row != self.scroll {
            self.scroll = row;
            if !self.in_content() {
                self.selected = self.top_file();
            }
        }
    }

    fn resize(&mut self, width: u16) {
        if self.width != width {
            // Keep the first visible source line in place when wrapping changes.
            let top = self.top_file();
            let source = self
                .layouts
                .get(top)
                .map(|layout| layout.source(self.scroll - layout.start));
            self.width = width;
            self.reflow();
            if let Some(source) = source {
                let layout = &self.layouts[top];
                self.scroll = layout.start + layout.offset(source);
            }
        }
    }

    pub fn file_count(&self) -> String {
        match self.files.len() {
            1 => "1 file".into(),
            n => format!("{n} files"),
        }
    }

    // Measure after reflow so wrapped lines and the selected file's context
    // are counted exactly as they will be painted.
    pub fn preferred_height(&mut self, width: u16) -> u16 {
        self.resize(width);
        let rows = if self.is_empty() {
            Paragraph::new(self.empty_status())
                .wrap(Wrap { trim: false })
                .line_count(width)
                .max(1)
        } else if self.in_content() {
            let layout = &self.layouts[self.selected];
            1 + usize::from(layout.mode == Mode::Split) + layout.height(&self.files[self.selected])
        } else {
            self.rows
        };
        (rows + 1 + usize::from(self.focused)).min(u16::MAX.into()) as u16
    }

    pub fn draw(&mut self, frame: &mut Frame, area: Rect) {
        self.titles.clear();
        self.resize(area.width);
        let [header, body, keys] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(u16::from(self.focused)),
        ])
        .areas(area);
        let [left, rule, right] = Layout::horizontal([
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Fill(1),
        ])
        .areas(area);
        if self.focused {
            let mut title = Line::from(DIFF_TITLE.bold());
            if self.in_content() && self.layouts[self.selected].mode == Mode::Unified {
                title.push_span(" · unified".fg(T.muted));
            }
            if self.files.len() > 1 {
                self.summary.draw_counts(frame, header, title.width(), None);
            }
            frame.render_widget(title, header);
        } else {
            let hint = Line::from(vec!["Tab".bold(), " files".fg(T.muted)]);
            let mut title = header;
            if header.width as usize > DIFF_TITLE.len() + hint.width() {
                title.width -= hint.width() as u16;
                frame.render_widget(hint.right_aligned(), header);
            }
            let name = Line::from(vec![
                DIFF_TITLE.bold(),
                format!(" · {}", self.file_count()).fg(T.muted),
            ]);
            if self.files.len() > 1 {
                title = self.summary.draw_counts(frame, title, name.width(), None);
            }
            frame.render_widget(name, title);
        }

        let single_width = area.width.saturating_sub(GUTTER);
        let split_width = left.width.min(right.width).saturating_sub(GUTTER);
        self.max_pan = self
            .widest_single
            .saturating_sub(single_width)
            .max(self.widest_split.saturating_sub(split_width));
        self.horizontal = self.horizontal.min(self.max_pan);
        self.height = body.height.into();
        let (top, bottom) = self.scroll_bounds();
        self.scroll = self.scroll.clamp(top, bottom);
        if let Some(&FileLayout { start, .. }) = self.layouts.get(self.selected)
            && start >= self.scroll + self.height
        {
            self.scroll = (start + 1).saturating_sub(self.height).min(bottom);
        }
        if self.is_empty() {
            let message = self.empty_status();
            let message = Paragraph::new(plain_text(&message))
                .centered()
                .fg(T.muted)
                .wrap(Wrap { trim: false });
            let height = message.line_count(body.width).min(body.height as usize) as u16;
            let y = body.y + (body.height - height) / 2;
            frame.render_widget(message, Rect::new(body.x, y, body.width, height));
        }
        let mut lines = body.rows();
        let end = if self.in_content() {
            self.selected + 1
        } else {
            self.files.len()
        };
        for (index, file) in self.files[..end].iter().enumerate().skip(self.top_file()) {
            let Some(title) = lines.next() else { break };
            // Keep the filename visible when the viewport starts inside a hunk.
            let name =
                self.summary
                    .draw_title(frame, title, file, self.focused && index == self.selected);
            if file.status != FileStatus::Deleted {
                self.titles.push((name, index));
            }
            if !self.is_expanded(index) {
                continue;
            }
            let layout = &self.layouts[index];
            let skip = self.scroll.saturating_sub(layout.start);
            if matches!(layout.mode, Mode::Added | Mode::Unified) {
                for (offset, line) in (skip..layout.height(file)).zip(&mut lines) {
                    layout.draw_wrapped(frame, line, file, offset);
                }
                continue;
            }
            let height = layout.height(file);
            if skip > height {
                // Only the pinned filename remains as the column labels scroll away.
                continue;
            }
            let split = layout.mode == Mode::Split;
            if split {
                let Some(labels) = lines.next() else { break };
                frame.render_widget(" HEAD".bold(), left.intersection(labels));
                frame.render_widget("│".fg(T.rule), rule.intersection(labels));
                frame.render_widget(" Current".bold(), right.intersection(labels));
            }
            // A wide modified file should not pan a shorter single-column file out of view.
            let width = if split { split_width } else { single_width };
            let offset = self
                .horizontal
                .min(layout.width(file).saturating_sub(width));
            for (index, line) in (skip..height).zip(&mut lines) {
                if split {
                    frame.render_widget("│".fg(T.rule), rule.intersection(line));
                }
                match layout.row(file, index) {
                    Row::Note(note) => {
                        let area = if split { left.intersection(line) } else { line };
                        frame.render_widget(format!("   {note}").fg(T.muted), area);
                    }
                    Row::Lines {
                        before,
                        after,
                        changed,
                    } => {
                        for (column, value, other, positive) in
                            [(left, before, after, false), (right, after, before, true)]
                        {
                            if let Some((number, text)) = value {
                                let marker = changed
                                    .then_some((positive, other.as_ref().map(|(_, s)| &**s)));
                                draw_line(
                                    frame,
                                    if split {
                                        column.intersection(line)
                                    } else {
                                        line
                                    },
                                    *number,
                                    text,
                                    marker,
                                    offset,
                                );
                            }
                        }
                    }
                }
            }
        }

        if self.focused {
            self.draw_footer(frame, keys);
        }
    }

    fn draw_footer(&self, frame: &mut Frame, keys: Rect) {
        let n = self.files.len();
        let mut summary = if n > 0 {
            format!("{}/{n}", self.selected + 1)
        } else {
            self.file_count()
        };
        let (top, bottom) = self.scroll_bounds();
        if let Some(percent) = ((self.scroll - top) * 100).checked_div(bottom - top)
            && keys.width as usize >= summary.len() + 66
        {
            summary = format!("{percent}% · {summary}");
        }
        let summary = Line::from(format!("{summary} "))
            .right_aligned()
            .fg(T.muted);
        let mut hints = keys;
        if keys.width as usize >= summary.width() + 22 {
            hints.width -= summary.width() as u16 + 1;
            frame.render_widget(summary, keys);
        }
        let mut toggle = "";
        let footer = if n == 0 {
            " Tab chat"
        } else if self.files[self.selected].rows.is_empty() {
            " ↑↓ file · Esc chat"
        } else if self.in_content() {
            if self.files[self.selected].compact.is_some() {
                toggle = if self.show_all {
                    " a diff ·"
                } else {
                    " a all ·"
                };
                if hints.width < toggle.width() as u16 + 11 {
                    frame.render_widget(theme::keys(toggle.trim_end_matches(" ·")), hints);
                    return;
                }
            }
            match hints.width.saturating_sub(toggle.width() as u16) {
                32.. if self.max_pan > 0 && bottom > top => " ↑↓ scroll · ←→ pan · Enter back",
                21.. if self.max_pan > 0 => " ←→ pan · Enter back",
                23.. if bottom > top => " ↑↓ scroll · Enter back",
                _ => " Enter back",
            }
        } else {
            match hints.width {
                52.. => " ↑↓ file · Enter view · ← fold · → expand · Esc chat",
                41.. => " ↑↓ file · Enter view · ← fold · → expand",
                31.. => " ↑↓ file · Enter view · ←→ fold",
                21.. => " ↑↓ file · Enter view",
                _ => " Enter view",
            }
        };
        frame.render_widget(theme::keys(&format!("{toggle}{footer}")), hints);
    }
}

fn added_gutter(file: &FileDiff) -> u16 {
    // One leading space, the line number, and two spaces before the text.
    file.added.max(1).ilog10() as u16 + 4
}

const RENAME_ARROW: &str = " → ";

fn name_width(file: &FileDiff) -> usize {
    let width = plain_text(&file.path.to_string_lossy()).width();
    match &file.status {
        FileStatus::Renamed(old) => {
            width + RENAME_ARROW.width() + plain_text(&old.to_string_lossy()).width()
        }
        _ => width,
    }
}

#[derive(Default)]
struct DiffSummary {
    title_width: usize,
    added: usize,
    removed: usize,
}

impl DiffSummary {
    fn new(files: &[Arc<FileDiff>]) -> Self {
        // A very long path can extend past the shared column without moving every count.
        let path_width = files
            .iter()
            .map(|file| name_width(file))
            .filter(|&width| width <= MAX_ALIGNED_PATH)
            .max()
            .unwrap_or_default();
        Self {
            title_width: DIFF_TITLE.len().max("❯ M ".width() + path_width),
            added: files.iter().map(|file| file.added).sum(),
            removed: files.iter().map(|file| file.removed).sum(),
        }
    }

    fn draw_counts(
        &self,
        frame: &mut Frame,
        mut area: Rect,
        title_width: usize,
        file: Option<&FileDiff>,
    ) -> Rect {
        let (added, removed, min_title) = match file {
            Some(file) => (file.added, file.removed, 22),
            None => (self.added, self.removed, title_width + 1),
        };
        if added == 0 && removed == 0 {
            return area;
        }
        // Reserve a sign, digits and a space on each side of each count.
        let width = |n: usize| n.checked_ilog10().map_or(0, |digits| digits as usize + 4);
        let mut plus = width(self.added);
        let mut minus = width(self.removed);
        let available = usize::from(area.width);
        if available < min_title + plus + minus {
            // Use only the cells needed by this row in a narrow pane.
            plus = width(added);
            minus = width(removed);
            if available < min_title + plus + minus {
                return area;
            }
        }
        let start = (self.title_width.max(title_width) + 1).min(available - plus - minus);
        area.width = start as u16;
        let mut x = area.right();
        for (count, width, sign, color) in [
            (added, plus, '+', T.added),
            (removed, minus, '-', T.removed),
        ] {
            if count > 0 {
                let column = Rect::new(x, area.y, width as u16, area.height);
                let text = Line::from(format!("{sign}{count} "))
                    .fg(color)
                    .right_aligned();
                frame.render_widget(text, column);
            }
            x += width as u16;
        }
        area
    }

    fn draw_title(&self, frame: &mut Frame, area: Rect, file: &FileDiff, selected: bool) -> Rect {
        let pointer = if selected {
            "❯".fg(T.accent).bold()
        } else {
            " ".into()
        };
        let label = match file.status {
            FileStatus::Added => " A ".fg(T.added),
            FileStatus::Deleted => " U ".fg(T.removed),
            FileStatus::Modified => " M ".fg(T.warning),
            FileStatus::Renamed(_) => " R ".fg(T.accent),
        };
        let status = Line::from(vec![pointer, label]);
        let area = self.draw_counts(frame, area, status.width() + name_width(file), Some(file));
        let width = area.width.saturating_sub(status.width() as u16);
        frame.render_widget(status, area);
        let mut name = Rect {
            x: area.right() - width,
            width,
            ..area
        };
        let path = file.path.to_string_lossy();
        let path = file_name(&path);
        let path = if selected { path.bold() } else { path };
        // Keep both filenames visible when the directories need truncating.
        if let FileStatus::Renamed(old) = &file.status
            && width as usize >= RENAME_ARROW.width() + 4
        {
            let old = old.to_string_lossy();
            let old = file_name(&old).style(path.style);
            let space = width as usize - RENAME_ARROW.width();
            let left = old
                .width()
                .min((space / 2).max(space.saturating_sub(path.width())));
            let left = Rect {
                width: left as u16,
                ..name
            };
            super::draw_path(frame, left, old);
            let arrow = Rect {
                x: left.right(),
                width: RENAME_ARROW.width() as u16,
                ..name
            };
            frame.render_widget(RENAME_ARROW, arrow);
            name.width = name.right() - arrow.right();
            name.x = arrow.right();
        }
        name.width = usize::from(name.width).min(path.width()) as u16;
        let path = if file.status == FileStatus::Deleted {
            path
        } else {
            path.underlined()
        };
        super::draw_path(frame, name, path);
        name
    }
}

fn file_name(path: &str) -> Line<'_> {
    let split = path.rfind('/').map_or(0, |i| i + 1);
    Line::from(vec![
        plain_text(&path[..split]).fg(T.muted),
        plain_text(&path[split..]),
    ])
}

fn tint(frame: &mut Frame, area: Rect, positive: bool) {
    let bg = if positive { T.addition } else { T.deletion };
    frame.buffer_mut().set_style(area, T.panel(bg));
}

// Compare complete lines before clipping to the visible wrapped segment.
// Word boundaries preserve Unicode clusters and separate identifiers from punctuation.
fn changed_line<'a>(
    text: &'a str,
    other: Option<&str>,
    positive: bool,
    visible: std::ops::Range<usize>,
) -> Line<'a> {
    let color = if positive { T.added } else { T.removed };
    let Some(other) = other.filter(|s| s.len().max(text.len()) <= 4096) else {
        return Line::from(plain_text(&text[visible]).fg(color));
    };
    let current: Vec<_> = text.split_word_bounds().collect();
    let peer: Vec<_> = other.split_word_bounds().collect();
    let (old, new) = if positive {
        (&peer, &current)
    } else {
        (&current, &peer)
    };
    let diff = TextDiff::configure()
        .timeout(std::time::Duration::from_millis(1))
        .diff_slices(old, new);
    let mut line = Line::default();
    let mut start = 0;
    for op in diff.ops() {
        let range = if positive {
            op.new_range()
        } else {
            op.old_range()
        };
        let end = start + current[range].iter().map(|s| s.len()).sum::<usize>();
        let slice = start.max(visible.start)..end.min(visible.end);
        if !slice.is_empty() {
            let span = plain_text(&text[slice]);
            line.push_span(if op.tag() == DiffTag::Equal {
                span
            } else {
                span.fg(color)
                    .bg(if positive {
                        T.added_mark
                    } else {
                        T.removed_mark
                    })
                    .bold()
            });
        }
        start = end;
        if end >= visible.end {
            break;
        }
    }
    line
}

fn draw_line(
    frame: &mut Frame,
    mut area: Rect,
    number: usize,
    text: &str,
    marker: Option<(bool, Option<&str>)>,
    offset: u16,
) {
    let mut content = Line::from(plain_text(text));
    let gutter = if let Some((positive, other)) = marker {
        tint(frame, area, positive);
        let (sign, color) = if positive {
            ("+", T.added)
        } else {
            ("-", T.removed)
        };
        content = changed_line(text, other, positive, 0..text.len());
        Line::from(vec![
            format!("{number:>5} ").fg(color),
            sign.fg(color).bold(),
            " ".into(),
        ])
    } else {
        Line::from(format!("{number:>5}   ")).fg(T.muted)
    };
    let gutter_area = Rect {
        width: area.width.min(GUTTER),
        ..area
    };
    frame.render_widget(gutter, gutter_area);
    if area.width <= GUTTER {
        return;
    }
    area.x += GUTTER;
    area.width -= GUTTER;
    let content = Paragraph::new(content).scroll((0, offset));
    frame.render_widget(content, area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{
        Terminal,
        backend::TestBackend,
        style::{Color, Modifier},
    };

    fn report(files: &[(&str, usize)]) -> Report {
        Report {
            files: files
                .iter()
                .map(|&(name, len)| {
                    Arc::new(FileDiff {
                        path: name.into(),
                        status: FileStatus::Added,
                        compact: None,
                        rows: (0..len)
                            .map(|i| Row::Lines {
                                before: None,
                                after: Some((i + 1, format!("{name} code").into())),
                                changed: true,
                            })
                            .collect(),
                        added: len,
                        removed: 0,
                        width: 12,
                    })
                })
                .collect(),
            root: Some("/work".into()),
        }
    }

    fn render(view: &mut DiffView, height: u16) -> Vec<String> {
        render_at_width(view, 72, height)
    }

    fn render_at_width(view: &mut DiffView, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| view.draw(f, f.area())).unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .chunks(usize::from(width))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect()
    }

    #[test]
    fn counts_stay_aligned_near_paths_as_the_pane_widens() {
        let mut changes = report(&[("a.rs", 10), ("src/文件/main.rs", 1), ("z.rs", 0)]);
        let modified = Arc::get_mut(&mut changes.files[1]).unwrap();
        modified.status = FileStatus::Modified;
        modified.removed = 2;
        let deleted = Arc::get_mut(&mut changes.files[2]).unwrap();
        deleted.status = FileStatus::Deleted;
        deleted.removed = 20;
        let mut view = DiffView::default();
        view.update(Ok(changes));
        for width in [40, 240] {
            let rows = render_at_width(&mut view, width, 6);
            assert!(rows[0].starts_with(" Git diff · 3 files   +11  -22"));
            assert!(rows[0].ends_with("Tab files"));
            assert_eq!(rows[1].trim_end(), "  A a.rs              +10");
            assert_eq!(rows[2].trim_end(), "  M src/文 件 /main.rs   +1   -2");
            assert_eq!(rows[3].trim_end(), "  U z.rs                   -20");
        }
    }

    #[test]
    fn long_paths_use_spare_width_without_pushing_other_counts_away() {
        let long = format!("src/{}file.rs", "nested/".repeat(10));
        let mut view = DiffView::default();
        view.update(Ok(report(&[("a.rs", 1), (&long, 2)])));
        let wide = render_at_width(&mut view, 240, 5);
        assert_eq!(wide[1].trim_end(), "  A a.rs   +1");
        assert_eq!(wide[2].trim_end(), format!("  A {long}  +2"));
        let narrow = render_at_width(&mut view, 28, 5);
        assert!(narrow[2].starts_with("  A …"));
        assert!(narrow[2].ends_with("file.rs +2 "));
        let tiny = render_at_width(&mut view, 16, 5);
        assert!(tiny[2].ends_with("file.rs"));
    }

    #[test]
    fn narrow_renames_keep_both_filenames_visible() {
        let mut changes = report(&[("src/long/module/new.rs", 0)]);
        Arc::get_mut(&mut changes.files[0]).unwrap().status =
            FileStatus::Renamed("src/long/module/old.rs".into());
        let mut view = DiffView::default();
        view.update(Ok(changes));
        let row = &render_at_width(&mut view, 29, 5)[1];
        assert!(row.contains("old.rs → …") && row.ends_with("new.rs"));
    }

    #[test]
    fn file_titles_color_the_status_and_bold_the_selected_path() {
        let mut files = report(&[("file", 0)]);
        let file = Arc::get_mut(&mut files.files[0]).unwrap();
        let mut terminal = Terminal::new(TestBackend::new(12, 2)).unwrap();
        for (status, letter, color) in [
            (FileStatus::Added, "A", T.added),
            (FileStatus::Deleted, "U", T.removed),
            (FileStatus::Modified, "M", T.warning),
            (FileStatus::Renamed("a".into()), "R", T.accent),
        ] {
            file.status = status;
            terminal
                .draw(|frame| {
                    DiffSummary::default().draw_title(frame, Rect::new(0, 0, 12, 1), file, false);
                    DiffSummary::default().draw_title(frame, Rect::new(0, 1, 12, 1), file, true);
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            for y in 0..2 {
                assert_eq!(buffer[(2, y)].symbol(), letter);
                assert_eq!(buffer[(2, y)].fg, color);
                let path = &buffer[(4, y)];
                assert_eq!(path.symbol(), if letter == "R" { "a" } else { "f" });
                assert_eq!(path.bg, Color::Reset);
                assert!(!path.modifier.contains(Modifier::REVERSED));
                assert_eq!(path.modifier.contains(Modifier::BOLD), y == 1);
            }
        }
    }

    #[test]
    fn arrows_navigate_and_fold_only_the_selected_file() {
        let mut view = DiffView {
            focused: true,
            ..Default::default()
        };
        view.update(Ok(report(&[("a", 2), ("b", 3), ("c", 1)])));
        let screen = render(&mut view, 14);
        assert!(screen.last().unwrap().contains("↑↓ file"));
        assert!(screen[1].starts_with("❯ A a"));
        assert!(screen[2].starts_with("  A b"));
        assert!(screen[3].starts_with("  A c"));
        assert!(!screen.iter().any(|s| s.contains("code")));
        view.handle(KeyCode::Right);
        view.handle(KeyCode::Char('['));
        assert_eq!(view.selected, 0);
        view.handle(KeyCode::Char(']'));
        assert_eq!(view.selected, 0);
        view.handle(KeyCode::Up);
        assert_eq!(view.selected, 2);
        view.handle(KeyCode::Right);
        view.handle(KeyCode::Down);
        assert_eq!(view.selected, 0);
        view.handle(KeyCode::Down);
        view.handle(KeyCode::Right);
        view.handle(KeyCode::Left);
        view.handle(KeyCode::Left);
        let screen = render(&mut view, 14);
        assert!(
            screen
                .iter()
                .any(|s| s.contains("❯ A b") && s.contains("+3"))
        );
        assert!(screen[0].contains("+6"));
        assert!(screen.last().unwrap().contains("2/3"));
        assert!(screen.iter().any(|s| s.contains("a code")));
        assert!(!screen.iter().any(|s| s.contains("b code")));
        assert!(screen.iter().any(|s| s.contains("c code")));
        view.handle(KeyCode::Down);
        view.handle(KeyCode::Up);
        assert!(!view.expanded.contains(&PathBuf::from("b")));
        view.handle(KeyCode::Right);
        view.handle(KeyCode::Right);
        assert!(render(&mut view, 14).iter().any(|s| s.contains("b code")));
        assert!(!view.in_content());
    }

    #[test]
    fn collapsed_headers_are_selectable_without_scrolling() {
        let mut view = DiffView::default();
        view.update(Ok(report(&[("a", 88), ("b", 86)])));
        view.toggle_focus();
        assert!(render(&mut view, 10)[1].contains("❯ A a"));
        view.handle(KeyCode::Down);
        assert!(render(&mut view, 10)[2].contains("❯ A b"));
        view.handle(KeyCode::Enter);
        assert!(render(&mut view, 10)[1].contains("❯ A b"));
        view.toggle_focus();
        view.toggle_focus();
        view.handle(KeyCode::Up);
        assert!(render(&mut view, 10)[1].contains("❯ A a"));
    }

    #[test]
    fn enter_toggles_between_the_list_and_one_scrollable_file() {
        let mut view = DiffView::default();
        view.update(Ok(report(&[("a", 10), ("b", 12), ("c", 10)])));
        view.toggle_focus();
        render(&mut view, 8);
        view.handle(KeyCode::Down);
        let list = render(&mut view, 8);
        view.handle(KeyCode::Enter);
        let screen = render(&mut view, 8);
        assert!(screen[1].contains("❯ A b"));
        assert!(screen.last().unwrap().contains("Enter back"));
        view.handle(KeyCode::Up);
        assert!(render(&mut view, 8)[2].contains("1  b code"));
        view.handle(KeyCode::Down);
        assert!(render(&mut view, 8)[2].contains("2  b code"));
        view.handle(KeyCode::PageDown);
        assert!(render(&mut view, 8)[2].contains("6  b code"));
        view.handle(KeyCode::End);
        view.handle(KeyCode::Down);
        assert!(render(&mut view, 8)[6].contains("12  b code"));
        view.handle(KeyCode::Enter);
        assert_eq!(render(&mut view, 8), list);
        view.handle(KeyCode::Enter);
        view.handle(KeyCode::Home);
        assert!(render(&mut view, 8)[2].contains("1  b code"));
        view.handle(KeyCode::Esc);
        assert!(view.focused && !view.in_content());
        assert_eq!(render(&mut view, 8), list);
        view.handle(KeyCode::Down);
        assert_eq!(view.selected, 2);
        view.handle(KeyCode::Esc);
        assert!(!view.focused);
    }

    #[test]
    fn enter_restores_the_scrolled_list_and_inline_preview() {
        let mut view = DiffView::default();
        view.update(Ok(report(&[
            ("a", 1),
            ("b", 1),
            ("c", 1),
            ("d", 20),
            ("e", 1),
        ])));
        view.toggle_focus();
        render(&mut view, 5);
        for _ in 0..3 {
            view.handle(KeyCode::Down);
        }
        let list = render(&mut view, 5);
        assert!(list[1].starts_with("  A b"));
        assert!(list[3].contains("❯ A d"));
        view.handle(KeyCode::Enter);
        view.handle(KeyCode::End);
        assert!(render(&mut view, 5)[3].contains("20  d code"));
        view.handle(KeyCode::Enter);
        assert_eq!(render(&mut view, 5), list);

        view.handle(KeyCode::Right);
        view.handle_scroll(KeyCode::Down);
        let preview = render(&mut view, 5);
        assert!(preview[2].contains("2  d code"));
        view.handle(KeyCode::Enter);
        assert!(render(&mut view, 5)[2].contains("1  d code"));
        view.handle(KeyCode::Enter);
        assert_eq!(render(&mut view, 5), preview);
    }

    #[test]
    fn navigation_and_folds_follow_paths_during_refresh_and_resize() {
        let mut view = DiffView::default();
        view.update(Ok(report(&[("b", 30), ("c", 15), ("d", 2)])));
        view.toggle_focus();
        render(&mut view, 10);
        view.handle(KeyCode::Down);
        assert!(render(&mut view, 10)[2].contains("❯ A c"));
        view.handle(KeyCode::Enter);
        view.handle(KeyCode::Down);
        view.update(Ok(report(&[("a", 1), ("b", 3), ("c", 18), ("d", 2)])));
        let screen = render(&mut view, 10);
        assert!(screen[1].contains("❯ A c"));
        assert!(screen[2].contains("2  c code"));
        view.handle(KeyCode::Esc);
        let list = render(&mut view, 10);
        assert!(list.iter().any(|s| s.starts_with("  A a")));
        assert!(!list.iter().any(|s| s.contains("code")));
        view.update(Ok(report(&[("b", 30), ("c", 20), ("d", 2)])));
        let screen = render(&mut view, 14);
        assert!(screen.iter().any(|s| s.contains("❯ A c")));
        assert!(!screen.iter().any(|s| s.contains("c code")));
        assert!(render(&mut view, 7).iter().any(|s| s.contains("❯ A c")));
        view.handle(KeyCode::Enter);
        view.update(Ok(report(&[("b", 30), ("d", 2)])));
        assert!(!view.in_content());
        assert!(render(&mut view, 7).iter().any(|s| s.contains("❯ A d")));
        assert!(view.expanded.is_empty());
        view.update(Ok(report(&[])));
        for key in [
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Left,
            KeyCode::Right,
            KeyCode::Enter,
        ] {
            view.handle(key);
        }
        assert!(render(&mut view, 7)[3].contains("Working tree clean"));
    }

    #[test]
    fn added_lines_wrap_at_grapheme_boundaries_and_keep_their_place() {
        let make_report = || {
            let mut report = report(&[("doc.md", 6)]);
            let file = Arc::get_mut(&mut report.files[0]).unwrap();
            let text = format!("{}新增e\u{301}nd", "a".repeat(67));
            file.width = text.width() as u16;
            file.rows[0] = Row::Lines {
                before: None,
                after: Some((1, text.into())),
                changed: true,
            };
            report
        };
        let mut view = DiffView::default();
        view.update(Ok(make_report()));
        view.toggle_focus();
        view.handle(KeyCode::Enter);
        let screen = render(&mut view, 7);
        assert!(screen[1].contains("+6"));
        assert_eq!(screen[2].trim_end(), format!(" 1  {}", "a".repeat(67)));
        assert!(screen[3].starts_with("    新 增 e\u{301}nd"));
        assert!(screen[4].starts_with(" 2  doc.md code"));
        assert_eq!(view.max_pan, 0);
        view.handle(KeyCode::Down);
        view.update(Ok(make_report()));
        assert_eq!(render(&mut view, 7)[2], screen[3]);
        view.handle(KeyCode::Down);
        let mut terminal = Terminal::new(TestBackend::new(90, 7)).unwrap();
        terminal.draw(|f| view.draw(f, f.area())).unwrap();
        assert_eq!(view.scroll, 1);
        assert_eq!(render(&mut view, 7)[2], screen[4]);
        view.handle(KeyCode::End);
        assert!(render(&mut view, 7)[5].starts_with(" 6  doc.md code"));
    }

    #[test]
    fn unified_changes_are_grouped_and_resize_anchors_to_the_logical_row() {
        let mut changes = report(&[("example.rs", 8)]);
        let file = Arc::get_mut(&mut changes.files[0]).unwrap();
        file.status = FileStatus::Modified;
        file.removed = 2;
        file.added = 2;
        for (i, row) in file.rows.iter_mut().enumerate() {
            let n = i + 1;
            let changed = n <= 2;
            let old = format!("old-{n}");
            let new = if changed {
                format!("new-{n}")
            } else {
                old.clone()
            };
            *row = Row::Lines {
                before: Some((n, old.into())),
                after: Some((n, new.into())),
                changed,
            };
        }
        let mut view = DiffView::default();
        view.update(Ok(changes));
        view.toggle_focus();
        view.handle(KeyCode::Enter);
        assert_eq!(view.preferred_height(176), 13);
        let narrow = render_at_width(&mut view, 176, 9);
        assert!(narrow[0].contains("unified"));
        for (row, content) in narrow[2..7]
            .iter()
            .zip(["- old-1", "- old-2", "+ new-1", "+ new-2", "old-3"])
        {
            assert!(row.contains(content), "{row}");
        }
        for _ in 0..4 {
            view.handle(KeyCode::Down);
        }
        assert!(render_at_width(&mut view, 176, 8)[2].contains("old-3"));
        assert_eq!(view.preferred_height(177), 12);
        let wide = render_at_width(&mut view, 177, 8);
        assert!(wide[2].contains("HEAD") && wide[2].contains("Current"));
        assert_eq!(wide[3].matches("old-3").count(), 2);
        assert!(render_at_width(&mut view, 176, 8)[2].contains("old-3"));
        view.handle(KeyCode::End);
        assert!(render_at_width(&mut view, 176, 8)[6].contains("old-8"));
    }

    #[test]
    fn unified_wrap_keeps_graphemes_and_both_sides_on_refresh() {
        let make_report = || {
            let mut changes = report(&[("example.rs", 1)]);
            let file = Arc::get_mut(&mut changes.files[0]).unwrap();
            file.status = FileStatus::Modified;
            file.removed = 1;
            file.rows[0] = Row::Lines {
                before: Some((1, format!("{}旧e\u{301}", "a".repeat(18)).into())),
                after: Some((1, format!("{}新e\u{301}", "b".repeat(18)).into())),
                changed: true,
            };
            changes
        };
        let mut view = DiffView::default();
        view.update(Ok(make_report()));
        view.toggle_focus();
        view.handle(KeyCode::Enter);
        assert_eq!(view.preferred_height(24), 7);
        let screen = render_at_width(&mut view, 24, 7);
        assert!(screen[2].contains("1 - aa"));
        assert_eq!(screen[3].trim_end(), "     旧 e\u{301}");
        assert!(screen[4].contains("1 + bb"));
        assert_eq!(screen[5].trim_end(), "     新 e\u{301}");
        assert_eq!(view.max_pan, 0);
        render_at_width(&mut view, 24, 5);
        view.handle(KeyCode::End);
        view.update(Ok(make_report()));
        assert_eq!(render_at_width(&mut view, 24, 5)[2..4], screen[4..6]);
    }

    #[test]
    fn both_diff_modes_emphasize_changed_tokens_and_preserve_context() {
        let mut report = report(&[("file.rs", 1)]);
        let file = Arc::get_mut(&mut report.files[0]).unwrap();
        file.status = FileStatus::Modified;
        file.rows[0] = Row::Lines {
            before: Some((1, "timeout(5)".into())),
            after: Some((1, "timeout(15)".into())),
            changed: true,
        };
        let mut view = DiffView::default();
        view.update(Ok(report));
        view.handle(KeyCode::Enter);
        for width in [40, 200] {
            let mut terminal = Terminal::new(TestBackend::new(width, 10)).unwrap();
            terminal.draw(|f| view.draw(f, f.area())).unwrap();
            let b = terminal.backend().buffer();
            let mut seen = 0;
            for row in b.content.chunks(width as usize) {
                for (i, cell) in row.iter().enumerate() {
                    if cell.symbol() != "(" {
                        continue;
                    }
                    assert_eq!(cell.fg, T.ink);
                    assert!(!cell.modifier.contains(Modifier::BOLD));
                    let positive = row[i + 1].symbol() == "1";
                    assert_eq!(cell.bg, if positive { T.addition } else { T.deletion });
                    assert_eq!(row[i + 1].fg, if positive { T.added } else { T.removed });
                    assert_eq!(
                        row[i + 1].bg,
                        if positive {
                            T.added_mark
                        } else {
                            T.removed_mark
                        }
                    );
                    assert!(row[i + 1].modifier.contains(Modifier::BOLD));
                    seen += 1;
                }
            }
            assert_eq!(seen, 2);
        }
        let text = "变量(12345)";
        let row = changed_line(text, Some("变量(678)"), true, "变量(12".len()..text.len());
        assert_eq!(row.to_string(), "345)");
        assert!(row.spans[0].style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn diff_tints_only_changed_rows_and_colors_signs() {
        let mut terminal = Terminal::new(TestBackend::new(24, 3)).unwrap();
        terminal
            .draw(|frame| {
                for y in 0..2 {
                    draw_line(
                        frame,
                        Rect::new(0, y, 24, 1),
                        12,
                        "code",
                        Some((y == 1, None)),
                        0,
                    );
                }
                draw_line(frame, Rect::new(0, 2, 24, 1), 13, "code", None, 0);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(6, 0)].fg, T.removed);
        assert_eq!(buffer[(6, 1)].fg, T.added);
        for (y, color) in [(0, T.removed), (1, T.added), (2, Color::Reset)] {
            for x in 0..24 {
                assert_eq!(
                    buffer[(x, y)].bg,
                    [T.deletion, T.addition, Color::Reset][y as usize]
                );
            }
            for x in GUTTER..GUTTER + 4 {
                assert_eq!(buffer[(x, y)].fg, color);
            }
        }
    }

    #[test]
    fn added_files_use_green_text_and_quiet_line_numbers() {
        let mut view = DiffView::default();
        view.update(Ok(report(&[("new", 1)])));
        view.handle(KeyCode::Enter);
        let mut terminal = Terminal::new(TestBackend::new(50, 7)).unwrap();
        terminal
            .draw(|frame| view.draw(frame, frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(3, 1)].fg, T.added);
        assert_eq!(buffer[(1, 2)].symbol(), "1");
        assert_eq!(buffer[(1, 2)].fg, T.muted);
        assert_eq!(buffer[(4, 2)].symbol(), "n");
        assert_eq!(buffer[(4, 2)].fg, T.added);
        for x in 0..50 {
            assert_eq!(buffer[(x, 2)].bg, T.addition);
        }
        assert_eq!(view.max_pan, 0);
    }
}
