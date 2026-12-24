use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Stylize},
    text::Line,
    widgets::{Paragraph, Wrap},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::plain_text;
use crate::diff::{Compact, FileDiff, FileStatus, Report, Row};

const GUTTER: u16 = 8;
const MAX_ALIGNED_PATH: usize = 48;
const DIFF_TITLE: &str = " Git diff";

#[derive(Default)]
enum Scan {
    #[default]
    Hidden,
    Ready,
    Failed(String),
}

// Only expanded new files with long lines need an index of screen rows.
// Each entry points to a source row and a byte offset at a grapheme boundary.
struct FileLayout {
    start: usize,
    wrapped: Vec<(usize, usize)>,
    full: bool,
}

impl FileLayout {
    fn wrap(&mut self, file: &FileDiff, width: u16) {
        let width = usize::from(width.saturating_sub(added_gutter(file)));
        if width < 2 || usize::from(file.width) <= width {
            return;
        }
        for (row, value) in file.rows.iter().enumerate() {
            self.wrapped.push((row, 0));
            let Row::Lines {
                after: Some((_, text)),
                ..
            } = value
            else {
                continue;
            };
            if text.len() <= width {
                continue;
            }
            if text.is_ascii() {
                self.wrapped
                    .extend((width..text.len()).step_by(width).map(|byte| (row, byte)));
                continue;
            }
            let mut column = 0;
            for (byte, grapheme) in text.grapheme_indices(true) {
                let cells = grapheme.width();
                if column > 0 && column + cells > width {
                    self.wrapped.push((row, byte));
                    column = 0;
                }
                column += cells;
            }
        }
    }

    fn draw_added(&self, frame: &mut Frame, line: Rect, file: &FileDiff, offset: usize) {
        let (row, byte) = self.source(offset);
        match &file.rows[row] {
            Row::Note(note) => frame.render_widget(format!("   {note}").dark_gray(), line),
            Row::Lines {
                after: Some((number, text)),
                ..
            } => {
                let end = match self.wrapped.get(offset + 1) {
                    Some(&(next, end)) if next == row => end,
                    _ => text.len(),
                };
                let gutter = added_gutter(file);
                if byte == 0 {
                    let digits = usize::from(gutter - 2);
                    frame.render_widget(format!("{number:>digits$}").dark_gray(), line);
                }
                if line.width > gutter {
                    let area = Rect::new(line.x + gutter, line.y, line.width - gutter, 1);
                    frame.render_widget(plain_text(&text[byte..end]).green(), area);
                }
            }
            Row::Lines { after: None, .. } => {}
        }
    }

    fn compact<'a>(&self, file: &'a FileDiff) -> Option<&'a Compact> {
        file.compact.as_ref().filter(|_| !self.full)
    }

    fn height(&self, file: &FileDiff) -> usize {
        self.compact(file)
            .map_or(self.wrapped.len().max(file.rows.len()), Compact::len)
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

    fn source(&self, offset: usize) -> (usize, usize) {
        self.wrapped.get(offset).copied().unwrap_or((offset, 0))
    }

    fn offset(&self, source: (usize, usize)) -> usize {
        if self.wrapped.is_empty() {
            source.0
        } else {
            self.wrapped
                .partition_point(|&pos| pos <= source)
                .saturating_sub(1)
        }
    }
}

#[derive(Default)]
pub(super) struct DiffView {
    pub focused: bool,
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
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn empty_status(&self, available: usize) -> String {
        let (status, compact) = match &self.scan {
            Scan::Hidden => return String::new(),
            Scan::Ready => (String::from("Working tree clean"), "Clean"),
            Scan::Failed(error) => (format!("Diff unavailable · {error}"), "Diff unavailable"),
        };
        if plain_text(&status).width() <= available {
            status
        } else {
            compact.into()
        }
    }

    pub fn update(&mut self, result: anyhow::Result<Report>) {
        match result {
            Ok(Report { in_repo: false, .. }) => *self = Self::default(),
            Ok(Report { files, .. }) => {
                // Anchor the viewport to a path when earlier files change size or disappear.
                let mut source = (0, 0);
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
                wrapped: Vec::new(),
                full: self.show_all && index == self.selected,
            };
            self.rows += 1;
            if self.is_expanded(index) {
                if file.status == FileStatus::Added {
                    layout.wrap(file, self.width);
                } else if split_columns(file) {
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
                    self.scroll = start
                        + if self.show_all {
                            compact.compact_index(offset)
                        } else {
                            compact.full_index(offset)
                        };
                    self.show_all = !self.show_all;
                    self.reflow();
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

    pub fn draw(&mut self, frame: &mut Frame, area: Rect) {
        let [header, body, keys] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(area);
        let [left, rule, right] = Layout::horizontal([
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Fill(1),
        ])
        .areas(area);
        frame.render_widget(DIFF_TITLE.bold(), header);
        self.summary
            .draw_counts(frame, header, DIFF_TITLE.len(), None);

        if self.width != area.width {
            // Keep the first visible source line in place when wrapping changes.
            let top = self.top_file();
            let source = self
                .layouts
                .get(top)
                .map(|layout| layout.source(self.scroll - layout.start));
            self.width = area.width;
            self.reflow();
            if let Some(source) = source {
                let layout = &self.layouts[top];
                self.scroll = layout.start + layout.offset(source);
            }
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
            let message = self.empty_status(usize::MAX);
            let message = Paragraph::new(plain_text(&message))
                .centered()
                .dark_gray()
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
            self.summary
                .draw_title(frame, title, file, self.focused && index == self.selected);
            if !self.is_expanded(index) {
                continue;
            }
            let layout = &self.layouts[index];
            let skip = self.scroll.saturating_sub(layout.start);
            if file.status == FileStatus::Added {
                for (offset, line) in (skip..layout.height(file)).zip(&mut lines) {
                    layout.draw_added(frame, line, file, offset);
                }
                continue;
            }
            let height = layout.height(file);
            if skip > height {
                // Only the pinned filename remains as the column labels scroll away.
                continue;
            }
            let split = split_columns(file);
            if split {
                let Some(labels) = lines.next() else { break };
                frame.render_widget(" HEAD".bold(), left.intersection(labels));
                frame.render_widget("│".dark_gray(), rule.intersection(labels));
                frame.render_widget(" Current".bold(), right.intersection(labels));
            }
            // A wide modified file should not pan a shorter single-column file out of view.
            let width = if split { split_width } else { single_width };
            let offset = self
                .horizontal
                .min(layout.width(file).saturating_sub(width));
            for (index, line) in (skip..height).zip(&mut lines) {
                if split {
                    frame.render_widget("│".dark_gray(), rule.intersection(line));
                }
                match layout.row(file, index) {
                    Row::Note(note) => {
                        let area = if split { left.intersection(line) } else { line };
                        frame.render_widget(format!("   {note}").dark_gray(), area);
                    }
                    Row::Lines {
                        before,
                        after,
                        changed,
                    } => {
                        for (column, value, sign, color) in [
                            (left, before, "-", Color::Red),
                            (right, after, "+", Color::Green),
                        ] {
                            if let Some((number, text)) = value {
                                let marker = changed.then_some((sign, color));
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

        self.draw_footer(frame, keys);
    }

    fn draw_footer(&self, frame: &mut Frame, keys: Rect) {
        let n = self.files.len();
        let mut summary = if self.focused && n > 0 {
            format!("{}/{n}", self.selected + 1)
        } else if n == 1 {
            "1 file".into()
        } else {
            format!("{n} files")
        };
        let (top, bottom) = self.scroll_bounds();
        if let Some(percent) = ((self.scroll - top) * 100).checked_div(bottom - top)
            && keys.width as usize >= summary.len() + 66
        {
            summary = format!("{percent}% · {summary}");
        }
        let summary = Line::from(format!("{summary} "))
            .right_aligned()
            .dark_gray();
        let mut hints = keys;
        if keys.width as usize >= summary.width() + 22 {
            hints.width -= summary.width() as u16 + 1;
            frame.render_widget(summary, keys);
        }
        let mut toggle = "";
        let footer = if !self.focused {
            " Tab files"
        } else if n == 0 {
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
                    frame.render_widget(toggle.trim_end_matches(" ·"), hints);
                    return;
                }
            }
            match hints.width.saturating_sub(toggle.width() as u16) {
                32.. if self.max_pan > 0 => " ↑↓ scroll · ←→ pan · Enter back",
                23.. => " ↑↓ scroll · Enter back",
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
        frame.render_widget(Line::from(vec![toggle.into(), footer.into()]), hints);
    }
}

fn added_gutter(file: &FileDiff) -> u16 {
    // One leading space, the line number, and two spaces before the text.
    file.added.max(1).ilog10() as u16 + 4
}

fn split_columns(file: &FileDiff) -> bool {
    matches!(file.status, FileStatus::Modified | FileStatus::Renamed(_))
        && matches!(file.rows.first(), Some(Row::Lines { .. }))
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
            None => (self.added, self.removed, DIFF_TITLE.len() + 1),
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
            (added, plus, '+', Color::Green),
            (removed, minus, '-', Color::Red),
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

    fn draw_title(&self, frame: &mut Frame, area: Rect, file: &FileDiff, selected: bool) {
        let pointer = if selected { "❯" } else { " " };
        let label = match file.status {
            FileStatus::Added => " A ".green(),
            FileStatus::Deleted => " U ".red(),
            FileStatus::Modified => " M ".yellow(),
            FileStatus::Renamed(_) => " R ".cyan(),
        };
        let status = Line::from(vec![pointer.into(), label]);
        let area = self.draw_counts(frame, area, status.width() + name_width(file), Some(file));
        let width = area.width.saturating_sub(status.width() as u16);
        frame.render_widget(status, area);
        let mut name = Rect {
            x: area.right() - width,
            width,
            ..area
        };
        let path = file.path.to_string_lossy();
        let path = Line::from(plain_text(&path));
        let path = if selected { path.bold() } else { path };
        // Keep both filenames visible when the directories need truncating.
        if let FileStatus::Renamed(old) = &file.status
            && width as usize >= RENAME_ARROW.width() + 4
        {
            let old = old.to_string_lossy();
            let old = Line::from(plain_text(&old)).style(path.style);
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
        super::draw_path(frame, name, path);
    }
}

fn draw_line(
    frame: &mut Frame,
    mut area: Rect,
    number: usize,
    text: &str,
    marker: Option<(&str, Color)>,
    offset: u16,
) {
    let mut content = plain_text(text);
    let gutter = if let Some((sign, color)) = marker {
        content = content.fg(color);
        Line::from(vec![
            format!("{number:>5} ").bold(),
            sign.fg(color),
            " ".into(),
        ])
    } else {
        Line::from(format!("{number:>5}   ")).dark_gray()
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
    use ratatui::{Terminal, backend::TestBackend, style::Modifier};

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
            in_repo: true,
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
            assert_eq!(rows[0].trim_end(), " Git diff             +11  -22");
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
            (FileStatus::Added, "A", Color::Green),
            (FileStatus::Deleted, "U", Color::Red),
            (FileStatus::Modified, "M", Color::Yellow),
            (FileStatus::Renamed("a".into()), "R", Color::Cyan),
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
    fn diff_colors_signs_and_changed_text_on_the_terminal_background() {
        let mut terminal = Terminal::new(TestBackend::new(24, 3)).unwrap();
        terminal
            .draw(|frame| {
                for (y, sign, color) in [(0, "-", Color::Red), (1, "+", Color::Green)] {
                    draw_line(
                        frame,
                        Rect::new(0, y, 24, 1),
                        12,
                        "code",
                        Some((sign, color)),
                        0,
                    );
                }
                draw_line(frame, Rect::new(0, 2, 24, 1), 13, "code", None, 0);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(6, 0)].fg, Color::Red);
        assert_eq!(buffer[(6, 1)].fg, Color::Green);
        for (y, color) in [(0, Color::Red), (1, Color::Green), (2, Color::Reset)] {
            for x in 0..24 {
                assert_eq!(buffer[(x, y)].bg, Color::Reset);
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
        assert_eq!(buffer[(3, 1)].fg, Color::Green);
        assert_eq!(buffer[(1, 2)].symbol(), "1");
        assert_eq!(buffer[(1, 2)].fg, Color::DarkGray);
        assert_eq!(buffer[(4, 2)].symbol(), "n");
        assert_eq!(buffer[(4, 2)].fg, Color::Green);
        for x in 0..50 {
            assert_eq!(buffer[(x, 2)].bg, Color::Reset);
        }
        assert_eq!(view.max_pan, 0);
    }
}
