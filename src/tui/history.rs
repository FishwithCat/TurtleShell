//! Chat selection uses absolute (wrapped row, column) positions. Rendering and
//! copying share the same grapheme boundaries, including across scrolls.
use std::{
    io::{self, Write},
    ops::Range,
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use crossterm::event::{MouseButton, MouseEventKind};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::{Modifier, Style, Stylize},
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

use super::{Action, Role, T, paths};

type Point = (u16, u16);

pub(super) fn remote() -> bool {
    std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some()
}

#[derive(Default)]
pub(super) struct Selection {
    area: Rect,
    anchor: Option<Point>,
    // Ordered, half-open cell range. The anchor is set only during a drag.
    range: Option<(Point, Point)>,
    text: String,
    copy_pending: bool,
    targets: Vec<(Rect, Arc<Path>)>,
}

impl Selection {
    pub fn target(&self, pointer: Position) -> Option<&Path> {
        self.targets
            .iter()
            .find(|(area, _)| area.contains(pointer))
            .map(|(_, path)| path.as_ref())
    }

    pub fn mouse(&mut self, kind: MouseEventKind, pointer: Position, scroll: u16) {
        if self.area.is_empty() {
            return;
        }
        let area = self.area;
        let (y, x) = if pointer.y < area.y {
            (0, 0)
        } else if pointer.y >= area.bottom() {
            (area.height - 1, area.width - 1)
        } else {
            (
                pointer.y - area.y,
                pointer.x.saturating_sub(area.x).min(area.width - 1),
            )
        };
        let point = (scroll.saturating_add(y), x);
        match kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.clear();
                if self.area.contains(pointer) {
                    self.anchor = Some(point);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
                if let Some(anchor) = self.anchor =>
            {
                if anchor != point || self.range.is_some() {
                    let (y, x) = anchor.max(point);
                    self.range = Some((anchor.min(point), (y, x + 1)));
                }
                if matches!(kind, MouseEventKind::Up(_)) {
                    self.anchor = None;
                    self.copy_pending = self.selected();
                }
            }
            _ => {}
        }
    }

    pub fn clear(&mut self) {
        self.anchor = None;
        self.range = None;
        self.copy_pending = false;
        self.text.clear();
    }

    pub fn active(&self) -> bool {
        self.anchor.is_some() || self.selected()
    }

    pub fn selected(&self) -> bool {
        self.range.is_some()
    }

    pub fn hint(&self) -> &'static str {
        if self.anchor.is_some() {
            "Release to copy · Esc cancel"
        } else if self.copy_pending {
            "Copying…"
        } else {
            "Copy sent · Esc clear"
        }
    }

    // The release can land on a different cell than the last drag event.
    // Read the final range after drawing it, exactly once per release.
    pub fn take_pending_copy(&mut self) -> Option<Action> {
        if !std::mem::take(&mut self.copy_pending) {
            return None;
        }
        if self.text.trim().is_empty() {
            self.clear();
            return Some(Action::None);
        }
        Some(Action::Copy(std::mem::take(&mut self.text)))
    }

    pub fn take(&mut self) -> String {
        let text = std::mem::take(&mut self.text);
        self.clear();
        text
    }

    pub fn draw(
        &mut self,
        frame: &mut Frame,
        gutter: Rect,
        area: Rect,
        scroll: u16,
        lines: Vec<HistoryLine>,
    ) {
        if self.area.width != area.width {
            self.clear();
        }
        self.text.clear();
        self.targets.clear();
        let range = self.range;
        let mut row = 0u16;
        for line in lines {
            let start = row;
            row = row.saturating_add(line.height());
            let visible = row > scroll && start < scroll.saturating_add(area.height);
            let selected = range.is_some_and(|(a, b)| row > a.0 && start <= b.0);
            if !visible && !selected {
                continue;
            }
            let mut symbols = line
                .text
                .styled_graphemes(line.style)
                .enumerate()
                .peekable();
            let mut links = line.links.iter().peekable();
            for y in start..row {
                let screen = y
                    .checked_sub(scroll)
                    .filter(|&i| i < area.height)
                    .map(|i| area.y + i);
                if let Some(screen) = screen {
                    frame.buffer_mut().set_style(
                        Rect::new(gutter.x, screen, gutter.width + area.width, 1),
                        line.style,
                    );
                    if y == start
                        && let Some(icon) = &line.icon
                    {
                        frame.render_widget(icon, Rect::new(gutter.x, screen, gutter.width, 1));
                    }
                }
                if y == start && range.is_some_and(|(a, b)| a.0 < y && y <= b.0) {
                    self.text.push('\n');
                }
                let end = line
                    .breaks
                    .get(usize::from(y - start))
                    .copied()
                    .unwrap_or(usize::MAX);
                let mut x = 0u16;
                while let Some((index, g)) = symbols.next_if(|(i, _)| *i < end) {
                    let width = g.symbol.width() as u16;
                    let next = x.saturating_add(width);
                    while links.next_if(|(range, _)| range.end <= index).is_some() {}
                    let target = links
                        .peek()
                        .copied()
                        .filter(|(range, _)| range.contains(&index));
                    let highlight = line.copyable.contains(&index)
                        && range.is_some_and(|(a, b)| (y, next) > a && (y, x) < b);
                    if highlight {
                        self.text.push_str(g.symbol);
                    }
                    if let Some(screen) = screen
                        && width > 0
                        && next <= area.width
                    {
                        if let Some((_, path)) = target {
                            let rect = Rect::new(area.x + x, screen, width, 1);
                            if let Some((prev, last)) = self.targets.last_mut()
                                && prev.y == screen
                                && prev.right() == rect.x
                                && Arc::ptr_eq(last, path)
                            {
                                prev.width += width;
                            } else {
                                self.targets.push((rect, path.clone()));
                            }
                        }
                        frame.buffer_mut()[(area.x + x, screen)]
                            .set_symbol(g.symbol)
                            .set_style(if highlight {
                                g.style.reversed()
                            } else {
                                g.style
                            });
                    }
                    x = next;
                }
                // Don't extend a released selection into future streaming text.
                if self.anchor.is_none()
                    && let Some((_, end)) = &mut self.range
                    && end.0 == y
                {
                    end.1 = end.1.min(x);
                }
            }
        }
        self.area = Rect {
            height: area.height.min(row.saturating_sub(scroll)),
            ..area
        };
        if self.area.is_empty() {
            self.clear();
        }
    }
}

#[derive(Default)]
pub(super) struct HistoryLine<'a> {
    text: Line<'a>,
    links: Vec<(Range<usize>, Arc<Path>)>,
    style: Style,
    icon: Option<Span<'static>>,
    copyable: Range<usize>,
    breaks: Vec<usize>,
}

impl<'a> HistoryLine<'a> {
    pub fn new(
        mut text: Line<'a>,
        role: Role,
        first: bool,
        width: u16,
        suffix: Option<Span<'static>>,
    ) -> Self {
        let style = text.style.bg.map_or(role.style(), |color| T.panel(color));
        let mut links = Vec::new();
        // Only explicit file spans in completed replies and file activities
        // participate in hit testing. Use the same grapheme indices as wrapping.
        let linked = |span: &Span<'_>| span.style.add_modifier.contains(Modifier::UNDERLINED);
        if matches!(role, Role::Streaming) {
            for span in &mut text.spans {
                span.style.add_modifier.remove(Modifier::UNDERLINED);
            }
        } else if matches!(role, Role::Agent | Role::File(_)) && text.spans.iter().any(linked) {
            let mut start = 0;
            for span in &text.spans {
                let end = start + span.styled_graphemes(style).count();
                if linked(span) {
                    let path = if matches!(role, Role::Agent) {
                        paths::location(&span.content)
                    } else {
                        &span.content
                    };
                    links.push((start..end, Arc::from(Path::new(path))));
                }
                start = end;
            }
        }
        // The vertical rule at the start of a fenced code line is decoration.
        let prefix = if text.style.bg.is_some() { 2 } else { 0 };
        // A copied shell command should be usable without stripping its status.
        let end = if let Some(suffix) = suffix {
            let end = text.styled_graphemes(style).count();
            text.push_span(suffix);
            end
        } else {
            usize::MAX
        };
        let mut breaks = Vec::new();
        let mut column = 0;
        let mut word = None;
        for (i, g) in text.styled_graphemes(style).enumerate() {
            let size = g.symbol.width();
            if g.symbol.chars().all(char::is_whitespace) {
                word = None;
                // A separator after an exactly full row belongs to the soft
                // break, not the start of the next word.
                if column == usize::from(width) {
                    continue;
                }
            } else {
                word.get_or_insert((i, column));
            }
            if column + size > usize::from(width) && column > 0 {
                // Prefer the previous word boundary. Split oversized words only
                // between graphemes. Keep spaces in the source for copying.
                let (split, used) = word
                    .filter(|&(_, x)| x > 0 && column - x + size <= usize::from(width))
                    .unwrap_or((i, column));
                breaks.push(split);
                column -= used;
                word = Some((split, 0));
            }
            column += size;
        }
        Self {
            text,
            links,
            style,
            icon: first.then(|| role.icon()),
            copyable: prefix..end,
            breaks,
        }
    }

    pub fn height(&self) -> u16 {
        (self.breaks.len() + 1).min(u16::MAX as usize) as u16
    }
}

pub(super) fn copy(text: &str) -> io::Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    // On SSH the clipboard belongs to the client terminal, not the host.
    if !remote() && cfg!(target_os = "macos") {
        let mut child = Command::new("/usr/bin/pbcopy")
            .stdin(Stdio::piped())
            .spawn()?;
        let result = child.stdin.take().unwrap().write_all(text.as_bytes());
        let status = child.wait()?;
        result?;
        if !status.success() {
            return Err(io::Error::other("pbcopy failed"));
        }
        return Ok(());
    }
    let mut out = io::stdout().lock();
    write!(out, "\x1b]52;c;{}\x07", STANDARD.encode(text))?;
    out.flush()
}
