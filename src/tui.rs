use std::collections::VecDeque;
use std::future::ready;
use std::io::stdout;
use std::mem;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind,
};
use crossterm::execute;
use futures_util::{StreamExt, TryStreamExt};
use ratatui::{
    DefaultTerminal, Frame,
    layout::{Constraint, Layout, Margin, Position, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Paragraph, Wrap},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    Session, Update,
    credentials::{self, Secret},
    prompt::{Prompt, Reply},
    rpc::RequestId,
    session::{MissingKey, Selection, SessionInfo},
};

mod command;
mod diff_view;
mod markdown;
mod model_picker;
use diff_view::DiffView;
use model_picker::ModelPicker;

// Single-prompt mode normally uses echoed terminal input. Keep secrets off screen.
pub fn read_hidden_line() -> Result<String> {
    use crossterm::terminal::{disable_raw_mode, enable_raw_mode};

    enable_raw_mode()?;
    let result = (|| {
        let mut line = Draft::default();
        loop {
            if let Event::Key(key) = crossterm::event::read()? {
                if key.kind == KeyEventKind::Release {
                    continue;
                }
                match key.code {
                    KeyCode::Enter => return Ok(line.text),
                    KeyCode::Esc => return Ok(String::new()),
                    KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        anyhow::bail!("Input cancelled.")
                    }
                    _ => line.edit(key),
                }
            }
        }
    })();
    disable_raw_mode()?;
    eprintln!();
    result
}

// Keep secret input separate from chat drafts, history and debug-printable actions.
async fn request_key(
    terminal: &mut DefaultTerminal,
    events: &mut (impl futures_util::Stream<Item = std::io::Result<Event>> + Unpin),
) -> Result<Option<Secret>> {
    let mut value = Secret::default();
    loop {
        terminal.draw(|frame| {
            let area = frame.area().inner(Margin::new(1, 0));
            let content = vec![
                Line::from("DeepSeek API Key".bold()),
                Line::from("Used only for this run. Enter to continue, Esc to cancel.".dark_gray()),
                Line::from(format!("❯ {}", "•".repeat(value.chars().count().min(60))).cyan()),
            ];
            frame.render_widget(Paragraph::new(content).wrap(Wrap { trim: false }), area);
        })?;
        match events.next().await.context("Terminal input closed")?? {
            Event::Paste(text) => value.push_str(Secret::new(text).trim()),
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Esc => return Ok(None),
                    KeyCode::Char('c' | 'd') if ctrl => return Ok(None),
                    KeyCode::Char('u') if ctrl => value.clear(),
                    KeyCode::Backspace => {
                        value.pop();
                    }
                    KeyCode::Enter => {
                        if let Some(key) = credentials::key(&value) {
                            return Ok(Some(key));
                        }
                    }
                    KeyCode::Char(c) if !ctrl && !c.is_control() => value.push(c),
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

pub async fn run<F: Future<Output = Result<Session>>>(
    start: impl Fn(Option<Secret>) -> F,
) -> Result<()> {
    let mut connected = None;
    let result = async {
        let mut terminal = ratatui::try_init()?;
        execute!(stdout(), EnableBracketedPaste, EnableMouseCapture)?;
        chat_loop(&mut terminal, start, &mut connected).await
    }
    .await;
    let input = execute!(stdout(), DisableMouseCapture, DisableBracketedPaste);
    let restore = ratatui::try_restore();
    let shutdown = match connected {
        Some(session) => session.shutdown().await,
        None => Ok(()),
    };
    result?;
    input?;
    restore?;
    shutdown.context("Failed to close the Codex session")
}

async fn chat_loop<F: Future<Output = Result<Session>>>(
    terminal: &mut DefaultTerminal,
    start: impl Fn(Option<Secret>) -> F,
    connected: &mut Option<Session>,
) -> Result<()> {
    // Mouse capture also reports every pointer movement. Only redraw for wheel input.
    let mut events = EventStream::new().try_filter(|event| {
        ready(match event {
            Event::Mouse(mouse) => wheel_key(mouse.kind).is_some(),
            _ => true,
        })
    });
    let mut chat = Chat::default();
    // Keep one startup future alive across redraws. Quitting drops it and its child process.
    let mut connecting = std::pin::pin!(start(None));
    let mut action = Action::None;
    let session = loop {
        terminal.draw(|frame| chat.draw_connecting(frame, &action))?;
        tokio::select! {
            result = &mut connecting => match result {
                Err(err) if err.is::<MissingKey>() => {
                    let Some(key) = request_key(terminal, &mut events).await? else {return Ok(())};
                    connecting.set(start(Some(key)));
                }
                result => break connected.insert(result?),
            },
            event = events.next() => {
                let event = event.context("Terminal input closed")??;
                action = chat.connecting_input(event, action);
                if action == Action::Quit {
                    return Ok(());
                }
            }
        }
    };

    let mut changes = std::pin::pin!(crate::diff::watch(session.info().cwd.clone()));
    loop {
        match action {
            Action::Quit => return Ok(()),
            Action::Cancel => {
                if let Some(id) = &chat.turn_id {
                    match session.interrupt(id).await {
                        Ok(()) => chat.status = STOPPING.into(),
                        Err(error) => chat.error(error),
                    }
                }
            }
            Action::Send => match session.start_turn(chat.draft.text.clone()).await {
                Ok(id) => chat.started(id),
                Err(error) => chat.error(error),
            },
            Action::ChooseModel => {
                let models = session.models().await;
                match models.and_then(|models| ModelPicker::new(models, session.info())) {
                    Ok(picker) => chat.picker = Some(picker),
                    Err(error) => chat.error(error),
                }
            }
            Action::ApplyModel(selection) => {
                if session.will_summarize(&selection) {
                    terminal.draw(|frame| {
                        chat.draw(frame, session.info());
                        if let Some([_, footer]) = Chat::chat_area(frame) {
                            frame.render_widget(ratatui::widgets::Clear, footer);
                            frame.render_widget(
                                "● Summarizing older turns before switching…".cyan(),
                                footer,
                            );
                        }
                    })?;
                }
                let result = session.set_model(selection.clone(), None).await;
                match result {
                    Err(error) if error.is::<MissingKey>() => {
                        if let Some(key) = request_key(terminal, &mut events).await?
                            && let Err(error) = session.set_model(selection, Some(&key)).await
                        {
                            chat.error(error);
                        }
                    }
                    Err(error) => chat.error(error),
                    Ok(()) => {}
                }
            }
            Action::New => match session.new_chat().await {
                Ok(()) => chat.reset_conversation(),
                Err(error) => chat.error(error),
            },
            Action::Respond(id, response) => {
                if let Err(error) = session.respond(id, response).await {
                    chat.error(error);
                }
            }
            Action::None => {}
        }
        terminal.draw(|frame| chat.draw(frame, session.info()))?;
        action = tokio::select! {
            event = events.next() => chat.handle(event.context("Terminal input closed")??),
            Some(result) = changes.next() => {
                chat.diff.update(result);
                Action::None
            }
            event = session.next_event() => {
                if let Some(update) = session.handle_event(event?, chat.turn_id.as_deref()).await? {
                    chat.update(update);
                }
                Action::None
            }
        };
    }
}

fn wheel_key(kind: MouseEventKind) -> Option<KeyCode> {
    match kind {
        MouseEventKind::ScrollUp => Some(KeyCode::Up),
        MouseEventKind::ScrollDown => Some(KeyCode::Down),
        MouseEventKind::ScrollLeft => Some(KeyCode::Left),
        MouseEventKind::ScrollRight => Some(KeyCode::Right),
        _ => None,
    }
}

const STOPPING: &str = "Stopping…";

#[derive(Clone, Copy)]
enum Role {
    User,
    Agent,
    Status,
    Command,
    Error,
}

impl Role {
    fn icon(self) -> Span<'static> {
        match self {
            Self::User => "❯".cyan().bold(),
            Self::Agent => "●".green(),
            Self::Status => "●".dark_gray(),
            Self::Command => "$".cyan().bold(),
            Self::Error => "!".red().bold(),
        }
    }

    fn style(self) -> Style {
        match self {
            Self::User | Self::Agent | Self::Command => Style::new(),
            Self::Status => Style::new().dark_gray(),
            Self::Error => Style::new().red(),
        }
    }
}

#[derive(Default)]
struct Chat {
    diff: DiffView,
    diff_area: Rect,
    picker: Option<ModelPicker>,
    messages: Vec<(Role, String)>,
    draft: Draft,
    prompts: VecDeque<Prompt>,
    reply: Draft,
    review_scroll: u16,
    turn_id: Option<String>,
    item_id: String,
    partial: String,
    status: String,
    commands: Vec<(String, Vec<String>)>,
    scroll: u16,
    bottom: u16,
    page: u16,
}

#[derive(Debug, PartialEq)]
enum Action {
    None,
    Send,
    ChooseModel,
    New,
    ApplyModel(Selection),
    Respond(RequestId, Reply),
    Cancel,
    Quit,
}

impl Chat {
    fn connecting_input(&mut self, event: Event, queued: Action) -> Action {
        if queued == Action::None {
            return self.handle(event);
        }
        // Freeze the queued draft so later keystrokes cannot change what gets sent.
        if let Event::Key(key) = event
            && key.kind != KeyEventKind::Release
        {
            match key.code {
                KeyCode::Esc => return Action::None,
                KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Action::Quit;
                }
                _ => {}
            }
        }
        queued
    }

    fn chat_area(frame: &mut Frame) -> Option<[Rect; 2]> {
        let area = frame.area().inner(Margin::new(1, 0));
        if area.width < 4 || area.height < 7 {
            frame.render_widget("Resize terminal", area);
            return None;
        }
        Some(Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(area))
    }

    fn draw_connecting(&self, frame: &mut Frame, queued: &Action) {
        let Some([body, footer]) = Self::chat_area(frame) else {
            return;
        };
        self.draw_input(frame, body, 1);
        let status = match queued {
            Action::New => "● new chat queued · Esc cancel · connecting…",
            Action::Send => "● message queued · Esc cancel · connecting…",
            Action::ChooseModel => "● model picker queued · Esc cancel · connecting…",
            _ => "○ connecting…",
        };
        frame.render_widget(status.cyan(), footer);
    }

    fn scroll_text(&mut self, code: KeyCode) {
        let (offset, bottom) = if self.prompts.is_empty() {
            (&mut self.scroll, self.bottom)
        } else {
            // Request details are clamped to their wrapped height during draw.
            (&mut self.review_scroll, u16::MAX)
        };
        match code {
            KeyCode::Up => *offset = offset.saturating_sub(1),
            KeyCode::Down => *offset = offset.saturating_add(1).min(bottom),
            KeyCode::PageUp => *offset = offset.saturating_sub(self.page),
            KeyCode::PageDown => *offset = offset.saturating_add(self.page).min(bottom),
            _ => {}
        }
    }

    fn handle(&mut self, event: Event) -> Action {
        if let Event::Mouse(mouse) = event
            && let Some(code) = wheel_key(mouse.kind)
        {
            let pointer = Position::new(mouse.column, mouse.row);
            if !self.prompts.is_empty() {
                self.scroll_text(code);
            } else if let Some(picker) = &mut self.picker {
                picker.navigate(code);
            } else if self.diff_area.contains(pointer) {
                self.diff.handle_scroll(code);
            } else {
                self.scroll_text(code);
            }
            return Action::None;
        }
        if !self.prompts.is_empty() {
            return self.handle_prompt(event);
        }
        match event {
            Event::Paste(text) if !self.diff.focused && self.picker.is_none() => self
                .draft
                .insert(&text.replace("\r\n", "\n").replace('\r', "\n")),
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Char('c' | 'd') if ctrl => return Action::Quit,
                    code if let Some(picker) = &mut self.picker => {
                        if let Some(action) = picker.handle(code) {
                            self.picker = None;
                            return action;
                        }
                    }
                    KeyCode::Tab | KeyCode::BackTab => self.diff.toggle_focus(),
                    code if self.diff.focused => self.diff.handle(code),
                    KeyCode::Char('p') if ctrl && self.turn_id.is_none() => {
                        return Action::ChooseModel;
                    }
                    KeyCode::Esc if self.turn_id.is_some() => return Action::Cancel,
                    KeyCode::Esc => return Action::Quit,
                    KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                        self.scroll_text(key.code)
                    }
                    KeyCode::Enter
                        if self.turn_id.is_none() && !self.draft.text.trim().is_empty() =>
                    {
                        let command = match self.draft.text.trim() {
                            "/model" | "/effort" => Action::ChooseModel,
                            "/new" => Action::New,
                            _ => return Action::Send,
                        };
                        self.draft = Draft::default();
                        return command;
                    }
                    _ => self.draft.edit(key),
                }
            }
            _ => {}
        }
        Action::None
    }

    fn reset_conversation(&mut self) {
        *self = Chat {
            diff: mem::take(&mut self.diff),
            ..Default::default()
        };
    }

    fn reset_reply(&mut self) {
        self.reply = Draft::default();
        self.review_scroll = 0;
    }

    fn handle_prompt(&mut self, event: Event) -> Action {
        let key = match event {
            Event::Paste(text) => {
                self.reply.insert(&text);
                return Action::None;
            }
            Event::Key(key) if key.kind == KeyEventKind::Press => key,
            _ => return Action::None,
        };
        let prompt = self.prompts.front_mut().unwrap();
        let response = match key.code {
            KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return Action::Quit;
            }
            KeyCode::Esc => Some(prompt.decline.clone()),
            KeyCode::Enter => prompt.answer(&self.reply.text),
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                self.scroll_text(key.code);
                return Action::None;
            }
            _ => {
                self.reply.edit(key);
                return Action::None;
            }
        };
        self.reset_reply();
        match response {
            Some(response) => Action::Respond(self.prompts.pop_front().unwrap().id, response),
            None => Action::None,
        }
    }

    fn started(&mut self, id: String) {
        self.messages
            .push((Role::User, mem::take(&mut self.draft).text));
        self.turn_id = Some(id);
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
            Update::CommandStarted { item_id, command } => {
                if self.status != STOPPING {
                    self.status.clear();
                }
                self.commands
                    .push((item_id, command::running_lines(&command)));
            }
            Update::CommandFinished { item_id } => {
                self.commands.retain(|(id, _)| id != &item_id);
            }
            Update::Status(message) => self.status = message,
            Update::Prompt(prompt) => self.prompts.push_back(prompt),
            Update::Resolved(id) => {
                if self.prompts.front().is_some_and(|p| p.id == id) {
                    self.reset_reply();
                }
                self.prompts.retain(|p| p.id != id);
            }
            Update::Finished(result) => {
                self.turn_id = None;
                self.partial.clear();
                self.status.clear();
                self.commands.clear();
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

    fn draw_diff(&mut self, frame: &mut Frame, area: Rect) {
        self.diff_area = area;
        self.diff.draw(frame, area);
    }

    fn draw(&mut self, frame: &mut Frame, info: &SessionInfo) {
        self.diff_area = Rect::default();
        let Some([area, footer]) = Self::chat_area(frame) else {
            return;
        };
        let show_diff = self.diff.focused || !self.diff.is_empty();
        let side_by_side = show_diff && frame.area().width >= 180;
        let stacked = show_diff && !side_by_side && area.height >= 17 && area.width >= 38;
        let hidden = show_diff && !side_by_side && !stacked && !self.diff.focused;
        let wrap_status = self.draw_footer(frame, footer, info, hidden);
        if let Some(prompt) = self.prompts.front() {
            let [title, details, hint, input] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(1),
                Constraint::Length(2),
            ])
            .areas(area);
            frame.render_widget("Codex request".yellow().bold(), title);
            let body = Paragraph::new(
                prompt
                    .details
                    .lines()
                    .map(|s| Line::from(plain_text(s)))
                    .collect::<Vec<_>>(),
            )
            .wrap(Wrap { trim: false });
            self.page = details.height.saturating_sub(1).max(1);
            let bottom = body.line_count(area.width).min(u16::MAX as usize) as u16;
            self.review_scroll = self
                .review_scroll
                .min(bottom.saturating_sub(details.height));
            frame.render_widget(body.scroll((self.review_scroll, 0)), details);
            frame.render_widget(prompt.hint.yellow(), hint);
            let (draft, cursor) = self.reply.layout(input.width, input.height);
            if prompt.secret {
                frame.render_widget("•".repeat(self.reply.text.chars().count()), input);
            } else {
                frame.render_widget(draft.cyan(), input);
                frame.set_cursor_position(Position::new(input.x + cursor.x, input.y + cursor.y));
            }
            return;
        }
        if self.diff.focused && !side_by_side && !stacked {
            self.draw_diff(frame, area);
            return;
        }
        // Some terminals insert IME preedit text at the cursor, shifting the rest
        // of that row. Keep the diff off input rows.
        let min_history = if side_by_side { 3 } else { 1 }; // Diff header, body and keys.
        let history = self.draw_input(frame, area, min_history);
        let history = if side_by_side {
            let [chat, divider, diff] = Layout::horizontal([
                Constraint::Percentage(34),
                Constraint::Length(2),
                Constraint::Fill(1),
            ])
            .areas(history);
            frame.render_widget(Block::new().borders(Borders::RIGHT).dark_gray(), divider);
            self.draw_diff(frame, diff);
            chat
        } else if stacked {
            let share = if self.diff.focused { 4 } else { 3 };
            let cap = (u32::from(history.height - 1) * share / 5) as u16;
            let height = self.diff.preferred_height(history.width).min(cap);
            let [diff, divider, chat] = Layout::vertical([
                Constraint::Length(height),
                Constraint::Length(1),
                Constraint::Fill(1),
            ])
            .areas(history);
            self.draw_diff(frame, diff);
            frame.render_widget(Block::new().borders(Borders::TOP).dark_gray(), divider);
            chat
        } else {
            history
        };
        self.draw_history(frame, history, wrap_status);
        if let Some(picker) = &self.picker {
            picker.draw(frame, area, info);
        }
    }

    fn draw_input(&self, frame: &mut Frame, area: Rect, min_history: u16) -> Rect {
        let max_lines = (area.height - min_history - 2).min(3);
        let (draft, cursor) = self.draft.layout(area.width - 2, max_lines);
        let [history, input] = Layout::vertical([
            Constraint::Min(min_history),
            Constraint::Length(draft.height() as u16 + 2),
        ])
        .areas(area);

        let border = Style::new().dark_gray();
        let rules = Block::default()
            .borders(Borders::TOP | Borders::BOTTOM)
            .border_style(if self.diff.focused {
                border.dim()
            } else {
                border
            });
        let [marker, editor] = Layout::horizontal([Constraint::Length(2), Constraint::Min(1)])
            .areas(rules.inner(input));
        frame.render_widget(rules, input);
        if self.diff.focused || self.picker.is_some() {
            frame.render_widget(draft.dark_gray(), editor);
        } else {
            frame.render_widget(Role::User.icon(), marker);
            frame.render_widget(draft, editor);
            frame.set_cursor_position(Position::new(editor.x + cursor.x, editor.y + cursor.y));
        }
        history
    }

    fn draw_footer(
        &self,
        frame: &mut Frame,
        area: Rect,
        info: &SessionInfo,
        hidden_diff: bool,
    ) -> bool {
        let mut model = Line::from(plain_text(&info.model));
        let width = area.width as usize;
        let mut wrap_status = false;
        let (icon, status, color) = if !self.prompts.is_empty() {
            ("● ", "input required", Color::Yellow)
        } else if self.turn_id.is_none() {
            ("○ ", "idle", Color::DarkGray)
        } else if self.status == STOPPING {
            ("● ", STOPPING, Color::Yellow)
        } else if !self.commands.is_empty() || self.waiting() {
            ("● ", "working", Color::Cyan)
        } else if self.status.is_empty() {
            ("● ", "streaming", Color::Magenta)
        } else {
            // A detailed tool status can move into history to protect the shortcuts.
            let budget = width.saturating_sub("● working ".width());
            let actions = self.footer_actions(budget, hidden_diff);
            if plain_text(&self.status).width() + 3 + model.width().max(actions.width()) <= width {
                ("● ", self.status.as_str(), Color::Cyan)
            } else {
                wrap_status = true;
                ("● ", "working", Color::Cyan)
            }
        };
        let mut left = Line::from(vec![icon.fg(color), plain_text(status).fg(color)]);
        let cwd = display_path(&info.cwd, std::env::home_dir().as_deref());
        let cwd = cwd.to_string_lossy();
        let path = Line::from(plain_text(&cwd)).dark_gray();
        // Reserve actions before allocating space to the path and provider.
        let budget = width.saturating_sub(left.width() + 1);
        let actions = self.footer_actions(budget, hidden_diff);
        let action_width = actions.width();
        let separator = if action_width > 0 { 3 } else { 0 };
        if let Some(level) = info.effort.as_deref().map(plain_text)
            && action_width + separator + model.width() + 1 + level.width() <= budget
        {
            model.push_span(" ");
            model.push_span(level);
        }
        let show_model = action_width + separator + model.width() <= budget;
        let reserved = if show_model {
            model.width() + separator
        } else {
            0
        };
        let available = budget.saturating_sub(action_width + reserved);
        let path_width = if available >= 3 + path.width().min(4) {
            left.push_span(" · ");
            (available - 3).min(path.width())
        } else {
            0
        };

        let mut right = Line::default();
        let remaining = width.saturating_sub(left.width() + path_width + 1);
        if show_model {
            if let Some(provider) = &info.provider {
                let provider = plain_text(provider);
                if provider.width() + 3 + reserved + action_width <= remaining {
                    right = Line::from(vec!["(".into(), provider, ") ".into()]);
                }
            }
            right.spans.extend(model.spans);
        }
        if action_width > 0 {
            if show_model {
                right.push_span(" · ");
            }
            right.spans.extend(actions.spans);
        }
        if self.prompts.is_empty() && !self.diff.focused && self.diff.is_empty() {
            let available = remaining.saturating_sub(right.width() + 3);
            let status = self.diff.empty_status(available);
            if !status.is_empty() && status.width() <= available {
                right.push_span(" · ");
                right.push_span(plain_text(&status).content.into_owned());
            }
        }
        if show_model
            && self.turn_id.is_none()
            && self.prompts.is_empty()
            && !self.diff.focused
            && self.picker.is_none()
            && right.width() + "Ctrl+P model/effort · ".width() <= remaining
        {
            right.spans.splice(
                ..0,
                ["Ctrl+P".fg(Color::Reset).bold(), " model/effort · ".into()],
            );
        }

        let [state, directory, name] = Layout::horizontal([
            Constraint::Length(left.width().min(width) as u16),
            Constraint::Length(path_width as u16),
            Constraint::Fill(1),
        ])
        .areas(area);
        frame.render_widget(left.dark_gray(), state);
        if path_width > 0 {
            draw_path(frame, directory, path);
        }
        frame.render_widget(right.right_aligned().dark_gray(), name);
        wrap_status
    }

    fn footer_actions(&self, budget: usize, hidden_diff: bool) -> Line<'static> {
        let mut actions = Line::default();
        let mut push = |key: &'static str, label: &str| {
            let sep = if actions.width() == 0 { "" } else { " · " };
            if actions.width() + sep.width() + key.width() + 1 + label.width() <= budget {
                actions.push_span(sep);
                actions.push_span(key.fg(Color::Reset).bold());
                actions.push_span(format!(" {label}"));
            }
        };
        if !self.prompts.is_empty() {
            push("Esc", "decline");
            push("Enter", "reply");
            push("PgUp/PgDn", "scroll");
        } else if self.diff.focused {
            push("Tab", "chat");
            push("Ctrl+C", "exit");
        } else {
            if self.turn_id.is_some() && self.status != STOPPING {
                push("Esc", "cancel");
            }
            if hidden_diff {
                push("Tab", &self.diff.file_count());
            }
        }
        actions
    }

    fn draw_history(&mut self, frame: &mut Frame, area: Rect, wrap_status: bool) {
        let [gutter, body] =
            Layout::horizontal([Constraint::Length(2), Constraint::Min(1)]).areas(area);
        let active = if wrap_status {
            Some((Role::Status, self.status.as_str()))
        } else if !self.partial.is_empty() {
            Some((Role::Agent, self.partial.as_str()))
        } else {
            None
        };

        // Keep icons in their own column so wrapped text stays aligned.
        let mut height = 0u16;
        let mut paragraphs = Vec::new();
        let commands = self
            .commands
            .iter()
            .flat_map(|(_, lines)| lines.iter().map(|line| (Role::Command, line.as_str())));
        for (role, text) in self
            .messages
            .iter()
            .map(|(role, text)| (*role, text.as_str()))
            .chain(active)
            .chain(commands)
        {
            let lines = if matches!(role, Role::Agent) {
                markdown::lines(text)
            } else {
                text.lines()
                    .map(|line| Line::from(plain_text(line)))
                    .collect()
            };
            let paragraph = Paragraph::new(lines)
                .style(role.style())
                .wrap(Wrap { trim: false });
            let count = paragraph.line_count(body.width).min(u16::MAX as usize) as u16;
            paragraphs.push((height, count, role, paragraph));
            height = height.saturating_add(count).saturating_add(1);
        }
        // The last message doesn't need a spacer above the input border.
        let bottom = height.saturating_sub(1).saturating_sub(area.height);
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

fn draw_path(frame: &mut Frame, mut area: Rect, path: Line<'_>) {
    if path.width() > area.width as usize && area.width > 0 {
        frame.render_widget(Span::styled("…", path.style), area);
        area.x += 1;
        area.width -= 1;
        frame.render_widget(path.right_aligned(), area);
    } else {
        frame.render_widget(path, area);
    }
}

fn display_path(cwd: &Path, home: Option<&Path>) -> PathBuf {
    match home.and_then(|home| cwd.strip_prefix(home).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => PathBuf::from("~"),
        Some(rest) => Path::new("~").join(rest),
        None => cwd.to_owned(),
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
    fn edit(&mut self, key: crossterm::event::KeyEvent) {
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
            KeyCode::Backspace => {
                let start = self.previous();
                self.text.drain(start..self.cursor);
                self.cursor = start;
            }
            KeyCode::Delete => {
                self.text.drain(self.cursor..self.next());
            }
            _ => {}
        }
    }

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
    use std::time::Duration;

    use super::*;
    use crossterm::event::{KeyEvent, MouseEvent};
    use ratatui::style::Modifier;
    use ratatui::{Terminal, backend::TestBackend};

    fn session_info() -> SessionInfo {
        SessionInfo {
            model: "gpt-5.5".into(),
            effort: None,
            provider: Some("openai".into()),
            cwd: "/work/project".into(),
        }
    }

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn connecting_accepts_input_and_freezes_a_queued_message_until_cancelled() {
        let mut chat = Chat::default();
        let mut action = chat.connecting_input(Event::Paste("hello".into()), Action::None);
        assert_eq!(action, Action::None);
        action = chat.connecting_input(key(KeyCode::Enter), action);
        for event in [
            key(KeyCode::Enter),
            Event::Paste("extra".into()),
            key(KeyCode::Backspace),
        ] {
            action = chat.connecting_input(event, action);
            assert_eq!(action, Action::Send);
        }
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal
            .draw(|frame| chat.draw_connecting(frame, &action))
            .unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(screen.contains("hello"));
        assert!(screen.contains("message queued"));
        action = chat.connecting_input(key(KeyCode::Esc), action);
        assert_eq!(action, Action::None);
        assert_eq!(
            chat.connecting_input(key(KeyCode::Char('!')), action),
            Action::None
        );
        assert_eq!(chat.draft.text, "hello!");
        assert_eq!(
            chat.connecting_input(key(KeyCode::Esc), Action::None),
            Action::Quit
        );
    }

    #[test]
    fn connecting_defers_the_picker_and_allows_immediate_exit() {
        let mut chat = Chat::default();
        let ctrl = |c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
        chat.draft.insert("draft");
        let queued = chat.connecting_input(ctrl('p'), Action::None);
        assert_eq!(queued, Action::ChooseModel);
        assert_eq!(chat.draft.text, "draft");
        assert_eq!(chat.connecting_input(ctrl('c'), queued), Action::Quit);
        assert_eq!(chat.connecting_input(ctrl('c'), Action::Send), Action::Quit);
    }

    fn wheel(kind: MouseEventKind, column: u16, row: u16) -> Event {
        Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn model_picker() -> ModelPicker {
        let mut models: Vec<crate::session::Model> = serde_json::from_value(serde_json::json!([
            {"model":"fixed"},
            {"model":"gpt-5.5","defaultReasoningEffort":"low","supportedReasoningEfforts":[
                {"reasoningEffort":"low"}, {"reasoningEffort":"high","description":"More reasoning"}
            ]},
            {"model":"other","defaultReasoningEffort":"medium","supportedReasoningEfforts":[
                {"reasoningEffort":"low"}, {"reasoningEffort":"medium"}
            ]}
        ]))
        .unwrap();
        let mut info = session_info();
        info.effort = Some("high".into());
        for model in &mut models {
            model.provider = info.provider.clone();
        }
        ModelPicker::new(models, &info).unwrap()
    }

    #[test]
    fn one_picker_applies_both_settings_and_preserves_the_draft() {
        let mut chat = Chat::default();
        chat.draft.insert("draft");
        let shortcut = Event::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert_eq!(chat.handle(shortcut.clone()), Action::ChooseModel);
        chat.picker = Some(model_picker());
        let panel = render(&mut chat, 80, 16).join("\n");
        assert!(panel.contains("❯ gpt-5.5 ✓") && panel.contains("More reasoning"));
        chat.handle(key(KeyCode::Down));
        assert!(render(&mut chat, 24, 7).join("\n").contains("‹ medium ›"));
        chat.handle(key(KeyCode::Left));
        chat.handle(Event::Paste("ignore".into()));
        assert_eq!(
            chat.handle(key(KeyCode::Enter)),
            Action::ApplyModel(Selection {
                provider: Some("openai".into()),
                model: "other".into(),
                effort: Some("low".into())
            })
        );
        assert!(chat.picker.is_none() && chat.messages.is_empty());
        assert_eq!(chat.draft.text, "draft");
        chat.started("busy".into());
        assert_eq!(chat.handle(shortcut), Action::None);
    }

    #[test]
    fn provider_switch_shares_by_default_and_preserves_the_draft() {
        let mut chat = Chat::default();
        chat.draft.insert("unsent");
        let mut models: Vec<crate::session::Model> = serde_json::from_value(serde_json::json!([
            {"model":"gpt-5.5"}, {"model":"gpt-5.5"}
        ]))
        .unwrap();
        models[0].provider = Some("deepseek".into());
        models[1].provider = Some("openai".into());
        chat.picker = Some(ModelPicker::new(models, &session_info()).unwrap());
        assert_eq!(render(&mut chat, 80, 16).join("\n").matches('✓').count(), 1);
        chat.handle(key(KeyCode::Up));
        assert_eq!(
            chat.handle(key(KeyCode::Enter)),
            Action::ApplyModel(Selection {
                provider: Some("deepseek".into()),
                model: "gpt-5.5".into(),
                effort: None
            })
        );
        assert!(chat.picker.is_none());
        assert_eq!(chat.draft.text, "unsent");
    }

    #[test]
    fn new_is_idle_only_and_clears_the_chat_view() {
        let mut chat = Chat::default();
        chat.draft.insert("old");
        chat.started("busy".into());
        chat.draft.insert("/new");
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::None);
        chat.update(Update::Finished(Ok("old answer".into())));
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::New);
        chat.reset_conversation();
        assert!(chat.messages.is_empty() && chat.draft.text.is_empty());
        chat.draft.insert("/new task");
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::Send);
    }

    #[test]
    fn model_commands_stay_local_and_escape_discards_both_choices() {
        let mut chat = Chat::default();
        for command in ["/model", "/effort"] {
            chat.draft.insert(command);
            assert_eq!(chat.handle(key(KeyCode::Enter)), Action::ChooseModel);
            assert!(chat.draft.text.is_empty());
            chat.picker = Some(model_picker());
            chat.handle(key(KeyCode::Up));
            chat.handle(key(KeyCode::Right));
            assert!(
                render(&mut chat, 80, 16)
                    .join("\n")
                    .contains("Not configurable")
            );
            chat.handle(key(KeyCode::Down));
            assert!(
                render(&mut chat, 80, 16)
                    .join("\n")
                    .contains("More reasoning")
            );
            chat.handle(key(KeyCode::Left));
            assert_eq!(chat.handle(key(KeyCode::Esc)), Action::None);
            assert!(chat.picker.is_none() && chat.messages.is_empty());
        }
        chat.draft.insert("/models/example");
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::Send);
    }

    #[test]
    fn queued_requests_use_separate_input_and_preserve_the_chat_draft() {
        use serde_json::json;
        let mut chat = Chat::default();
        chat.started("turn1".into());
        chat.draft.insert("follow-up");
        for id in 1..=3 {
            let request = json!({
                "method":"item/commandExecution/requestApproval", "id":id,
                "params":{"command":format!("echo {id}\n").repeat(20),"threadId":"thread",
                "turnId":"turn1","itemId":"item","startedAtMs":0}
            });
            chat.update(Update::Prompt(
                Prompt::new(request, &Default::default()).unwrap(),
            ));
        }
        let screen = render(&mut chat, 60, 14);
        assert!(screen.join("\n").contains("echo 1"));
        assert!(screen[13].contains("input required"));
        assert_status_color(&mut chat, Color::Yellow);
        assert!(screen[13].contains("gpt-5.5"));
        assert!(screen[13].contains("Esc decline"));
        chat.handle(key(KeyCode::Char('y')));
        chat.handle(wheel(MouseEventKind::ScrollDown, 30, 5));
        render(&mut chat, 60, 14);
        assert_eq!(chat.review_scroll, 1);
        assert_eq!(chat.reply.text, "y");
        chat.update(Update::Resolved(RequestId::Integer(1)));
        assert_eq!(chat.review_scroll, 0);
        assert!(chat.reply.text.is_empty());
        assert_eq!(
            chat.handle(key(KeyCode::Esc)),
            Action::Respond(
                RequestId::Integer(2),
                Reply::Send(json!({"decision":"decline"}))
            )
        );
        chat.handle(key(KeyCode::Char('y')));
        assert_eq!(
            chat.handle(key(KeyCode::Enter)),
            Action::Respond(
                RequestId::Integer(3),
                Reply::Send(json!({"decision":"accept"}))
            )
        );
        assert_eq!(chat.draft.text, "follow-up");
        assert!(chat.prompts.is_empty());
        assert_eq!(chat.turn_id.as_deref(), Some("turn1"));
    }

    #[test]
    fn only_the_home_directory_and_its_children_use_tilde() {
        let home = Some(Path::new("/Users/linear"));
        for (cwd, expected) in [
            ("/Users/linear", "~"),
            ("/Users/linear/Workspace/project", "~/Workspace/project"),
            ("/Users/linear2/project", "/Users/linear2/project"),
            ("/tmp", "/tmp"),
        ] {
            assert_eq!(display_path(Path::new(cwd), home), Path::new(expected));
        }
        let cwd = Path::new("/Users/linear/project");
        assert_eq!(display_path(cwd, None), cwd);
    }

    #[test]
    fn footer_colors_follow_the_turn() {
        let mut chat = Chat::default();
        assert_status_color(&mut chat, Color::DarkGray);
        chat.started("turn1".into());
        assert_status_color(&mut chat, Color::Cyan);
        assert!(
            render(&mut chat, 80, 12)[11]
                .trim_start()
                .starts_with("● working · ")
        );
        chat.update(Update::Status("Editing files…".into()));
        assert_status_color(&mut chat, Color::Cyan);
        chat.update(Update::Delta {
            item_id: "item".into(),
            text: "answer".into(),
        });
        assert_status_color(&mut chat, Color::Magenta);
        chat.update(Update::Status(STOPPING.into()));
        assert_status_color(&mut chat, Color::Yellow);
        chat.update(Update::Finished(Ok("done".into())));
        assert_status_color(&mut chat, Color::DarkGray);
    }

    fn assert_status_color(chat: &mut Chat, color: Color) {
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal
            .draw(|frame| chat.draw(frame, &session_info()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(1, 11)].fg, color);
        assert_eq!(buffer[(3, 11)].fg, color);
        assert_eq!(buffer[(78, 11)].fg, Color::DarkGray);
    }

    #[test]
    fn footer_prioritizes_actions_when_the_model_does_not_fit() {
        let mut chat = Chat::default();
        let screen = render(&mut chat, 80, 12);
        assert!(!screen.join("\n").contains("TurtleShell"));
        assert!(screen[10].contains("──"));
        assert!(
            screen[11]
                .trim_start()
                .starts_with("○ idle · /work/project")
        );
        assert!(screen[11].trim_end().ends_with("(openai) gpt-5.5"));
        let compact = render(&mut chat, 28, 12);
        assert_eq!(compact[11].trim(), "○ idle · …/project gpt-5.5");

        chat.draft.insert("test");
        chat.started("turn1".into());
        chat.update(Update::CommandStarted {
            item_id: "cmd".into(),
            command: "/bin/zsh -lc 'cargo test --locked'".into(),
        });
        let screen = render(&mut chat, 80, 12);
        assert!(screen[0].contains("❯ test"));
        assert_eq!(screen[2].trim(), "$ cargo test --locked");
        assert_eq!(screen[8].trim(), "─".repeat(78));
        assert!(
            screen[11]
                .trim_start()
                .starts_with("● working · /work/project")
        );
        assert_eq!(screen.join("\n").matches("$ cargo test").count(), 1);

        let screen = render(&mut chat, 22, 12);
        assert!(screen[2].contains("$ cargo test"));
        assert!(screen[11].trim_start().starts_with("● working"));
        assert!(screen[11].trim_end().ends_with("Esc cancel"));
        chat.update(Update::CommandFinished {
            item_id: "cmd".into(),
        });
        let screen = render(&mut chat, 80, 12);
        assert!(screen[2].trim().is_empty());
        assert!(screen[11].contains("● working"));
        chat.update(Update::Delta {
            item_id: "item".into(),
            text: "done".into(),
        });
        assert!(render(&mut chat, 22, 12)[11].contains("● streaming"));
        chat.update(Update::Finished(Ok("done".into())));
        assert!(render(&mut chat, 22, 12)[11].contains("○ idle"));
    }

    #[test]
    fn commands_share_the_chat_pane_until_their_own_execution_finishes() {
        let mut chat = chat_with_diff();
        chat.draft.insert("test");
        chat.started("turn1".into());
        for (id, command) in [("a", "/bin/zsh -lc 'pwd; ls | wc -l'"), ("b", "cargo test")] {
            chat.update(Update::CommandStarted {
                item_id: id.into(),
                command: command.into(),
            });
        }
        for width in [150, 180] {
            let screen = render(&mut chat, width, 18);
            let entries: Vec<_> = screen
                .iter()
                .filter_map(|line| line.trim_start().strip_prefix("$ "))
                .map(|text| text.split('│').next().unwrap().trim())
                .collect();
            assert_eq!(entries, ["pwd", "ls | wc -l", "cargo test"]);
            assert!(screen[17].trim_start().starts_with("● working · "));
        }

        chat.update(Update::CommandFinished {
            item_id: "a".into(),
        });
        let screen = render(&mut chat, 180, 18).join("\n");
        assert!(!screen.contains("$ pwd") && !screen.contains("$ ls"));
        assert!(screen.contains("$ cargo test"));
        chat.update(Update::Finished(Ok("done".into())));
        assert!(!render(&mut chat, 180, 18).join("\n").contains("$ "));
    }

    #[test]
    fn compact_chat_keeps_icons_and_wrapped_messages_aligned() {
        let mut chat = Chat::default();
        let mut terminal = Terminal::new(TestBackend::new(40, 14)).unwrap();
        chat.draft.insert("Where do I start?");
        chat.started("turn1".into());
        assert!(chat.waiting());
        terminal
            .draw(|frame| chat.draw(frame, &session_info()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(1, 13)].fg, Color::Cyan);
        assert_eq!(buffer[(3, 13)].symbol(), "w");

        let answer = "Start by reading the main function in src/main.rs.";
        chat.update(Update::Delta {
            item_id: "answer".into(),
            text: answer.into(),
        });
        assert!(!chat.waiting());
        chat.draft.insert("Next\nquestion");
        terminal
            .draw(|frame| chat.draw(frame, &session_info()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(1, 0)].symbol(), "❯");
        assert_eq!(buffer[(1, 0)].fg, Color::Cyan);
        assert!(buffer[(1, 0)].modifier.contains(Modifier::BOLD));
        assert_eq!(buffer[(3, 0)].fg, Color::Reset);
        assert!(!buffer[(3, 0)].modifier.contains(Modifier::BOLD));
        assert_eq!(buffer[(1, 2)].symbol(), "●");
        assert_eq!(buffer[(1, 2)].fg, Color::Green);
        assert_eq!(buffer[(3, 2)].fg, Color::Reset);
        assert_eq!(buffer[(1, 3)].symbol(), " ");
        assert_ne!(buffer[(3, 3)].symbol(), " ");
        assert_eq!(buffer[(1, 10)].symbol(), "❯");
        assert_eq!(buffer[(3, 11)].symbol(), "q");
        chat.update(Update::Finished(Ok(answer.into())));
        terminal
            .draw(|frame| chat.draw(frame, &session_info()))
            .unwrap();
        assert_eq!(terminal.backend().buffer()[(1, 2)].symbol(), "●");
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
        terminal
            .draw(|frame| chat.draw(frame, &session_info()))
            .unwrap();
        assert!(chat.bottom > 0);
        assert_eq!(chat.scroll, chat.bottom);
        chat.handle(key(KeyCode::PageUp));
        let offset = chat.scroll;
        assert!(offset < chat.bottom);
        chat.update(Update::Finished(Ok("word ".repeat(140))));
        terminal
            .draw(|frame| chat.draw(frame, &session_info()))
            .unwrap();
        assert_eq!(chat.scroll, offset);
        chat.handle(key(KeyCode::PageDown));
        chat.handle(key(KeyCode::PageDown));
        assert_eq!(chat.scroll, chat.bottom);
    }

    #[test]
    fn wheel_scrolls_history_without_moving_the_editor_or_footer() {
        let mut chat = Chat::default();
        chat.messages.push((
            Role::Agent,
            (0..60).map(|i| format!("line {i}\n")).collect(),
        ));
        chat.draft.insert("keep typing");
        let before = render(&mut chat, 144, 33);
        chat.handle(wheel(MouseEventKind::ScrollUp, 42, 12));
        let after = render(&mut chat, 144, 33);
        assert_eq!(chat.scroll, chat.bottom - 1);
        assert_ne!(before[0], after[0]);
        assert_eq!(before[29..], after[29..]);
        chat.handle(wheel(MouseEventKind::ScrollDown, 42, 12));
        chat.handle(wheel(MouseEventKind::ScrollDown, 42, 12));
        assert_eq!(chat.scroll, chat.bottom);
        assert_eq!(render(&mut chat, 144, 33), before);
    }

    fn chat_with_diff() -> Chat {
        use crate::diff::{FileDiff, FileStatus, Report, Row};

        let mut chat = Chat::default();
        chat.diff.update(Ok(Report {
            files: vec![
                FileDiff {
                    path: "demo.rs".into(),
                    status: FileStatus::Added,
                    compact: None,
                    rows: (1..=40)
                        .map(|i| Row::Lines {
                            before: None,
                            after: Some((i, format!("row {i}").into())),
                            changed: true,
                        })
                        .collect(),
                    removed: 0,
                    added: 40,
                    width: 6,
                }
                .into(),
            ],
            in_repo: true,
        }));
        chat
    }

    #[test]
    fn short_windows_keep_diff_and_cancel_actions_ahead_of_the_provider() {
        let mut chat = chat_with_diff();
        chat.started("turn".into());
        for w in [38, 40, 60] {
            let screen = render(&mut chat, w, 16);
            assert!(screen[15].contains("Esc cancel · Tab 1 file"));
            assert!(!screen[15].contains("openai"));
            assert!(chat.diff_area.is_empty());
        }
        chat.update(Update::Status("Calling example.long_tool_name".into()));
        let screen = render(&mut chat, 40, 16);
        assert!(screen[15].contains("Esc cancel · Tab 1 file"));
        assert!(screen.iter().any(|s| s.contains("example.long_tool_name")));
        let wide = render(&mut chat, 120, 24);
        assert!(wide[0].contains("Tab files"));
        assert!(!wide[23].contains("Tab 1 file"));
        assert!(wide[23].contains("Esc cancel"));
    }

    #[test]
    fn only_agent_messages_render_markdown_during_and_after_streaming() {
        let mut chat = Chat::default();
        let text = "## Test `src`";
        chat.draft.insert(text);
        chat.started("turn".into());
        chat.update(Update::Delta {
            item_id: "a".into(),
            text: text.into(),
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        for finished in [false, true] {
            if finished {
                chat.update(Update::Finished(Ok(text.into())));
            }
            terminal.draw(|f| chat.draw(f, &session_info())).unwrap();
            let b = terminal.backend().buffer();
            assert_eq!(b[(3, 0)].symbol(), "#");
            assert_eq!(b[(3, 2)].symbol(), "T");
            assert!(b[(3, 2)].modifier.contains(Modifier::BOLD));
            assert_eq!(b[(8, 2)].fg, Color::Cyan);
        }
    }

    #[test]
    fn compact_list_leaves_seventeen_chat_rows_and_dims_only_the_inactive_draft() {
        let mut chat = chat_with_diff();
        chat.draft.insert("draft");
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| chat.draw(f, &session_info())).unwrap();
        assert_eq!(chat.diff_area.height, 2);
        assert_eq!(chat.page + 1, 17);
        let b = terminal.backend().buffer();
        assert_eq!(b[(1, 21)].fg, Color::Cyan);
        assert_eq!(b[(3, 21)].fg, Color::Reset);
        chat.handle(key(KeyCode::Tab));
        terminal.draw(|f| chat.draw(f, &session_info())).unwrap();
        let b = terminal.backend().buffer();
        assert_eq!(b[(1, 1)].fg, Color::Cyan);
        assert_eq!(b[(1, 21)].symbol(), " ");
        assert_eq!(b[(3, 21)].fg, Color::DarkGray);
        assert!(b[(1, 20)].modifier.contains(Modifier::DIM));
        assert_eq!(chat.draft.text, "draft");
    }

    #[test]
    fn stacked_diff_grows_on_focus_without_moving_the_draft() {
        let mut chat = chat_with_diff();
        chat.messages
            .push((Role::Agent, "history\n".repeat(30) + "latest reply"));
        chat.draft.insert("first\nsecond\nthird");
        let before = render(&mut chat, 120, 32);
        assert_eq!(chat.diff_area, Rect::new(1, 0, 118, 2));
        assert!(before[0].contains("Git diff · 1 file") && before[0].contains("Tab files"));
        assert_eq!(before[2].trim(), "─".repeat(118));
        assert!(before[25].contains("latest reply"));
        assert!(before[27].contains("❯ first") && before[29].contains("third"));

        chat.handle(key(KeyCode::Tab));
        let focused = render(&mut chat, 120, 32);
        assert_eq!(chat.diff_area, Rect::new(1, 0, 118, 3));
        assert!(focused[2].contains("Enter view"));
        assert_eq!(focused[27].trim(), "first");
        assert_eq!(focused[28..31], before[28..31]);
        chat.handle(key(KeyCode::Right));
        let expanded = render(&mut chat, 120, 32);
        assert_eq!(chat.diff_area.height, 20);
        assert_eq!(expanded[25..31], focused[25..31]);
        chat.handle(key(KeyCode::Tab));
        let inline = render(&mut chat, 120, 32);
        assert_eq!(chat.diff_area.height, 15);
        assert_eq!(inline[25..31], before[25..31]);
        chat.handle(key(KeyCode::Tab));
        chat.handle(key(KeyCode::Left));
        chat.handle(key(KeyCode::Tab));
        assert_eq!(render(&mut chat, 120, 32), before);
    }

    #[test]
    fn resizing_switches_between_stacked_wide_and_single_pane_views() {
        let mut chat = chat_with_diff();
        chat.messages.push((Role::Agent, "reply".into()));
        chat.draft.insert("draft");
        render(&mut chat, 179, 24);
        assert_eq!(chat.diff_area.width, 177);
        let wide = render(&mut chat, 180, 24);
        assert!(wide[0].contains("reply") && wide[0].contains("Git diff"));
        assert_eq!(chat.diff_area.right(), 179);
        assert_eq!(chat.diff_area.height, 20);
        for (w, h) in [(120, 17), (39, 24)] {
            let small = render(&mut chat, w, h);
            assert!(chat.diff_area.is_empty());
            assert!(small[0].contains("reply"));
            assert!(small[h as usize - 1].contains("Tab 1 file"));
            chat.handle(key(KeyCode::Tab));
            let diff = render(&mut chat, w, h);
            assert_eq!(chat.diff_area, Rect::new(1, 0, w - 2, h - 1));
            assert!(diff[0].contains("Git diff"));
            chat.handle(key(KeyCode::Esc));
            assert_eq!(render(&mut chat, w, h), small);
        }
    }

    #[test]
    fn draft_leaves_room_for_ime_composition_after_the_cursor() {
        let mut chat = chat_with_diff();
        chat.started("turn1".into());
        let mut terminal = Terminal::new(TestBackend::new(120, 18)).unwrap();
        for (input, x) in [(None, 3), (Some('中'), 5), (Some('文'), 7)] {
            if let Some(c) = input {
                assert_eq!(chat.handle(key(KeyCode::Char(c))), Action::None);
            }
            terminal.draw(|f| chat.draw(f, &session_info())).unwrap();
            terminal.backend_mut().assert_cursor_position((x, 15));
            let buffer = terminal.backend().buffer();
            assert!((x..120).all(|col| buffer[(col, 15)].symbol() == " "));
            assert!(chat.diff_area.x > 0 && chat.diff_area.bottom() <= 14);
        }
        assert_eq!(chat.draft.text, "中文");
    }

    #[test]
    fn wide_characters_wrap_above_the_footer_in_short_terminals() {
        let mut chat = chat_with_diff();
        // The editor has 95 columns. The last character needs two cells.
        chat.handle(Event::Paste("中".repeat(47)));
        chat.handle(key(KeyCode::Char('文')));
        for height in [7, 8, 18] {
            let mut terminal = Terminal::new(TestBackend::new(99, height)).unwrap();
            terminal.draw(|f| chat.draw(f, &session_info())).unwrap();
            let y = height - 3;
            terminal.backend_mut().assert_cursor_position((5, y));
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer[(3, y)].symbol(), "文");
            if height > 7 {
                assert_eq!(buffer[(95, y - 1)].symbol(), "中");
            }
            assert_eq!(chat.diff_area.is_empty(), height < 18);
        }
    }

    #[test]
    fn wheel_targets_the_visible_pane_without_changing_focus() {
        let mut chat = chat_with_diff();
        chat.handle(key(KeyCode::Tab));
        chat.handle(key(KeyCode::Right));
        chat.handle(key(KeyCode::Tab));
        chat.messages.push((Role::Agent, "history\n".repeat(50)));
        for (w, h, x, y) in [(120, 18, 80, 6), (80, 24, 12, 5), (180, 24, 100, 6)] {
            let before = render(&mut chat, w, h);
            assert!(
                before[h as usize - 1]
                    .trim_end()
                    .ends_with("(openai) gpt-5.5")
            );
            let offset = chat.scroll;
            chat.handle(wheel(MouseEventKind::ScrollDown, x, y));
            let after = render(&mut chat, w, h);
            assert_ne!(before[y as usize], after[y as usize]);
            assert_eq!(chat.scroll, offset);
            assert!(!chat.diff.focused);
            chat.handle(key(KeyCode::Tab));
            render(&mut chat, w, h);
            let focused_offset = chat.scroll;
            chat.handle(wheel(MouseEventKind::ScrollUp, 12, h - 5));
            assert_eq!(chat.scroll, focused_offset - 1);
            assert!(chat.diff.focused);
            chat.handle(key(KeyCode::Esc));
        }
    }

    fn render(chat: &mut Chat, w: u16, h: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| chat.draw(frame, &session_info()))
            .unwrap();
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
    async fn outside_git_the_footer_and_tab_leave_chat_alone() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("example"), "data").unwrap();
        let mut stream = std::pin::pin!(crate::diff::watch(dir.path().to_owned()));
        let mut chat = Chat::default();
        let before = render(&mut chat, 120, 24);
        refresh(&mut chat, &mut stream).await;
        for code in [KeyCode::Tab, KeyCode::BackTab] {
            chat.handle(key(code));
            assert_eq!(render(&mut chat, 120, 24), before);
            assert!(!chat.diff.focused && chat.diff_area.is_empty());
        }
        crate::diff::tests::init_repo(dir.path());
        refresh(&mut chat, &mut stream).await;
        assert!(render(&mut chat, 120, 24)[23].contains("Working tree clean"));
    }

    #[tokio::test]
    async fn only_renames_with_edits_open_a_comparison() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("old.rs"), "before\n").unwrap();
        crate::diff::tests::init_repo(root);
        crate::diff::tests::run_git(root, &["mv", "old.rs", "new.rs"]);
        let mut stream = std::pin::pin!(crate::diff::watch(root.to_owned()));
        let mut chat = Chat::default();
        refresh(&mut chat, &mut stream).await;
        chat.handle(key(KeyCode::Tab));
        let list = render(&mut chat, 100, 24);
        assert_eq!(list[1].trim(), "❯ R old.rs → new.rs");
        assert!(!list.join("\n").contains("Enter view"));
        for code in [KeyCode::Enter, KeyCode::Right] {
            chat.handle(key(code));
            assert_eq!(render(&mut chat, 100, 24), list);
        }
        std::fs::write(root.join("new.rs"), "after\n").unwrap();
        refresh(&mut chat, &mut stream).await;
        chat.handle(key(KeyCode::Right));
        let expanded = render(&mut chat, 100, 24);
        assert!(expanded[1].contains("R old.rs → new.rs"));
        assert!(expanded[2].contains("- before") && expanded[3].contains("+ after"));
        let wide = render(&mut chat, 179, 24);
        assert!(wide[2].contains("HEAD") && wide[2].contains("Current"));
        assert!(wide[3].contains("- before") && wide[3].contains("+ after"));
        chat.handle(key(KeyCode::Enter));
        std::fs::write(root.join("new.rs"), "before\n").unwrap();
        refresh(&mut chat, &mut stream).await;
        assert_eq!(render(&mut chat, 100, 24), list);
        chat.handle(key(KeyCode::Esc));
        assert!(!chat.diff.focused);
    }

    #[tokio::test]
    async fn new_file_opens_the_diff_and_undo_returns_to_the_draft() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.rs");
        crate::diff::tests::init_repo(dir.path());
        let mut stream = std::pin::pin!(crate::diff::watch(dir.path().to_owned()));
        let mut chat = Chat::default();
        chat.draft.insert("draft");
        refresh(&mut chat, &mut stream).await;
        for (w, h) in [(120, 18), (80, 24), (28, 12)] {
            let screen = render(&mut chat, w, h);
            let status = screen[h as usize - 1].trim();
            assert!(status.starts_with("○ idle · "));
            if w >= 80 {
                assert!(status.ends_with("(openai) gpt-5.5 · Working tree clean"));
            } else {
                assert!(status.ends_with("gpt-5.5"));
            }
            assert!(!screen.iter().any(|line| line.contains("Git diff")));
            assert!(screen[h as usize - 3].contains("draft"));
            chat.handle(key(KeyCode::Tab));
            assert!(
                render(&mut chat, w, h)
                    .iter()
                    .any(|line| line.contains("Git diff"))
            );
            chat.handle(key(KeyCode::Esc));
        }

        std::fs::write(&path, "").unwrap();
        refresh(&mut chat, &mut stream).await;
        let screen = render(&mut chat, 120, 18).join("\n");
        assert!(screen.contains("  A new.rs") && !screen.contains("Empty file"));
        assert!(screen.contains("Tab files"));
        assert!(!screen.contains("HEAD") && !screen.contains("+0"));
        chat.handle(key(KeyCode::Char('!')));
        assert_eq!(chat.draft.text, "draft!");
        chat.handle(key(KeyCode::Tab));
        chat.handle(key(KeyCode::Enter));
        assert!(render(&mut chat, 120, 18).join("\n").contains("Empty file"));

        std::fs::write(&path, "fn main() {}\n").unwrap();
        refresh(&mut chat, &mut stream).await;
        let screen = render(&mut chat, 80, 24);
        assert!(
            screen
                .iter()
                .any(|s| s.trim_start().starts_with("1  fn main() {}"))
        );
        assert!(!screen.iter().any(|s| s.contains("Empty file")));
        std::fs::remove_file(&path).unwrap();
        refresh(&mut chat, &mut stream).await;
        assert!(!chat.diff.focused);
        let screen = render(&mut chat, 80, 24);
        assert!(screen[23].contains("Working tree clean"));
        assert!(screen[21].contains("draft!"));
    }

    #[tokio::test]
    async fn toggling_context_preserves_the_top_row_and_restores_the_compact_preview() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.rs");
        let old: String = (1..=60).map(|i| format!("code {i:02}\n")).collect();
        std::fs::write(&path, &old).unwrap();
        crate::diff::tests::init_repo(dir.path());
        let mut stream = std::pin::pin!(crate::diff::watch(dir.path().to_owned()));
        let mut chat = Chat::default();
        refresh(&mut chat, &mut stream).await;
        let new = old
            .replace("code 10", "first edit")
            .replace("code 40", "second edit");
        std::fs::write(&path, new).unwrap();
        refresh(&mut chat, &mut stream).await;

        chat.handle(key(KeyCode::Tab));
        for (width, split) in [(80, false), (179, true)] {
            chat.handle(key(KeyCode::Right));
            let preview = render(&mut chat, width, 24);
            chat.handle(key(KeyCode::Char('a')));
            assert_eq!(render(&mut chat, width, 24), preview);
            chat.handle(key(KeyCode::Enter));
            let compact = render(&mut chat, width, 24);
            let top = usize::from(chat.diff_area.y) + if split { 3 } else { 2 };
            let footer = usize::from(chat.diff_area.bottom()) - 1;
            assert!(compact[footer].contains("a all"));
            assert!(compact[top].contains("code 07"));
            let gap = top + if split { 7 } else { 8 };
            assert!(compact[gap].contains('⋯'));
            assert_eq!(compact[gap].contains('│'), split);
            assert!(compact[gap + 1].contains("code 37"));

            chat.handle(key(KeyCode::Char('A')));
            assert_eq!(render(&mut chat, width, 24), compact);
            chat.handle(key(KeyCode::Char('a')));
            let full = render(&mut chat, width, 24);
            assert!(full[footer].contains("a diff"));
            assert_eq!(full[top..gap], compact[top..gap]);
            assert!(full[gap].contains("code 14"));
            assert!(full[top + 3].contains("- code 10"));
            let addition = top + if split { 3 } else { 4 };
            assert!(full[addition].contains("10 + first edit"));
            chat.handle(key(KeyCode::Char('a')));
            assert_eq!(render(&mut chat, width, 24), compact);

            chat.handle(key(KeyCode::Char('a')));
            chat.handle(key(KeyCode::Home));
            assert!(render(&mut chat, width, 24)[top].contains("code 01"));
            chat.handle(key(KeyCode::End));
            assert!(render(&mut chat, width, 24)[footer - 1].contains("code 60"));
            chat.handle(key(KeyCode::Esc));
            assert_eq!(render(&mut chat, width, 24), preview);
            chat.handle(key(KeyCode::Enter));
            assert_eq!(render(&mut chat, width, 24), compact);
            chat.handle(key(KeyCode::Esc));
            chat.handle(key(KeyCode::Left));
        }
    }

    #[tokio::test]
    async fn mixed_diff_only_splits_modified_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let old = "removed text that spans more than half the diff";
        let new = "added text that spans more than half the diff";
        std::fs::write(root.join("b"), "original\n").unwrap();
        std::fs::write(root.join("c"), format!("{old}\n")).unwrap();
        crate::diff::tests::init_repo(dir.path());
        let mut stream = std::pin::pin!(crate::diff::watch(root.to_owned()));
        let mut chat = Chat::default();
        refresh(&mut chat, &mut stream).await;
        std::fs::write(root.join("a"), format!("{new}\n")).unwrap();
        std::fs::write(
            root.join("b"),
            "replacement text that is longer than eighty columns and still needs scrolling in a wide pane\n",
        )
        .unwrap();
        std::fs::remove_file(root.join("c")).unwrap();
        refresh(&mut chat, &mut stream).await;

        chat.handle(key(KeyCode::Tab));
        let list = render(&mut chat, 80, 30);
        let header = usize::from(chat.diff_area.y);
        let keys = usize::from(chat.diff_area.bottom()) - 1;
        assert!(list[header].contains("+2") && list[header].contains("-2"));
        assert!(list[header + 1].contains("❯ A a"));
        assert!(list[header + 2].contains("  M b"));
        assert!(list[header + 3].contains("  U c"));
        assert_eq!(keys, header + 4);
        chat.handle(key(KeyCode::Enter));
        let added = render(&mut chat, 80, 30);
        assert!(added[header + 2].contains(new) && !added[header + 2].contains('│'));
        assert_eq!(chat.diff_area.height, 4);
        assert!(added[header + 3].contains("Enter back"));
        chat.handle(key(KeyCode::Enter));
        assert_eq!(render(&mut chat, 80, 30), list);
        chat.handle(key(KeyCode::Down));
        let selected = render(&mut chat, 80, 30);
        chat.handle(key(KeyCode::Enter));
        let narrow = render(&mut chat, 120, 30);
        assert!(narrow[header + 1].contains("❯ M b"));
        assert!(narrow[header + 2].contains("- original"));
        assert!(
            narrow[header + 3].contains("+ replacement")
                && narrow[header + 3].contains("wide pane")
        );
        assert!(!narrow[keys].contains("pan"));
        let screen = render(&mut chat, 179, 30);
        assert!(screen[header + 2].contains("HEAD") && screen[header + 2].contains("Current"));
        assert!(
            screen[header + 3].contains("original") && screen[header + 3].contains("replacement")
        );
        assert!(screen[keys].contains("←→ pan"));
        chat.handle(key(KeyCode::Right));
        let panned = render(&mut chat, 179, 30);
        assert_ne!(panned[header + 3], screen[header + 3]);
        assert_eq!(render(&mut chat, 120, 30), narrow);
        chat.handle(key(KeyCode::Enter));
        assert_eq!(render(&mut chat, 80, 30), selected);
        chat.handle(key(KeyCode::Down));
        chat.handle(key(KeyCode::Enter));
        let deleted = render(&mut chat, 80, 30);
        assert!(deleted[header + 2].contains(old) && !deleted[header + 2].contains('│'));
        chat.handle(key(KeyCode::Esc));
        let folded = render(&mut chat, 80, 30);
        assert!(folded[header + 3].contains("❯ U c"));
        assert!(!folded.iter().any(|s| s.contains("HEAD")));
    }

    #[tokio::test]
    async fn git_diff_is_live_and_keeps_both_sides_in_sync() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.rs");
        std::fs::write(&path, "before   old text that needs horizontal scrolling\n").unwrap();
        crate::diff::tests::init_repo(dir.path());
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
        chat.handle(key(KeyCode::Tab));
        chat.handle(key(KeyCode::Right));
        // At 180 columns the chat moves alongside the diff, narrowing its pane.
        let alongside = render(&mut chat, 180, 24);
        assert!(alongside[2].contains("- before"));
        assert!(alongside[3].contains("+ after"));
        for (width, height) in [(179, 18), (179, 24), (280, 24)] {
            let screen = render(&mut chat, width, height);
            assert!(screen.iter().any(|s| s.contains("keep typing")));
            assert!(
                screen
                    .iter()
                    .any(|s| s.contains("HEAD") && s.contains("Current"))
            );
            assert!(
                screen
                    .iter()
                    .any(|s| s.contains("1 - before") && s.contains("1 + after"))
            );
        }
        chat.handle(key(KeyCode::Char('x')));
        assert_eq!(chat.handle(key(KeyCode::Left)), Action::None);
        let folded = render(&mut chat, 80, 24);
        assert!(
            folded
                .iter()
                .any(|s| s.contains("❯ M demo.rs") && s.contains("+26") && s.contains("-1"))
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
        assert!(screen[2].contains("old text"));
        assert!(screen[3].contains("new text"));
        assert!(!screen.iter().any(|s| s.contains("←→ pan")));
        chat.handle(key(KeyCode::Left));
        chat.handle(key(KeyCode::End));
        let screen = render(&mut chat, 80, 24);
        assert!(screen.iter().any(|s| s.contains("M demo.rs")));
        assert!(screen.iter().any(|s| s.contains("26 + last")));
        chat.handle(key(KeyCode::Home));
        let small = render(&mut chat, 40, 12);
        assert!(small[2].contains("- before"));
        assert!(small[4].contains("+ after"));
        assert_eq!(chat.handle(key(KeyCode::Esc)), Action::None);
        assert!(chat.diff.focused);
        assert_eq!(chat.handle(key(KeyCode::Esc)), Action::None);
        assert!(!chat.diff.focused);
        assert_eq!(chat.draft.text, "keep typing");
        chat.handle(key(KeyCode::Char('[')));
        chat.handle(key(KeyCode::Char(']')));
        assert_eq!(chat.draft.text, "keep typing[]");
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::Send);
    }
}
