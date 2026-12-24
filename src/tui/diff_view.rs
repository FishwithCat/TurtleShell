use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style, Stylize},
    text::Line,
    widgets::{Paragraph, Wrap},
};

use super::plain_text;
use crate::diff::{FileDiff, FileStatus, Report, Row};

const GUTTER: u16 = 8;

#[derive(Default)]
enum Scan {
    #[default]
    Reading,
    Ready,
    Failed(String),
}

#[derive(Default)]
pub(super) struct DiffView {
    pub focused: bool,
    files: Vec<Arc<FileDiff>>,
    collapsed: BTreeSet<PathBuf>,
    starts: Vec<usize>,
    selected: usize,
    scan: Scan,
    scroll: usize,
    bottom: usize,
    page: usize,
    horizontal: u16,
    skipped: usize,
    widest_single: u16,
    widest_split: u16,
    rows: usize,
    max_pan: u16,
    removed: usize,
    added: usize,
}

impl DiffView {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn empty_status(&self, available: usize) -> String {
        let (status, compact) = match &self.scan {
            Scan::Reading => ("Reading session files…".into(), "Reading…"),
            Scan::Ready if self.skipped > 0 => (
                format!("No changes this session · {} skipped", self.skipped),
                "Files skipped",
            ),
            Scan::Ready => ("No changes this session".into(), "No changes"),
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
            Ok(Report { files, skipped }) => {
                // Anchor the viewport to a path when earlier files change size or disappear.
                let mut offset = 0;
                let mut above = 0;
                if let Some(old) = self.files.get(self.selected) {
                    let start = self.starts[self.selected];
                    above = start.saturating_sub(self.scroll);
                    self.selected = match files.binary_search_by(|f| f.path.cmp(&old.path)) {
                        Ok(index) => {
                            offset = self.scroll.saturating_sub(start);
                            index
                        }
                        Err(index) => index.min(files.len().saturating_sub(1)),
                    };
                }
                self.collapsed
                    .retain(|path| files.binary_search_by(|f| f.path.cmp(path)).is_ok());
                self.skipped = skipped;
                self.scan = Scan::Ready;
                if files.is_empty() && !self.files.is_empty() {
                    self.focused = false;
                    self.horizontal = 0;
                }
                self.removed = files.iter().map(|file| file.removed).sum();
                self.added = files.iter().map(|file| file.added).sum();
                self.files = files;
                self.reflow();
                self.scroll = self.files.get(self.selected).map_or(0, |file| {
                    self.starts[self.selected].saturating_sub(above)
                        + offset.min(file.rows.len().saturating_sub(1))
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

    fn reflow(&mut self) {
        self.starts.clear();
        self.rows = 0;
        self.widest_single = 0;
        self.widest_split = 0;
        for file in &self.files {
            self.starts.push(self.rows);
            self.rows += 1;
            if !self.collapsed.contains(&file.path) {
                self.rows += file.rows.len();
                if split_columns(file) {
                    self.rows += 1; // Session start / Current labels
                    self.widest_split = self.widest_split.max(file.width);
                } else {
                    self.widest_single = self.widest_single.max(file.width);
                }
            }
        }
    }

    fn top_file(&self) -> usize {
        self.starts
            .partition_point(|&start| start <= self.scroll)
            .saturating_sub(1)
    }

    fn scroll_to(&mut self, row: usize) {
        let row = row.min(self.bottom);
        if row != self.scroll {
            self.scroll = row;
            self.selected = self.top_file();
        }
    }

    pub fn handle(&mut self, code: KeyCode) {
        let n = self.files.len();
        match code {
            KeyCode::Esc => self.focused = false,
            KeyCode::Char('[' | ']') if n > 0 => {
                self.selected = if code == KeyCode::Char(']') {
                    (self.selected + 1) % n
                } else {
                    (self.selected + n - 1) % n
                };
                self.scroll = self.starts[self.selected].min(self.bottom);
                self.horizontal = 0;
            }
            KeyCode::Enter if n > 0 => {
                let path = &self.files[self.selected].path;
                if !self.collapsed.remove(path) {
                    self.collapsed.insert(path.clone());
                }
                self.reflow();
                self.scroll = self.starts[self.selected];
                self.horizontal = 0;
            }
            KeyCode::Up => self.scroll_to(self.scroll.saturating_sub(1)),
            KeyCode::Down => self.scroll_to(self.scroll + 1),
            KeyCode::PageUp => self.scroll_to(self.scroll.saturating_sub(self.page)),
            KeyCode::PageDown => self.scroll_to(self.scroll + self.page),
            KeyCode::Home => {
                self.selected = 0;
                self.scroll = 0;
                self.horizontal = 0;
            }
            KeyCode::End => {
                self.scroll = self.bottom;
                self.selected = n.saturating_sub(1);
            }
            KeyCode::Left => self.horizontal = self.horizontal.saturating_sub(8),
            KeyCode::Right => self.horizontal = self.horizontal.saturating_add(8).min(self.max_pan),
            _ => {}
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
        let color = if self.focused {
            Color::Cyan
        } else {
            Color::DarkGray
        };
        frame.render_widget(" Session diff".fg(color).bold(), header);
        let totals = counts(self.added, self.removed);
        if header.width as usize >= totals.width() + 14 {
            frame.render_widget(totals, header);
        }

        let single_width = area.width.saturating_sub(GUTTER);
        let split_width = left.width.min(right.width).saturating_sub(GUTTER);
        self.max_pan = self
            .widest_single
            .saturating_sub(single_width)
            .max(self.widest_split.saturating_sub(split_width));
        self.horizontal = self.horizontal.min(self.max_pan);
        self.page = usize::from(body.height.saturating_sub(2).max(1));
        self.bottom = self.rows.saturating_sub(body.height.into());
        self.scroll = self.scroll.min(self.bottom);
        if let Some(&start) = self.starts.get(self.selected)
            && start >= self.scroll + usize::from(body.height) - 1
        {
            self.scroll = start.min(self.bottom);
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
        for (index, file) in self.files.iter().enumerate().skip(self.top_file()) {
            let Some(title) = lines.next() else { break };
            // Keep the filename visible when the viewport starts inside a hunk.
            let collapsed = self.collapsed.contains(&file.path);
            draw_title(frame, title, file, index == self.selected, collapsed);
            if collapsed {
                continue;
            }
            let skip = self.scroll.saturating_sub(self.starts[index]);
            if skip > file.rows.len() {
                // Only the pinned filename remains as the column labels scroll away.
                continue;
            }
            let split = split_columns(file);
            if split {
                let Some(labels) = lines.next() else { break };
                frame.render_widget(" Session start".fg(color), left.intersection(labels));
                frame.render_widget("│".fg(color), rule.intersection(labels));
                frame.render_widget(" Current".fg(color), right.intersection(labels));
            }
            // A wide modified file should not pan a shorter single-column file out of view.
            let width = if split { split_width } else { single_width };
            let offset = self.horizontal.min(file.width.saturating_sub(width));
            for (row, line) in file.rows[skip..].iter().zip(&mut lines) {
                match row {
                    Row::Note(note) => {
                        frame.render_widget(format!("   {note}").dark_gray(), line);
                    }
                    Row::Lines {
                        before,
                        after,
                        changed,
                    } => {
                        if split {
                            frame.render_widget("│".fg(color), rule.intersection(line));
                        }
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

        self.draw_footer(frame, keys, color);
    }

    fn draw_footer(&self, frame: &mut Frame, keys: Rect, color: Color) {
        let n = self.files.len();
        let mut summary = if self.focused && n > 0 {
            format!("{}/{n}", self.selected + 1)
        } else if n == 1 {
            "1 file".into()
        } else {
            format!("{n} files")
        };
        if self.skipped > 0 && n > 0 {
            summary.push_str(&format!(" · {} skipped", self.skipped));
        }
        if let Some(percent) = (self.scroll * 100).checked_div(self.bottom)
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
        if !self.focused {
            return;
        }
        let footer = if n == 0 {
            " Tab chat".to_owned()
        } else {
            let action = if self.collapsed.contains(&self.files[self.selected].path) {
                "expand"
            } else {
                "fold"
            };
            let extra = match hints.width {
                56.. => " · ↑↓ scroll · ←→ pan · Tab chat",
                35.. => " · Tab chat",
                _ => "",
            };
            format!(" [ ] file · Enter {action}{extra}")
        };
        frame.render_widget(footer.fg(color), hints);
    }
}

fn split_columns(file: &FileDiff) -> bool {
    file.status == FileStatus::Modified && matches!(file.rows.first(), Some(Row::Lines { .. }))
}

fn counts(added: usize, removed: usize) -> Line<'static> {
    let mut counts = Vec::new();
    if added > 0 {
        counts.push(format!(" +{added} ").green());
    }
    if removed > 0 {
        counts.push(format!(" -{removed} ").red());
    }
    Line::from(counts).right_aligned()
}

fn draw_title(frame: &mut Frame, mut area: Rect, file: &FileDiff, selected: bool, collapsed: bool) {
    let counts = counts(file.added, file.removed);
    if area.width as usize >= counts.width() + 22 {
        frame.render_widget(&counts, area);
        area.width -= counts.width() as u16;
    }
    let pointer = if selected { "❯" } else { " " };
    let arrow = if collapsed { "▸" } else { "▾" };
    let label = match file.status {
        FileStatus::Added => " Added  ".green(),
        FileStatus::Deleted => " Deleted  ".red(),
        FileStatus::Modified => " Modified  ".cyan(),
    };
    let color = if selected {
        Color::Cyan
    } else {
        Color::DarkGray
    };
    let status = Line::from(vec![format!("{pointer}{arrow}").fg(color), label]);
    let path = file.path.to_string_lossy();
    let path = Line::from(plain_text(&path).bold());
    let width = area.width.saturating_sub(status.width() as u16);
    frame.render_widget(status, area);
    let mut name = Rect {
        x: area.right() - width,
        width,
        ..area
    };
    if path.width() > width as usize && width > 0 {
        frame.render_widget("…", name);
        name.x += 1;
        name.width -= 1;
        frame.render_widget(path.right_aligned(), name);
    } else {
        frame.render_widget(path, name);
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
    let (sign, color) = if let Some((sign, color)) = marker {
        // Pair the tint with a neutral foreground for light and dark terminal defaults.
        let tint = if color == Color::Green {
            Color::Rgb(24, 45, 40)
        } else {
            Color::Rgb(55, 33, 37)
        };
        frame
            .buffer_mut()
            .set_style(area, Style::new().bg(tint).fg(Color::Rgb(226, 232, 240)));
        (sign, color)
    } else {
        (" ", Color::DarkGray)
    };
    frame.render_widget(format!("{number:>5} {sign} ").fg(color), area);
    if area.width <= GUTTER {
        return;
    }
    area.x += GUTTER;
    area.width -= GUTTER;
    let content = Paragraph::new(plain_text(text)).scroll((0, offset));
    frame.render_widget(content, area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn report(files: &[(&str, usize)]) -> Report {
        Report {
            files: files
                .iter()
                .map(|&(name, len)| {
                    Arc::new(FileDiff {
                        path: name.into(),
                        status: FileStatus::Added,
                        rows: (0..len)
                            .map(|i| Row::Lines {
                                before: None,
                                after: Some((i + 1, format!("{name} code"))),
                                changed: true,
                            })
                            .collect(),
                        added: len,
                        removed: 0,
                        width: 12,
                    })
                })
                .collect(),
            skipped: 0,
        }
    }

    fn render(view: &mut DiffView, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(72, height)).unwrap();
        terminal.draw(|f| view.draw(f, f.area())).unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .chunks(72)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect()
    }

    #[test]
    fn brackets_wrap_and_enter_toggles_only_the_selected_file() {
        let mut view = DiffView {
            focused: true,
            ..Default::default()
        };
        view.update(Ok(report(&[("a", 2), ("b", 3), ("c", 1)])));
        render(&mut view, 14);
        view.handle(KeyCode::Char('['));
        assert_eq!(view.selected, 2);
        view.handle(KeyCode::Char(']'));
        assert_eq!(view.selected, 0);
        view.handle(KeyCode::Char(']'));
        view.handle(KeyCode::Enter);
        let screen = render(&mut view, 14);
        assert!(
            screen
                .iter()
                .any(|s| s.contains("❯▸ Added  b") && s.contains("+3"))
        );
        assert!(screen[0].contains("+6"));
        assert!(screen.last().unwrap().contains("2/3"));
        assert!(screen.iter().any(|s| s.contains("a code")));
        assert!(!screen.iter().any(|s| s.contains("b code")));
        assert!(screen.iter().any(|s| s.contains("c code")));
        view.handle(KeyCode::Char(']'));
        view.handle(KeyCode::Char('['));
        assert!(view.collapsed.contains(&PathBuf::from("b")));
        view.handle(KeyCode::Enter);
        assert!(render(&mut view, 14).iter().any(|s| s.contains("b code")));
    }

    #[test]
    fn navigation_and_folds_follow_paths_during_refresh_and_resize() {
        let mut view = DiffView::default();
        view.update(Ok(report(&[("b", 30), ("c", 15), ("d", 2)])));
        render(&mut view, 10);
        view.handle(KeyCode::Char(']'));
        assert!(render(&mut view, 10)[1].contains("❯▾ Added  c"));
        view.handle(KeyCode::Down);
        view.update(Ok(report(&[("a", 1), ("b", 3), ("c", 18), ("d", 2)])));
        let screen = render(&mut view, 10);
        assert!(screen[1].contains("❯▾ Added  c"));
        assert!(screen[2].contains("2 + c code"));
        view.handle(KeyCode::Enter);
        view.update(Ok(report(&[("b", 30), ("c", 20), ("d", 2)])));
        let screen = render(&mut view, 14);
        assert!(screen.iter().any(|s| s.contains("❯▸ Added  c")));
        assert!(!screen.iter().any(|s| s.contains("c code")));
        assert!(
            render(&mut view, 7)
                .iter()
                .any(|s| s.contains("❯▸ Added  c"))
        );
        view.update(Ok(report(&[("b", 30), ("d", 2)])));
        assert!(
            render(&mut view, 7)
                .iter()
                .any(|s| s.contains("❯▾ Added  d"))
        );
        assert!(view.collapsed.is_empty());
        view.update(Ok(report(&[])));
        for key in [KeyCode::Char('['), KeyCode::Char(']'), KeyCode::Enter] {
            view.handle(key);
        }
        assert!(render(&mut view, 7)[3].contains("No changes this session"));
    }

    #[test]
    fn added_lines_use_a_full_width_tint_and_neutral_code() {
        let mut view = DiffView::default();
        view.update(Ok(report(&[("new", 1)])));
        let mut terminal = Terminal::new(TestBackend::new(50, 7)).unwrap();
        terminal
            .draw(|frame| view.draw(frame, frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(3, 1)].fg, Color::Green);
        assert_eq!(buffer[(6, 2)].symbol(), "+");
        assert_eq!(buffer[(6, 2)].fg, Color::Green);
        assert_ne!(buffer[(8, 2)].fg, Color::Green);
        assert_ne!(buffer[(8, 2)].bg, Color::Reset);
        assert_eq!(buffer[(8, 2)].bg, buffer[(49, 2)].bg);
        assert_eq!(view.max_pan, 0);
    }
}
