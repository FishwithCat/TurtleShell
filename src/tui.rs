use std::io::stdout;
use std::mem;
use std::time::Duration;

use anyhow::{Context, Result};
use codex_core_api::{CodexThread, Op, SessionConfiguredEvent};
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyCode, KeyEventKind,
    KeyModifiers,
};
use crossterm::execute;
use futures_util::StreamExt;
use ratatui::{
    DefaultTerminal, Frame,
    layout::{Constraint, Layout, Margin, Position, Rect},
    style::{Style, Stylize},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Paragraph, Wrap},
};
use unicode_segmentation::UnicodeSegmentation;

use crate::{Update, next_update, start_turn};

mod diff_view;
use diff_view::DiffView;

pub async fn run(thread: &CodexThread, session: &SessionConfiguredEvent) -> Result<()> {
    let result = async {
        let mut terminal = ratatui::try_init()?;
        execute!(stdout(), EnableBracketedPaste)?;
        chat_loop(&mut terminal, thread, session).await
    }
    .await;
    let paste = execute!(stdout(), DisableBracketedPaste);
    let restore = ratatui::try_restore();
    result?;
    paste?;
    restore?;
    Ok(())
}

async fn chat_loop(
    terminal: &mut DefaultTerminal,
    thread: &CodexThread,
    session: &SessionConfiguredEvent,
) -> Result<()> {
    let mut events = EventStream::new();
    let mut chat = Chat::default();
    let mut changes = std::pin::pin!(crate::diff::watch(session.cwd.to_path_buf()));
    let mut animation = tokio::time::interval(Duration::from_millis(350));
    animation.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        terminal.draw(|frame| chat.draw(frame, &session.model))?;
        tokio::select! {
            event = events.next() => match chat.handle(event.context("Terminal input closed")??) {
                Action::Quit => return Ok(()),
                Action::Cancel => {
                    thread.submit(Op::Interrupt).await?;
                    chat.status = "Stopping…".into();
                }
                Action::Send => {
                    match start_turn(thread, chat.draft.text.clone()).await {
                        Ok(id) => chat.started(id),
                        Err(error) => chat.error(error),
                    }
                }
                Action::None => {}
            },
            _ = animation.tick(), if chat.waiting() => {
                chat.tick = (chat.tick + 1) % WORKING.len();
            }
            Some(result) = changes.next() => chat.diff.update(result),
            update = next_update(thread, chat.turn_id.as_deref()) => chat.update(update?),
        }
    }
}

const WORKING: [&str; 3] = ["Working.", "Working..", "Working..."];

#[derive(Clone, Copy)]
enum Role {
    User,
    Agent,
    Status,
    Error,
}

impl Role {
    fn icon(self) -> Span<'static> {
        match self {
            Self::User => "❯".cyan().bold(),
            Self::Agent => "●".green(),
            Self::Status => "●".dark_gray(),
            Self::Error => "!".red().bold(),
        }
    }

    fn style(self) -> Style {
        match self {
            Self::User => Style::new().cyan().bold(),
            Self::Agent => Style::new(),
            Self::Status => Style::new().dark_gray(),
            Self::Error => Style::new().red(),
        }
    }
}

#[derive(Default)]
struct Chat {
    diff: DiffView,
    messages: Vec<(Role, String)>,
    tick: usize,
    draft: Draft,
    turn_id: Option<String>,
    item_id: String,
    partial: String,
    status: String,
    scroll: u16,
    bottom: u16,
    page: u16,
}

#[derive(Debug, PartialEq)]
enum Action {
    None,
    Send,
    Cancel,
    Quit,
}

impl Chat {
    fn handle(&mut self, event: Event) -> Action {
        match event {
            Event::Paste(text) if !self.diff.focused => self
                .draft
                .insert(&text.replace("\r\n", "\n").replace('\r', "\n")),
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Char('c' | 'd') if ctrl => return Action::Quit,
                    KeyCode::Tab | KeyCode::BackTab => self.diff.focused = !self.diff.focused,
                    code if self.diff.focused => self.diff.handle(code),
                    KeyCode::Esc if self.turn_id.is_some() => return Action::Cancel,
                    KeyCode::Esc => return Action::Quit,
                    KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(self.page),
                    KeyCode::PageDown => {
                        self.scroll = self.scroll.saturating_add(self.page).min(self.bottom)
                    }
                    KeyCode::Enter
                        if self.turn_id.is_none() && !self.draft.text.trim().is_empty() =>
                    {
                        return Action::Send;
                    }
                    KeyCode::Char('j') if ctrl => self.draft.insert("\n"),
                    KeyCode::Char('u') if ctrl => self.draft = Draft::default(),
                    KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                        self.draft.insert(c.encode_utf8(&mut [0; 4]));
                    }
                    KeyCode::Left => self.draft.cursor = self.draft.previous(),
                    KeyCode::Right => self.draft.cursor = self.draft.next(),
                    KeyCode::Home => self.draft.cursor = 0,
                    KeyCode::End => self.draft.cursor = self.draft.text.len(),
                    KeyCode::Backspace => {
                        let start = self.draft.previous();
                        self.draft.text.drain(start..self.draft.cursor);
                        self.draft.cursor = start;
                    }
                    KeyCode::Delete => {
                        self.draft.text.drain(self.draft.cursor..self.draft.next());
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Action::None
    }

    fn started(&mut self, id: String) {
        self.messages
            .push((Role::User, mem::take(&mut self.draft).text));
        self.turn_id = Some(id);
        self.tick = 0;
        self.scroll = self.bottom;
    }

    fn error(&mut self, error: anyhow::Error) {
        self.messages.push((Role::Error, error.to_string()));
        self.scroll = self.bottom;
    }

    fn update(&mut self, update: Update) {
        match update {
            Update::Delta { item_id, text } => {
                if self.item_id != item_id {
                    self.partial.clear();
                    self.item_id = item_id;
                }
                self.partial.push_str(&text);
                self.status.clear();
            }
            Update::Status(message) => self.status = message,
            Update::Finished(result) => {
                self.turn_id = None;
                self.partial.clear();
                self.status.clear();
                match result {
                    Ok(answer) => self.messages.push((Role::Agent, answer)),
                    Err(error) => self.error(error),
                }
            }
        }
    }

    fn waiting(&self) -> bool {
        self.turn_id.is_some() && self.partial.is_empty() && self.status.is_empty()
    }

    fn draw(&mut self, frame: &mut Frame, model: &str) {
        let area = frame.area().inner(Margin::new(1, 0));
        if area.width < 4 || area.height < 7 {
            frame.render_widget("Resize terminal", area);
            return;
        }
        let area = if !self.diff.focused && self.diff.is_empty() {
            area
        } else if area.width >= 96 {
            let [chat, divider, diff] = Layout::horizontal([
                Constraint::Percentage(34),
                Constraint::Length(2),
                Constraint::Fill(1),
            ])
            .areas(area);
            frame.render_widget(Block::new().borders(Borders::RIGHT).dark_gray(), divider);
            self.diff.draw(frame, diff);
            chat
        } else if area.height >= 18 && area.width >= 38 {
            let [chat, diff] =
                Layout::vertical([Constraint::Percentage(50), Constraint::Fill(1)]).areas(area);
            self.diff.draw(frame, diff);
            chat
        } else if self.diff.focused {
            self.diff.draw(frame, area);
            return;
        } else {
            area
        };
        let (draft, cursor) = self.draft.layout(area.width - 2, (area.height - 6).min(3));
        let [header, history, input, keys] = Layout::vertical([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(draft.height() as u16 + 2),
            Constraint::Length(1),
        ])
        .areas(area);

        let details = Line::from(vec![plain_text(model), " · read-only".into()]);
        draw_bar(frame, header, "TurtleShell", details);

        let rules = Block::default()
            .borders(Borders::TOP | Borders::BOTTOM)
            .dark_gray();
        let [marker, editor] = Layout::horizontal([Constraint::Length(2), Constraint::Min(1)])
            .areas(rules.inner(input));
        frame.render_widget(rules, input);
        frame.render_widget(Role::User.icon(), marker);
        let busy = self.turn_id.is_some();
        if self.draft.text.is_empty() {
            let hint = if busy {
                "Draft a follow-up…"
            } else {
                "Ask anything…"
            };
            frame.render_widget(hint.dark_gray(), editor);
        } else {
            frame.render_widget(draft.style(Role::User.style()), editor);
        }
        if !self.diff.focused {
            frame.set_cursor_position(Position::new(editor.x + cursor.x, editor.y + cursor.y));
        }
        self.draw_history(frame, history);

        if self.diff.focused {
            draw_bar(frame, keys, "Tab chat", "Ctrl+C exit".into());
        } else {
            let actions = if busy {
                "Esc cancel"
            } else {
                "Enter send · Esc exit"
            };
            let tab = "Tab diff";
            let available = (keys.width as usize).saturating_sub(tab.len() + 1);
            if self.diff.is_empty() {
                let status = self.diff.empty_status(available);
                let mut hints = Line::from(plain_text(&status));
                if hints.width() + Line::from(actions).width() + 3 <= available {
                    hints.push_span(" · ");
                    hints.push_span(actions);
                }
                draw_bar(frame, keys, tab, hints);
            } else {
                draw_bar(frame, keys, tab, actions.into());
            }
        }
    }

    fn draw_history(&mut self, frame: &mut Frame, area: Rect) {
        let [gutter, body] =
            Layout::horizontal([Constraint::Length(2), Constraint::Min(1)]).areas(area);
        let active = if self.waiting() {
            Some((Role::Status, WORKING[self.tick]))
        } else if !self.status.is_empty() {
            Some((Role::Status, self.status.as_str()))
        } else if !self.partial.is_empty() {
            Some((Role::Agent, self.partial.as_str()))
        } else {
            None
        };

        // Keep icons in their own column so wrapped text stays aligned.
        let mut height = 0u16;
        let mut paragraphs = Vec::new();
        for (role, text) in self
            .messages
            .iter()
            .map(|(role, text)| (*role, text.as_str()))
            .chain(active)
        {
            let lines = text
                .lines()
                .map(|line| Line::from(plain_text(line)))
                .collect::<Vec<_>>();
            let paragraph = Paragraph::new(lines)
                .style(role.style())
                .wrap(Wrap { trim: false });
            let count = paragraph.line_count(body.width).min(u16::MAX as usize) as u16;
            paragraphs.push((height, count, role, paragraph));
            height = height.saturating_add(count).saturating_add(1);
        }
        let bottom = height.saturating_sub(area.height.max(2));
        if self.scroll == self.bottom || self.scroll > bottom {
            self.scroll = bottom;
        }
        self.bottom = bottom;
        self.page = area.height.saturating_sub(1).max(1);

        for (start, count, role, paragraph) in paragraphs {
            let skip = self.scroll.saturating_sub(start);
            let row = start.saturating_sub(self.scroll);
            if skip >= count || row >= body.height {
                continue;
            }
            let y = body.y + row;
            if skip == 0 {
                frame.render_widget(role.icon(), Rect::new(gutter.x, y, gutter.width, 1));
            }
            let visible = (count - skip).min(body.height - row);
            frame.render_widget(
                paragraph.scroll((skip, 0)),
                Rect::new(body.x, y, body.width, visible),
            );
        }
    }
}

fn draw_bar(frame: &mut Frame, area: Rect, left: &str, right: Line<'_>) {
    frame.render_widget(left.dark_gray(), area);
    if left.len() + right.width() < area.width as usize {
        frame.render_widget(right.right_aligned().dark_gray(), area);
    }
}

// Never let control sequences from model output or a paste reach the terminal.
fn plain_text(line: &str) -> Span<'_> {
    if line.contains(char::is_control) {
        Span::raw(line.replace(char::is_control, " "))
    } else {
        Span::raw(line)
    }
}

#[derive(Default)]
struct Draft {
    text: String,
    cursor: usize,
}

impl Draft {
    fn insert(&mut self, text: &str) {
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    fn previous(&self) -> usize {
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next(&self) -> usize {
        self.cursor
            + self.text[self.cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }

    fn layout(&self, max_width: u16, max_height: u16) -> (Text<'_>, Position) {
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
                rows.push(Line::from(plain_text(&self.text[start..i])));
                start = i;
                column = 0;
            }
            if i <= self.cursor {
                cursor = (column, rows.len());
            }
            if g == "\n" {
                rows.push(Line::from(plain_text(&self.text[start..i])));
                start = i + 1;
                column = 0;
            } else {
                column += width;
            }
        }
        rows.push(Line::from(plain_text(&self.text[start..])));
        let offset = (cursor.1 + 1).saturating_sub(max_height as usize);
        let mut visible = rows.split_off(offset);
        visible.truncate(max_height as usize);
        (
            Text::from(visible),
            Position::new(cursor.0, (cursor.1 - offset) as u16),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;
    use ratatui::style::{Color, Modifier};
    use ratatui::{Terminal, backend::TestBackend};

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn compact_chat_keeps_icons_and_wrapped_messages_aligned() {
        let mut chat = Chat::default();
        let mut terminal = Terminal::new(TestBackend::new(40, 14)).unwrap();
        chat.draft.insert("Where do I start?");
        chat.started("turn1".into());
        assert!(chat.waiting());
        terminal.draw(|frame| chat.draw(frame, "gpt-5.5")).unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(1, 4)].fg, Color::DarkGray);
        assert_eq!(buffer[(3, 4)].symbol(), "W");

        let answer = "Start by reading the main function in src/main.rs.";
        chat.update(Update::Delta {
            item_id: "answer".into(),
            text: answer.into(),
        });
        assert!(!chat.waiting());
        chat.draft.insert("Next\nquestion");
        terminal.draw(|frame| chat.draw(frame, "gpt-5.5")).unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(1, 2)].symbol(), "❯");
        assert_eq!(buffer[(3, 2)].fg, Color::Cyan);
        assert!(buffer[(3, 2)].modifier.contains(Modifier::BOLD));
        assert_eq!(buffer[(1, 4)].symbol(), "●");
        assert_eq!(buffer[(1, 4)].fg, Color::Green);
        assert_eq!(buffer[(3, 4)].fg, Color::Reset);
        assert_eq!(buffer[(1, 5)].symbol(), " ");
        assert_ne!(buffer[(3, 5)].symbol(), " ");
        assert_eq!(buffer[(1, 10)].symbol(), "❯");
        assert_eq!(buffer[(3, 11)].symbol(), "q");
        chat.update(Update::Finished(Ok(answer.into())));
        terminal.draw(|frame| chat.draw(frame, "gpt-5.5")).unwrap();
        assert_eq!(terminal.backend().buffer()[(1, 4)].symbol(), "●");
    }

    #[test]
    fn paste_and_edit_multiline_unicode_without_submitting() {
        let mut chat = Chat::default();
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::None);
        assert_eq!(
            chat.handle(Event::Paste("one\r\n🐢e\u{301}!".into())),
            Action::None
        );
        chat.handle(key(KeyCode::Left));
        chat.handle(key(KeyCode::Backspace));
        chat.handle(key(KeyCode::Char('?')));
        chat.handle(key(KeyCode::Delete));
        assert_eq!(chat.draft.text, "one\n🐢?");
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::Send);
    }

    #[test]
    fn final_answer_replaces_stream_and_preserves_follow_up() {
        let mut chat = Chat::default();
        chat.draft.insert("first question");
        chat.started("turn1".into());
        for (item, text) in [("progress", "checking"), ("answer", "a"), ("answer", "b")] {
            chat.update(Update::Delta {
                item_id: item.into(),
                text: text.into(),
            });
        }
        assert_eq!(chat.partial, "ab");
        chat.draft.insert("follow-up");
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::None);
        chat.update(Update::Finished(Ok("abc".into())));
        assert_eq!(chat.messages.len(), 2);
        assert_eq!(chat.messages[0].1, "first question");
        assert_eq!(chat.messages[1].1, "abc");
        assert!(chat.partial.is_empty());
        assert_eq!(chat.draft.text, "follow-up");
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::Send);
    }

    #[test]
    fn escape_cancels_active_turn_and_exits_idle_chat() {
        let mut chat = Chat::default();
        chat.draft.insert("question");
        chat.started("turn1".into());
        assert_eq!(chat.handle(key(KeyCode::Esc)), Action::Cancel);
        chat.update(Update::Finished(Err(anyhow::anyhow!("aborted"))));
        assert_eq!(chat.messages.last().unwrap().1, "aborted");
        assert_eq!(chat.handle(key(KeyCode::Esc)), Action::Quit);
    }

    #[test]
    fn scrolls_wrapped_history_and_follows_new_replies_at_bottom() {
        let mut chat = Chat::default();
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        chat.draft.insert("question");
        chat.started("turn1".into());
        chat.update(Update::Delta {
            item_id: "item".into(),
            text: "word ".repeat(120),
        });
        terminal.draw(|frame| chat.draw(frame, "model")).unwrap();
        assert!(chat.bottom > 0);
        assert_eq!(chat.scroll, chat.bottom);
        chat.handle(key(KeyCode::PageUp));
        let offset = chat.scroll;
        assert!(offset < chat.bottom);
        chat.update(Update::Finished(Ok("word ".repeat(140))));
        terminal.draw(|frame| chat.draw(frame, "model")).unwrap();
        assert_eq!(chat.scroll, offset);
        chat.handle(key(KeyCode::PageDown));
        chat.handle(key(KeyCode::PageDown));
        assert_eq!(chat.scroll, chat.bottom);
    }

    fn render(chat: &mut Chat, w: u16, h: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|frame| chat.draw(frame, "gpt-5.5")).unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .chunks(w as usize)
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
            .collect()
    }

    async fn refresh(
        chat: &mut Chat,
        stream: &mut (impl futures_util::Stream<Item = Result<crate::diff::Report>> + Unpin),
    ) {
        let report = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap();
        chat.diff.update(report);
    }

    #[tokio::test]
    async fn new_file_opens_the_diff_and_undo_returns_to_the_draft() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.rs");
        let mut stream = std::pin::pin!(crate::diff::watch(dir.path().to_owned()));
        let mut chat = Chat::default();
        chat.draft.insert("draft");
        assert!(render(&mut chat, 120, 18)[17].contains("Reading session files"));
        refresh(&mut chat, &mut stream).await;
        for (w, h) in [(120, 18), (80, 24), (28, 12)] {
            let screen = render(&mut chat, w, h);
            assert!(screen.last().unwrap().contains("No changes"));
            assert!(!screen.iter().any(|line| line.contains("Session diff")));
            assert!(screen[h as usize - 3].contains("draft"));
            chat.handle(key(KeyCode::Tab));
            assert!(
                render(&mut chat, w, h)
                    .iter()
                    .any(|line| line.contains("Session diff"))
            );
            chat.handle(key(KeyCode::Esc));
        }

        std::fs::write(&path, "").unwrap();
        refresh(&mut chat, &mut stream).await;
        let screen = render(&mut chat, 120, 18).join("\n");
        assert!(screen.contains("Added  new.rs") && screen.contains("Empty file"));
        assert!(!screen.contains("Session start") && !screen.contains("+0"));
        chat.handle(key(KeyCode::Char('!')));
        assert_eq!(chat.draft.text, "draft!");

        std::fs::write(&path, "fn main() {}\n").unwrap();
        refresh(&mut chat, &mut stream).await;
        let screen = render(&mut chat, 80, 24);
        assert!(
            screen
                .iter()
                .any(|s| s.trim_start().starts_with("1 + fn main() {}"))
        );
        assert!(!screen.iter().any(|s| s.contains("Empty file")));
        chat.handle(key(KeyCode::Tab));
        std::fs::remove_file(&path).unwrap();
        refresh(&mut chat, &mut stream).await;
        assert!(!chat.diff.focused);
        let screen = render(&mut chat, 80, 24);
        assert!(screen[23].contains("No changes this session"));
        assert!(screen[21].contains("draft!"));
    }

    #[tokio::test]
    async fn mixed_diff_only_splits_modified_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let old = "removed text that spans more than half the diff";
        let new = "added text that spans more than half the diff";
        std::fs::write(root.join("b"), "original\n").unwrap();
        std::fs::write(root.join("c"), format!("{old}\n")).unwrap();
        let mut stream = std::pin::pin!(crate::diff::watch(root.to_owned()));
        let mut chat = Chat::default();
        refresh(&mut chat, &mut stream).await;
        std::fs::write(root.join("a"), format!("{new}\n")).unwrap();
        std::fs::write(
            root.join("b"),
            "replacement text that needs horizontal scrolling\n",
        )
        .unwrap();
        std::fs::remove_file(root.join("c")).unwrap();
        refresh(&mut chat, &mut stream).await;

        let screen = render(&mut chat, 80, 30);
        assert!(screen[15].contains("+2") && screen[15].contains("-2"));
        assert!(screen[16].contains("Added  a"));
        assert!(screen[17].contains(new) && !screen[17].contains('│'));
        assert!(screen[18].contains("Modified  b"));
        assert!(screen[19].contains("Session start") && screen[19].contains("Current"));
        assert!(screen[20].contains("original") && screen[20].contains("replacement"));
        assert!(screen[21].contains("Deleted  c"));
        assert!(screen[22].contains(old) && !screen[22].contains('│'));
        chat.handle(key(KeyCode::Tab));
        chat.handle(key(KeyCode::Char(']')));
        chat.handle(key(KeyCode::Right));
        let panned = render(&mut chat, 80, 30);
        assert_ne!(panned[20], screen[20]);
        assert_eq!(panned[17], screen[17]);
        assert_eq!(panned[22], screen[22]);
        chat.handle(key(KeyCode::Enter));
        let folded = render(&mut chat, 80, 30);
        assert!(folded[19].contains("Deleted  c"));
        assert!(!folded.iter().any(|s| s.contains("Session start")));
    }

    #[tokio::test]
    async fn session_diff_is_live_and_keeps_both_sides_in_sync() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.rs");
        std::fs::write(&path, "before   old text that needs horizontal scrolling\n").unwrap();
        let mut stream = std::pin::pin!(crate::diff::watch(dir.path().to_owned()));
        let mut chat = Chat::default();
        chat.draft.insert("keep typing");
        refresh(&mut chat, &mut stream).await;
        std::fs::write(
            &path,
            format!(
                "after    new text that needs horizontal scrolling\n{}last\n",
                "more\n".repeat(24)
            ),
        )
        .unwrap();
        refresh(&mut chat, &mut stream).await;
        for (width, height) in [(120, 18), (80, 24)] {
            let screen = render(&mut chat, width, height);
            assert!(screen.iter().any(|s| s.contains("keep typing")));
            assert!(
                screen
                    .iter()
                    .any(|s| s.contains("Session start") && s.contains("Current"))
            );
            assert!(
                screen
                    .iter()
                    .any(|s| s.contains("1 - before") && s.contains("1 + after"))
            );
        }
        chat.handle(key(KeyCode::Tab));
        chat.handle(key(KeyCode::Char('x')));
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::None);
        let folded = render(&mut chat, 80, 24);
        assert!(
            folded.iter().any(|s| s.contains("❯▸ Modified  demo.rs")
                && s.contains("+26")
                && s.contains("-1"))
        );
        assert!(
            !folded
                .iter()
                .any(|s| s.contains("before") || s.contains("after"))
        );
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::None);
        render(&mut chat, 80, 24);
        chat.handle(key(KeyCode::Right));
        let screen = render(&mut chat, 80, 24);
        assert!(
            screen
                .iter()
                .any(|s| s.contains("old text") && s.contains("new text"))
        );
        chat.handle(key(KeyCode::Left));
        chat.handle(key(KeyCode::End));
        let screen = render(&mut chat, 80, 24);
        assert!(screen.iter().any(|s| s.contains("Modified  demo.rs")));
        assert!(screen.iter().any(|s| s.contains("26 + last")));
        chat.handle(key(KeyCode::Home));
        assert!(
            render(&mut chat, 40, 12)
                .iter()
                .any(|s| s.contains("before") && s.contains("after"))
        );
        assert_eq!(chat.handle(key(KeyCode::Esc)), Action::None);
        assert_eq!(chat.draft.text, "keep typing");
        chat.handle(key(KeyCode::Char('[')));
        chat.handle(key(KeyCode::Char(']')));
        assert_eq!(chat.draft.text, "keep typing[]");
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::Send);
    }
}
