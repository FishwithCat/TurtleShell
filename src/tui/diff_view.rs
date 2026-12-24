use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Stylize},
    text::Line,
    widgets::{Block, Borders, Clear, Paragraph},
};

use super::plain_text;
use crate::diff::{FileDiff, Report, Row};

const GUTTER: u16 = 8;

#[derive(Default)]
pub(super) struct DiffView {
    pub focused: bool,
    files: Vec<Arc<FileDiff>>,
    collapsed: BTreeSet<PathBuf>,
    starts: Vec<usize>,
    selected: usize,
    message: Option<String>,
    scroll: usize,
    bottom: usize,
    page: usize,
    horizontal: u16,
    skipped: usize,
    widest: u16,
    rows: usize,
    max_pan: u16,
    removed: usize,
    added: usize,
}

impl DiffView {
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
                self.message = Some("No changes since chat opened".into());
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
                    ..Self::default()
                };
                self.message = Some(format!("Diff unavailable · {error}"));
            }
        }
    }

    fn reflow(&mut self) {
        self.starts.clear();
        self.rows = 0;
        self.widest = 0;
        for file in &self.files {
            self.starts.push(self.rows);
            self.rows += 1;
            if !self.collapsed.contains(&file.path) {
                self.rows += file.rows.len();
                self.widest = self.widest.max(file.width);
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
        frame.render_widget(Block::new().borders(Borders::LEFT).fg(color), rule);
        frame.render_widget(" Session start".fg(color).bold(), left.intersection(header));
        frame.render_widget(" Current".fg(color).bold(), right.intersection(header));
        if left.width >= 22 {
            frame.render_widget(
                Line::from(format!("-{} ", self.removed))
                    .right_aligned()
                    .red(),
                left.intersection(header),
            );
            frame.render_widget(
                Line::from(format!("+{} ", self.added))
                    .right_aligned()
                    .green(),
                right.intersection(header),
            );
        }

        self.max_pan = self
            .widest
            .saturating_sub(left.width.min(right.width).saturating_sub(GUTTER));
        self.horizontal = self.horizontal.min(self.max_pan);
        self.page = usize::from(body.height.saturating_sub(2).max(1));
        self.bottom = self.rows.saturating_sub(body.height.into());
        self.scroll = self.scroll.min(self.bottom);
        if let Some(&start) = self.starts.get(self.selected)
            && start >= self.scroll + usize::from(body.height) - 1
        {
            self.scroll = start.min(self.bottom);
        }
        let mut lines = body.rows();
        if self.files.is_empty() {
            let message = self.message.as_deref().unwrap_or("Reading session files…");
            let line = lines.next().unwrap();
            frame.render_widget(Clear, line);
            frame.render_widget(format!(" {message}").dark_gray(), line);
        }
        for (index, file) in self.files.iter().enumerate().skip(self.top_file()) {
            let Some(title) = lines.next() else { break };
            // Keep the filename visible when the viewport starts inside a hunk.
            let collapsed = self.collapsed.contains(&file.path);
            draw_title(frame, title, file, index == self.selected, collapsed);
            if collapsed {
                continue;
            }
            let skip = self.scroll.saturating_sub(self.starts[index]);
            for (row, line) in file.rows[skip..].iter().zip(&mut lines) {
                match row {
                    Row::Note(note) => {
                        frame.render_widget(Clear, line);
                        frame.render_widget(format!("   {note}").dark_gray(), line);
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
                                    column.intersection(line),
                                    *number,
                                    text,
                                    marker,
                                    self.horizontal,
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
        frame.render_widget(Clear, keys);
        let n = self.files.len();
        let mut summary = if self.focused && n > 0 {
            format!("{}/{n}", self.selected + 1)
        } else if n == 1 {
            "1 file".into()
        } else {
            format!("{n} files")
        };
        if self.skipped > 0 {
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
        let footer = if !self.focused {
            " Session diff".to_owned()
        } else if n == 0 {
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

fn draw_title(frame: &mut Frame, mut area: Rect, file: &FileDiff, selected: bool, collapsed: bool) {
    frame.render_widget(Clear, area);
    let mut counts = Vec::new();
    if file.added > 0 {
        counts.push(format!(" +{} ", file.added).green());
    }
    if file.removed > 0 {
        counts.push(format!(" -{} ", file.removed).red());
    }
    let counts = Line::from(counts).right_aligned();
    if area.width as usize >= counts.width() + 22 {
        frame.render_widget(&counts, area);
        area.width -= counts.width() as u16;
    }
    let pointer = if selected { "❯" } else { " " };
    let arrow = if collapsed { "▸" } else { "▾" };
    let status = format!("{pointer}{arrow} {}  ", file.status);
    let path = file.path.to_string_lossy();
    let path = Line::from(plain_text(&path).bold());
    let width = area
        .width
        .saturating_sub(Line::from(status.as_str()).width() as u16);
    if selected {
        frame.render_widget(status.cyan(), area);
    } else {
        frame.render_widget(status.dark_gray(), area);
    }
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
    let (sign, color) = marker.unwrap_or((" ", Color::DarkGray));
    frame.render_widget(format!("{number:>5} {sign} ").fg(color), area);
    if area.width <= GUTTER {
        return;
    }
    area.x += GUTTER;
    area.width -= GUTTER;
    let content = Paragraph::new(plain_text(text)).scroll((0, offset));
    frame.render_widget(
        if marker.is_some() {
            content.fg(color)
        } else {
            content
        },
        area,
    );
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
                        status: "Added",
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
        assert!(render(&mut view, 7)[1].contains("No changes"));
    }
}
