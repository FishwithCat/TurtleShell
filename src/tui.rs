use std::collections::VecDeque;
use std::future::ready;
use std::io::stdout;
use std::mem;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
#[cfg(unix)]
use crossterm::event::{
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use futures_util::{FutureExt, StreamExt, TryStreamExt};
use ratatui::{
    Frame,
    buffer::Buffer,
    layout::{Constraint, Layout, Margin, Position, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

use crate::{
    Session, Update,
    credentials::{self, Secret},
    prompt::{Prompt, Reply},
    rpc::{NoActiveTurn, RequestId, Warmup},
    session::{MissingKey, Permissions, Selection, SessionInfo},
};

mod command;
mod diff_view;
mod draft;
mod history;
mod image_paste;
mod markdown;
mod model_picker;
mod paths;
mod picker;
mod resume;
mod slash;
mod theme;
mod transcript;
use diff_view::DiffView;
use draft::Draft;
use model_picker::ModelPicker;
use picker::Picker;
use theme::THEME as T;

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
    terminal: &mut ratatui::Terminal<impl ratatui::backend::Backend>,
    events: &mut (impl futures_util::Stream<Item = std::io::Result<Event>> + Unpin),
) -> Result<Option<Secret>> {
    let mut value = Secret::default();
    loop {
        terminal.draw(|frame| {
            let area = frame.area().inner(Margin::new(1, 0));
            let content = vec![
                Line::from("DeepSeek API Key".bold()),
                Line::from("Used only for this run. Enter to continue, Esc to cancel.".fg(T.muted)),
                Line::from(format!("❯ {}", "•".repeat(value.chars().count().min(60))).fg(T.accent)),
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

pub async fn run(info: SessionInfo) -> Result<()> {
    let mut connected = None;
    let result = async {
        let mut terminal = ratatui::try_init()?;
        execute!(stdout(), EnableBracketedPaste, EnableMouseCapture)?;
        // Ask supporting terminals to distinguish Shift+Enter from plain Enter.
        #[cfg(unix)]
        execute!(
            stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
        let result = chat_loop(&mut terminal, terminal_events(), info, &mut connected).await;
        #[cfg(unix)]
        execute!(stdout(), PopKeyboardEnhancementFlags)?;
        result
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

fn terminal_events() -> impl futures_util::Stream<Item = std::io::Result<Event>> + Unpin {
    // Mouse capture also reports every pointer movement. Ignore motion without a button.
    EventStream::new().try_filter(|event| {
        ready(match event {
            Event::Mouse(mouse) => {
                wheel_key(mouse.kind).is_some()
                    || matches!(
                        mouse.kind,
                        MouseEventKind::Down(MouseButton::Left | MouseButton::Right)
                            | MouseEventKind::Drag(MouseButton::Left)
                            | MouseEventKind::Up(MouseButton::Left)
                    )
            }
            _ => true,
        })
    })
}

async fn chat_loop(
    terminal: &mut ratatui::Terminal<impl ratatui::backend::Backend>,
    mut events: impl futures_util::Stream<Item = std::io::Result<Event>> + Unpin,
    mut info: SessionInfo,
    connected: &mut Option<Session>,
) -> Result<()> {
    let mut chat = Chat::default();
    let mut action = Action::None;
    let mut catalog = model_picker::Catalog::default();
    let mut defaults = tokio::task::spawn_blocking(model_picker::Defaults::read).fuse();
    // Warm only the transport. The first send or resume chooses the thread
    // and its settings, even if the user changed them during initialization.
    let mut warmup = Some(Warmup::start(info.cwd.clone()));
    let mut reveal_tasks = tokio::task::JoinSet::new();
    let mut changes = std::pin::pin!(crate::diff::watch(info.cwd.clone()));
    // Until the first send, info holds only local options. Later a selection
    // can still differ from the live thread until the next send or /new.
    let mut pending_model = false;
    loop {
        match action {
            Action::Quit => return Ok(()),
            Action::Reveal(path) => {
                let cwd = info.cwd.clone();
                reveal_tasks.spawn_blocking(move || paths::reveal(&cwd, path));
            }
            Action::Copy(text) => {
                if let Err(error) = history::copy(&text) {
                    chat.selection.clear();
                    chat.error(anyhow::Error::from(error).context("Clipboard copy failed"));
                }
            }
            Action::Cancel => {
                if let (Some(id), Some(session)) = (&chat.turn_id, connected.as_mut()) {
                    match session.interrupt(id).await {
                        Ok(()) => chat.status = STOPPING.into(),
                        Err(error) => chat.error(error),
                    }
                }
            }
            Action::PasteImage => chat.paste_image().await,
            Action::New if connected.is_none() => {
                chat = Chat {
                    diff: mem::take(&mut chat.diff),
                    defaults: mem::take(&mut chat.defaults),
                    ..Chat::default()
                };
            }
            Action::Send if connected.is_some() && !pending_model => {
                if let Err(error) = chat.send(connected.as_mut().unwrap()).await {
                    chat.error(error);
                }
            }
            Action::New | Action::Send => {
                let wait = match connected {
                    None => Wait::Connect,
                    Some(_) if action == Action::New => Wait::New,
                    Some(s) if s.will_summarize(&info.selection()) => Wait::Summarize,
                    Some(_) => Wait::Switch,
                };
                action = chat
                    .prepare_chat(terminal, &mut events, wait, async |key| match connected {
                        Some(session) if wait == Wait::New => {
                            session.new_chat(info.selection(), key.as_ref()).await
                        }
                        Some(session) => session.set_model(info.selection(), key.as_ref()).await,
                        None => {
                            *connected = Some(info.start(warmup.take(), key.as_ref()).await?);
                            Ok(())
                        }
                    })
                    .await?;
                if let Some(session) = connected {
                    info = session.info().clone();
                    pending_model = false;
                }
                continue;
            }
            Action::ChooseChat => {
                chat.picker = Some(Picker::Resume(resume::ResumePicker::new(
                    info.cwd.clone(),
                    connected.as_ref(),
                )));
            }
            Action::Resume(saved) => {
                let permissions = match connected.as_ref() {
                    Some(session) => session.permission_override(),
                    None => info.permissions,
                };
                let mut resumed = None;
                action = chat
                    .prepare_chat(terminal, &mut events, Wait::Resume, async |key| {
                        resumed = Some(
                            saved
                                .resume(&info.cwd, warmup.take(), permissions, key.as_ref())
                                .await?,
                        );
                        Ok(())
                    })
                    .await?;
                if let Some((session, updates)) = resumed {
                    info = session.info().clone();
                    pending_model = false;
                    if let Some(previous) = connected.replace(session) {
                        tokio::spawn(previous.shutdown());
                    }
                    for update in updates {
                        chat.update(update);
                    }
                }
                continue;
            }
            Action::ChooseModel => match catalog.open(&info, connected.as_ref()) {
                Ok(picker) => chat.picker = Some(Picker::Model(picker)),
                Err(error) => chat.error(error),
            },
            Action::ChoosePermissions => {
                chat.picker = Some(Picker::Permissions(
                    info.permissions.unwrap_or(Permissions::ReadOnly),
                ));
            }
            Action::CyclePermissions => {
                action = Action::ApplyPermissions(Permissions::next_after(info.permissions));
                continue;
            }
            Action::ApplyPermissions(mode) => {
                if let Some(session) = connected
                    && let Err(error) = session.set_permissions(mode).await
                {
                    chat.error(error);
                } else {
                    info.permissions = Some(mode);
                }
            }
            Action::ApplyModel(selection) => {
                pending_model = connected
                    .as_ref()
                    .is_some_and(|s| s.info().selection() != selection);
                info.model = selection.model;
                info.provider = selection.provider;
                info.effort = selection.effort;
            }
            Action::Respond(id, response) => {
                if let Some(session) = connected
                    && let Err(error) = session.respond(id, response).await
                {
                    chat.error(error);
                }
            }
            Action::None => {}
        }
        // Snapshot only if the timer wins. Any input, diff or session event
        // invalidates the snapshot before the next full draw.
        let mut snapshot: Option<Buffer> = None;
        action = loop {
            let drawn = terminal.draw(|frame| {
                if snapshot
                    .as_ref()
                    .is_some_and(|buf| buf.area != frame.area())
                {
                    snapshot = None;
                }
                chat.draw(frame, &info, snapshot.as_ref());
            })?;
            if let Some(copy) = chat.selection.take_pending_copy() {
                break copy;
            }
            tokio::select! {
                Ok(Some(preview)) = &mut defaults, if connected.is_none() => {
                    chat.defaults = preview;
                    break Action::None;
                }
                Some(result) = reveal_tasks.join_next(), if !reveal_tasks.is_empty() => {
                    if let Err(error) = result.map_err(anyhow::Error::from).and_then(|r| r) {
                        chat.error(anyhow::anyhow!("{error:#}"));
                    }
                    break Action::None;
                }
                event = events.next() => break chat.handle(event.context("Terminal input closed")??),
                _ = tokio::time::sleep(TICK), if chat.turn_id.is_some() && chat.prompts.is_empty() => {
                    snapshot.get_or_insert_with(|| drawn.buffer.clone());
                },
                Some(result) = changes.next() => {
                    chat.diff.update(result);
                    break Action::None;
                }
                result = Picker::load(&mut chat.picker) => {
                    match (&mut chat.picker, result) {
                        (Some(Picker::Model(picker)), picker::Loaded::Models(models)) => {
                            catalog.refreshed(picker, &info, connected.as_ref(), models);
                        }
                        (Some(Picker::Resume(picker)), picker::Loaded::Chats(Ok(chats))) => {
                            picker.loading = None;
                            picker.chats = chats;
                        }
                        (_, picker::Loaded::Chats(Err(error))) => {
                            chat.picker = None;
                            chat.error(error);
                        }
                        _ => unreachable!(),
                    }
                    break Action::None;
                }
                event = async {
                    match connected.as_mut() {
                        Some(session) => session.next_event().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let session = connected.as_mut().unwrap();
                    if let Some(update) = session.handle_event(event?, chat.turn_id.as_deref()).await? {
                        chat.update(update);
                    }
                    if pending_model {
                        info.permissions = session.info().permissions;
                    } else if &info != session.info() {
                        info.clone_from(session.info());
                    }
                    break Action::None;
                }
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

const TICK: Duration = Duration::from_millis(120);

fn spinner(elapsed: Duration) -> &'static str {
    const FRAMES: [&str; 10] = ["⠋ ", "⠙ ", "⠹ ", "⠸ ", "⠼ ", "⠴ ", "⠦ ", "⠧ ", "⠇ ", "⠏ "];
    FRAMES[(elapsed.as_millis() / TICK.as_millis()) as usize % FRAMES.len()]
}

const STOPPING: &str = "Stopping…";

#[derive(Clone, Copy)]
enum Role {
    User,
    Agent,
    File(&'static str),
    Streaming,
    Tool,
    Status,
    Command,
    Error,
}

impl Role {
    fn icon(self) -> Span<'static> {
        match self {
            Self::User => "❯".fg(T.accent).bold(),
            Self::Agent | Self::Streaming => "●".fg(T.success),
            Self::Tool | Self::File(_) => "◆".fg(T.accent),
            Self::Status => "●".fg(T.muted),
            Self::Command => "$".fg(T.muted).bold(),
            Self::Error => "!".fg(T.error).bold(),
        }
    }

    fn style(self) -> Style {
        match self {
            Self::User | Self::Agent | Self::Streaming | Self::File(_) => Style::new(),
            Self::Tool | Self::Command | Self::Status => Style::new().fg(T.muted),
            Self::Error => Style::new().fg(T.error),
        }
    }
}

#[derive(Default)]
struct Chat {
    defaults: model_picker::Defaults,
    diff: DiffView,
    diff_area: Rect,
    picker: Option<Picker>,
    messages: transcript::Transcript,
    draft: Draft,
    editor_width: u16,
    slash: slash::Menu,
    prompts: VecDeque<Prompt>,
    reply: Draft,
    review_scroll: u16,
    turn_id: Option<String>,
    busy_since: Option<Instant>,
    read_height: u16,
    history_width: u16,
    selection: history::Selection,
    pressed_path: Option<(Position, PathBuf)>,
    status: String,
    scroll: u16,
    bottom: u16,
    page: u16,
}

#[derive(Debug, PartialEq)]
enum Action {
    Copy(String),
    Reveal(PathBuf),
    PasteImage,
    None,
    Send,
    ChooseModel,
    ChooseChat,
    Resume(Box<crate::session::SavedChat>),
    ChoosePermissions,
    CyclePermissions,
    ApplyPermissions(Permissions),
    New,
    ApplyModel(Selection),
    Respond(RequestId, Reply),
    Cancel,
    Quit,
}

#[derive(Clone, Copy, PartialEq)]
enum Wait {
    Connect,
    Switch,
    Summarize,
    New,
    Resume,
}

enum WaitOutcome {
    Ready(Result<()>, Action),
    Cancelled,
    Quit,
}

impl Chat {
    async fn prepare_chat(
        &mut self,
        terminal: &mut ratatui::Terminal<impl ratatui::backend::Backend>,
        events: &mut (impl futures_util::Stream<Item = std::io::Result<Event>> + Unpin),
        wait: Wait,
        mut start: impl AsyncFnMut(Option<Secret>) -> Result<()>,
    ) -> Result<Action> {
        // Keep the previous conversation intact until the new thread is ready.
        let replacing = matches!(wait, Wait::New | Wait::Resume);
        let mut next = Chat::default();
        let mut queued = if replacing {
            Action::None
        } else {
            Action::Send
        };
        let mut key = None;
        loop {
            let retry = key.is_some();
            let view = if replacing { &mut next } else { &mut *self };
            let result = match view
                .wait_for_chat(terminal, events, start(key), queued, wait)
                .await?
            {
                WaitOutcome::Quit => return Ok(Action::Quit),
                WaitOutcome::Cancelled => break,
                WaitOutcome::Ready(result, action) => {
                    queued = action;
                    result
                }
            };
            match result {
                Ok(()) => {
                    if replacing {
                        next.diff = mem::take(&mut self.diff);
                        *self = next;
                    }
                    return Ok(queued);
                }
                Err(err)
                    if err.is::<MissingKey>()
                        && !retry
                        && (queued == Action::Send || replacing) =>
                {
                    key = request_key(terminal, events).await?;
                    if key.is_some() {
                        continue;
                    }
                }
                Err(err) if replacing => {
                    self.error(anyhow::anyhow!("Still in the previous chat. {err}"))
                }
                Err(err) => self.error(err),
            }
            break;
        }
        // Never send a queued draft to the previous provider on failure.
        if replacing {
            self.draft = next.draft;
            self.slash = next.slash;
        }
        Ok(Action::None)
    }

    async fn wait_for_chat(
        &mut self,
        terminal: &mut ratatui::Terminal<impl ratatui::backend::Backend>,
        events: &mut (impl futures_util::Stream<Item = std::io::Result<Event>> + Unpin),
        start: impl Future<Output = Result<()>>,
        mut queued: Action,
        wait: Wait,
    ) -> Result<WaitOutcome> {
        // Pin one request across redraws. Never cancel an RPC on a client we will reuse.
        let mut start = std::pin::pin!(start);
        self.busy_since = Some(Instant::now());
        // Avoid flashing a loading screen for fast switches. Input still wakes us immediately.
        let mut draw = false;
        loop {
            if draw {
                terminal.draw(|frame| self.draw_connecting(frame, &queued, wait))?;
            }
            draw = true;
            tokio::select! {
                _ = tokio::time::sleep(TICK) => {},
                result = &mut start => {
                    self.busy_since = None;
                    return Ok(WaitOutcome::Ready(result, queued));
                }
                event = events.next() => {
                    let event = event.context("Terminal input closed")??;
                    if wait == Wait::Resume && let Event::Key(key) = &event
                        && key.code == KeyCode::Esc && key.kind != KeyEventKind::Release
                        && queued == Action::None && !self.slash_open()
                    {
                        // Resume uses its own client, so dropping this future is safe.
                        return Ok(WaitOutcome::Cancelled);
                    }
                    queued = self.connecting_input(event, queued);
                    match queued {
                        Action::Quit => return Ok(WaitOutcome::Quit),
                        Action::New if wait == Wait::New => queued = Action::None,
                        Action::None if wait == Wait::Connect => {
                            // No live RPC stream to preserve. Drop the candidate client immediately.
                            self.busy_since = None;
                            return Ok(WaitOutcome::Cancelled);
                        }
                        Action::PasteImage => {
                            self.paste_image().await;
                            queued = Action::None;
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    async fn paste_image(&mut self) {
        match image_paste::read().await {
            Ok(png) => self.draft.paste_image(png),
            Err(error) => self.error(error),
        }
    }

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

    fn draw_connecting(&mut self, frame: &mut Frame, queued: &Action, wait: Wait) {
        let Some([body, footer]) = Self::chat_area(frame) else {
            return;
        };
        let history = self.draw_input(frame, body, 1);
        self.draw_history(frame, history, false);
        if *queued == Action::None {
            self.draw_slash(frame, history);
        }
        let pending = match queued {
            Action::New => "new chat queued",
            Action::Send => "message queued",
            Action::ChooseModel => "model picker queued",
            Action::ChooseChat => "chat picker queued",
            Action::ChoosePermissions | Action::CyclePermissions => "permissions queued",
            _ => "",
        };
        let elapsed = self.elapsed();
        let mut line = Line::from(spinner(elapsed));
        if !pending.is_empty() {
            line.push_span(pending);
            line.push_span(" · Esc cancel · ");
        }
        line.push_span(match wait {
            Wait::New => "starting new chat…",
            Wait::Resume if pending.is_empty() => "resuming chat…  Esc cancel",
            Wait::Resume => "resuming chat…",
            Wait::Connect => "connecting…",
            Wait::Switch => "switching model…",
            Wait::Summarize => "summarizing older turns before switching…",
        });
        if elapsed.as_secs() > 0 {
            line.push_span(format!(" {}s", elapsed.as_secs()));
        }
        frame.render_widget(line.fg(T.accent), footer);
    }

    fn elapsed(&self) -> Duration {
        self.busy_since
            .map_or(Duration::ZERO, |start| start.elapsed())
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

    fn path_at(&self, pointer: Position) -> Option<PathBuf> {
        if self.diff_area.contains(pointer) {
            self.diff.path_at(pointer)
        } else {
            self.selection.target(pointer).map(Path::to_owned)
        }
    }

    fn handle(&mut self, event: Event) -> Action {
        // A drag, scroll, keypress or resize cancels a pending click.
        let pressed = self.pressed_path.take();
        if let Event::Mouse(mouse) = event
            && let Some(code) = wheel_key(mouse.kind)
        {
            let pointer = Position::new(mouse.column, mouse.row);
            if !self.prompts.is_empty() {
                self.scroll_text(code);
            } else if let Some(picker) = &mut self.picker {
                picker.handle(code);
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
            Event::Mouse(mouse) if self.picker.is_none() && !self.slash_open() => {
                if mouse.kind == MouseEventKind::Down(MouseButton::Right)
                    && self.selection.selected()
                {
                    return Action::Copy(self.selection.take());
                }
                let point = Position::new(mouse.column, mouse.row);
                self.selection.mouse(mouse.kind, point, self.scroll);
                if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                    self.pressed_path = self.path_at(point).map(|path| (point, path));
                } else if mouse.kind == MouseEventKind::Up(MouseButton::Left)
                    && let Some((start, path)) = pressed
                    && start == point
                    && self.path_at(point).as_ref() == Some(&path)
                    && !self.selection.selected()
                {
                    return Action::Reveal(path);
                }
            }
            Event::Resize(_, _) => self.selection.clear(),
            Event::Paste(text) if !self.diff.focused && self.picker.is_none() => {
                self.selection.clear();
                self.slash = Default::default();
                self.draft.paste(text);
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                if self.selection.active() {
                    if ctrl && key.code == KeyCode::Char('c') {
                        return if self.selection.selected() {
                            Action::Copy(self.selection.take())
                        } else {
                            Action::None
                        };
                    }
                    self.selection.clear();
                    if key.code == KeyCode::Esc {
                        return Action::None;
                    }
                }
                // Terminals can report Shift+Tab as either BackTab or a modified Tab.
                let code = match key.code {
                    KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => KeyCode::BackTab,
                    code => code,
                };
                match code {
                    KeyCode::Char('c' | 'd') if ctrl => return Action::Quit,
                    code if let Some(picker) = &mut self.picker => {
                        if let Some(action) = picker.handle(code) {
                            self.picker = None;
                            return action;
                        }
                    }
                    KeyCode::Enter
                        if !self.diff.focused
                            && key
                                .modifiers
                                .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
                    {
                        self.slash = Default::default();
                        self.draft.insert("\n");
                    }
                    code @ (KeyCode::Tab
                    | KeyCode::BackTab
                    | KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::Enter
                    | KeyCode::Esc)
                        if let Some(action) = self.slash_key(code) =>
                    {
                        return action;
                    }
                    KeyCode::BackTab if !self.diff.focused => {
                        if self.turn_id.is_none()
                            && key.kind == KeyEventKind::Press
                            && KeyModifiers::SHIFT.contains(key.modifiers)
                        {
                            return Action::CyclePermissions;
                        }
                    }
                    KeyCode::Tab | KeyCode::BackTab => self.diff.toggle_focus(),
                    code if self.diff.focused => self.diff.handle(code),
                    KeyCode::Char('v') if ctrl || key.modifiers.contains(KeyModifiers::SUPER) => {
                        if key.kind == KeyEventKind::Press {
                            self.slash = Default::default();
                            return Action::PasteImage;
                        }
                    }
                    KeyCode::Char('p') if ctrl && self.turn_id.is_none() => {
                        return Action::ChooseModel;
                    }
                    KeyCode::Esc if self.turn_id.is_some() => return Action::Cancel,
                    KeyCode::Esc => return Action::Quit,
                    KeyCode::Up | KeyCode::Down => {
                        if !self.draft.move_vertical(code, self.editor_width) {
                            self.scroll_text(code);
                        }
                    }
                    KeyCode::PageUp | KeyCode::PageDown => self.scroll_text(code),
                    KeyCode::Enter if self.can_steer() => return Action::Send,
                    KeyCode::Enter
                        if self.turn_id.is_none() && !self.draft.text.trim().is_empty() =>
                    {
                        return self.submit();
                    }
                    _ => {
                        self.slash = Default::default();
                        self.draft.edit(key);
                    }
                }
            }
            _ => {}
        }
        Action::None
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

    fn can_steer(&self) -> bool {
        // Keep local commands in the draft until they can run while idle.
        self.turn_id.is_some()
            && self.status != STOPPING
            && !self.draft.text.trim().is_empty()
            && self.local_command().is_none()
    }

    async fn send(&mut self, session: &mut Session) -> Result<()> {
        if let Some(id) = &self.turn_id {
            match session.steer(id, self.draft.expanded()).await {
                Ok(()) => {
                    self.sent();
                    return Ok(());
                }
                Err(error) if error.is::<NoActiveTurn>() => {
                    self.drain_finished_turn(session).await?
                }
                Err(error) => return Err(error),
            }
        }
        let id = session
            .start_turn_with_inputs(self.draft.expanded())
            .await?;
        self.started(id);
        Ok(())
    }

    async fn drain_finished_turn(&mut self, session: &mut Session) -> Result<()> {
        // The last reply and completion can arrive on either side of the rejection.
        // Process them under the old ID before turn/start resets the pending history.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while let Some(id) = self.turn_id.as_deref() {
            let Ok(event) = tokio::time::timeout_at(deadline, session.next_event()).await else {
                // Codex already confirmed the turn ended, even if the notification is missing.
                self.finish_turn();
                break;
            };
            if let Some(update) = session.handle_event(event?, Some(id)).await? {
                self.update(update);
            }
        }
        Ok(())
    }

    fn finish_turn(&mut self) {
        self.turn_id = None;
        self.busy_since = None;
        self.status.clear();
        self.messages.finish();
    }

    fn started(&mut self, id: String) {
        self.turn_id = Some(id);
        self.busy_since = Some(Instant::now());
        self.sent();
    }

    fn sent(&mut self) {
        self.messages
            .push(Role::User, mem::take(&mut self.draft).text);
        self.slash = Default::default();
        self.scroll = self.bottom;
    }

    fn error(&mut self, error: anyhow::Error) {
        self.messages.push(Role::Error, error.to_string());
        self.scroll = self.bottom;
    }

    fn update(&mut self, update: Update) {
        if self.status != STOPPING
            && matches!(
                update,
                Update::Delta { .. } | Update::AgentMessage { .. } | Update::Activity { .. }
            )
        {
            self.status.clear();
        }
        match update {
            Update::UserMessage(text) => self.messages.push(Role::User, text),
            Update::Delta { item_id, text } => self.messages.delta(item_id, text),
            Update::AgentMessage { item_id, text } => {
                self.messages.complete(item_id, text);
            }
            Update::Activity {
                item_id,
                activity,
                state,
            } => self.messages.activity(item_id, activity, state),
            Update::Status(message) => {
                if self.status != STOPPING {
                    self.status = message;
                }
            }
            Update::Prompt(prompt) => self.prompts.push_back(prompt),
            Update::Resolved(id) => {
                if self.prompts.front().is_some_and(|p| p.id == id) {
                    self.reset_reply();
                }
                self.prompts.retain(|p| p.id != id);
            }
            Update::Finished(result) => {
                self.finish_turn();
                if let Err(error) = result {
                    self.error(error);
                }
            }
        }
    }

    fn waiting(&self) -> bool {
        self.turn_id.is_some() && !self.messages.streaming() && self.status.is_empty()
    }

    fn draw_diff(&mut self, frame: &mut Frame, area: Rect) {
        self.diff_area = area;
        self.diff.draw(frame, area);
    }

    fn draw(&mut self, frame: &mut Frame, info: &SessionInfo, snapshot: Option<&Buffer>) {
        if snapshot.is_none() {
            self.diff_area = Rect::default();
        }
        let Some([area, footer]) = Self::chat_area(frame) else {
            self.selection = Default::default();
            return;
        };
        let show_diff = self.diff.focused || !self.diff.is_empty();
        let side_by_side = show_diff && frame.area().width >= 180;
        let stacked = show_diff && !side_by_side && area.height >= 17 && area.width >= 38;
        let single_pane = show_diff && !side_by_side && !stacked;
        let hidden = single_pane && !self.diff.focused;
        let diff_only = single_pane && self.diff.focused;
        let min_history = if side_by_side || diff_only { 3 } else { 1 }; // Diff header, body and keys.
        if let Some(previous) = snapshot {
            // Preserve the cursor and the new-lines badge while animating only the footer.
            if !self.diff.focused {
                self.draw_input(frame, area, min_history);
            }
            let cells = usize::from(footer.y - frame.area().y) * usize::from(frame.area().width);
            frame.buffer_mut().content[..cells].clone_from_slice(&previous.content[..cells]);
            self.draw_footer(frame, footer, info, hidden);
            return;
        }
        let wrap_status = self.draw_footer(frame, footer, info, hidden);
        if let Some(prompt) = self.prompts.front() {
            self.selection = Default::default();
            let [title, details, hint, input] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(1),
                Constraint::Length(2),
            ])
            .areas(area);
            frame.render_widget("Codex request".fg(T.warning).bold(), title);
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
            frame.render_widget(prompt.hint.fg(T.warning), hint);
            let (draft, cursor) = self.reply.layout(input.width, input.height);
            if prompt.secret {
                frame.render_widget("•".repeat(self.reply.text.chars().count()), input);
            } else {
                frame.render_widget(draft.fg(T.accent), input);
                frame.set_cursor_position(Position::new(input.x + cursor.x, input.y + cursor.y));
            }
            return;
        }
        // Some terminals insert IME preedit text at the cursor, shifting the rest
        // of that row. Keep the diff off input rows.
        let menu_area = self.draw_input(frame, area, min_history);
        if diff_only {
            self.selection = Default::default();
            self.draw_diff(frame, menu_area);
            return;
        }
        let history = menu_area;
        let mut history = if side_by_side {
            let [chat, divider, diff] = Layout::horizontal([
                Constraint::Percentage(34),
                Constraint::Length(2),
                Constraint::Fill(1),
            ])
            .areas(history);
            frame.render_widget(Block::new().borders(Borders::RIGHT).fg(T.rule), divider);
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
            frame.render_widget(Block::new().borders(Borders::TOP).fg(T.rule), divider);
            chat
        } else {
            history
        };
        // Leave space above the top rule without hiding the last visible message.
        if history.height > 1 {
            history.height -= 1;
        }
        let unread = self.draw_history(frame, history, wrap_status);
        if unread > 0 {
            let label = if unread == 1 {
                "↓ 1 new line".to_owned()
            } else {
                format!("↓ {unread} new lines")
            };
            let label = if label.width() <= history.width as usize {
                label
            } else {
                format!("↓ {unread}")
            };
            frame.render_widget(
                Line::from(label).fg(T.accent).right_aligned(),
                Rect::new(history.x, history.bottom(), history.width, 1),
            );
        }
        self.draw_slash(frame, menu_area);
        if let Some(picker) = &self.picker {
            picker.draw(frame, area, info, &self.defaults);
        }
    }

    fn draw_input(&mut self, frame: &mut Frame, area: Rect, min_history: u16) -> Rect {
        let max_lines = (area.height - min_history - 2).min((area.height / 3).clamp(3, 10));
        self.editor_width = area.width - 2;
        let (draft, cursor) = self.draft.layout(self.editor_width, max_lines);
        let [history, input] = Layout::vertical([
            Constraint::Min(min_history),
            Constraint::Length(draft.height() as u16 + 2),
        ])
        .areas(area);

        let rules = Block::new()
            .borders(Borders::TOP | Borders::BOTTOM)
            .border_style(Style::new().fg(T.rule));
        let [marker, editor] = Layout::horizontal([Constraint::Length(2), Constraint::Min(1)])
            .areas(rules.inner(input));
        frame.render_widget(rules, input);
        if self.diff.focused || self.picker.is_some() {
            frame.render_widget("❯".fg(T.muted), marker);
            frame.render_widget(draft.fg(T.muted), editor);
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
        let (name, effort) = self.defaults.display(info);
        let mut model = Line::from(plain_text(name).bold().fg(Color::Reset));
        let width = area.width as usize;
        let mut wrap_status = false;
        let elapsed = self.elapsed();
        let running = self.turn_id.is_some() && self.prompts.is_empty();
        let icon = if running {
            spinner(elapsed)
        } else if self.prompts.is_empty() {
            "○ "
        } else {
            "● "
        };
        let (status, color) = if !self.prompts.is_empty() {
            ("input required", T.warning)
        } else if self.turn_id.is_none() {
            ("idle", T.muted)
        } else if self.status == STOPPING {
            (STOPPING, T.warning)
        } else if self.waiting() {
            ("working", T.accent)
        } else if self.status.is_empty() {
            ("streaming", T.streaming)
        } else {
            // A long retry message can move into history to protect the shortcuts.
            let budget = width.saturating_sub(icon.width() + "working ".width());
            let actions = self.footer_actions(budget, hidden_diff);
            if plain_text(&self.status).width() + 3 + model.width().max(actions.width()) <= width {
                (self.status.as_str(), T.accent)
            } else {
                wrap_status = true;
                ("working", T.accent)
            }
        };
        if self.selection.selected() && self.prompts.is_empty() {
            frame.render_widget(self.selection.hint().fg(T.accent), area);
            return wrap_status;
        }
        let mut left = Line::from(vec![icon.fg(color), plain_text(status).fg(color)]);
        if running && elapsed.as_secs() > 0 {
            let timer = format!(" {}s", elapsed.as_secs());
            let actions = self.footer_actions(width.saturating_sub(left.width() + 1), hidden_diff);
            if left.width() + timer.width() + actions.width() < width {
                left.push_span(timer.fg(T.muted));
            }
        }
        if let Some(mode) = info.permissions {
            let label = mode.label();
            let budget = width.saturating_sub(left.width() + 1);
            if label.width() + 3 + self.footer_actions(budget, hidden_diff).width() <= budget {
                left.push_span(" · ");
                left.push_span(
                    label
                        .fg(if mode == Permissions::AllowAll {
                            T.warning
                        } else {
                            T.accent
                        })
                        .bold(),
                );
            }
        }
        let cwd = display_path(&info.cwd, std::env::home_dir().as_deref());
        let cwd = cwd.to_string_lossy();
        let path = Line::from(plain_text(&cwd)).fg(T.muted);
        // Reserve actions before allocating space to the path and provider.
        let budget = width.saturating_sub(left.width() + 1);
        let actions = self.footer_actions(budget, hidden_diff);
        let action_width = actions.width();
        let separator = if action_width > 0 { 3 } else { 0 };
        if let Some(level) = effort.map(plain_text)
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
        let available = remaining.saturating_sub(right.width() + 3);
        if self.prompts.is_empty()
            && !self.diff.focused
            && let Some(status) = self.diff.footer_error(available)
        {
            right.push_span(" · ");
            right.push_span(plain_text(&status).content.into_owned());
        }
        let key = "Shift+Tab";
        let label = " permissions · ";
        if show_model
            && self.turn_id.is_none()
            && self.prompts.is_empty()
            && !self.diff.focused
            && self.picker.is_none()
            && right.width() + key.width() + label.width() <= remaining
        {
            right
                .spans
                .splice(..0, [key.fg(Color::Reset).bold(), label.into()]);
        }

        let [state, directory, name] = Layout::horizontal([
            Constraint::Length(left.width().min(width) as u16),
            Constraint::Length(path_width as u16),
            Constraint::Fill(1),
        ])
        .areas(area);
        frame.render_widget(left.fg(T.muted), state);
        if path_width > 0 {
            draw_path(frame, directory, path);
        }
        frame.render_widget(right.right_aligned().fg(T.muted), name);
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
            if self.can_steer() {
                push("Enter", "steer");
            }
        }
        actions
    }

    fn draw_history(&mut self, frame: &mut Frame, area: Rect, wrap_status: bool) -> u16 {
        let [gutter, body] =
            Layout::horizontal([Constraint::Length(2), Constraint::Min(1)]).areas(area);
        let history = self
            .messages
            .lines(body.width, wrap_status.then_some(&self.status));
        let height = history
            .iter()
            .fold(0u16, |height, line| height.saturating_add(line.height()));
        let bottom = height.saturating_sub(area.height);
        if (self.scroll == self.bottom && !self.selection.active()) || self.scroll > bottom {
            self.scroll = bottom;
        }
        self.bottom = bottom;
        self.page = area.height.saturating_sub(1).max(1);

        if self.scroll == bottom || self.history_width != body.width {
            self.read_height = height;
        }
        self.history_width = body.width;
        self.read_height = self
            .read_height
            .min(height)
            .max(self.scroll.saturating_add(area.height));
        self.selection
            .draw(frame, gutter, body, self.scroll, history);
        height.saturating_sub(self.read_height)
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::session::{Activity, ActivityState, Input};
    use crossterm::event::{KeyEvent, MouseEvent};
    use ratatui::style::Modifier;
    use ratatui::{Terminal, backend::TestBackend};

    fn session_info() -> SessionInfo {
        SessionInfo {
            permissions: None,
            model: "gpt-5.5".into(),
            effort: None,
            provider: Some("openai".into()),
            cwd: "/work/project".into(),
        }
    }

    fn finish_reply(chat: &mut Chat, text: &str) {
        chat.update(Update::AgentMessage {
            item_id: None,
            text: text.into(),
        });
        chat.update(Update::Finished(Ok(text.into())));
    }

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn slash_menu_filters_completes_and_dismisses_without_switching_panes() {
        let mut chat = Chat::default();
        chat.handle(key(KeyCode::Char('/')));
        let menu = render(&mut chat, 80, 12).join("\n");
        assert!(menu.contains("❯ /model") && menu.contains("/effort") && menu.contains("/new"));
        chat.handle(key(KeyCode::Up));
        assert!(render(&mut chat, 16, 7).join("\n").contains("❯ /new"));
        chat.handle(key(KeyCode::Down));
        chat.handle(key(KeyCode::Down));
        chat.handle(key(KeyCode::Tab));
        assert!(!chat.diff.focused);
        assert_eq!(chat.draft.text, "/effort");
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::ChooseModel);
        chat.handle(Event::Paste("/n".into()));
        let filtered = render(&mut chat, 40, 10).join("\n");
        assert!(!filtered.contains("/model") && filtered.contains("❯ /new"));
        assert_eq!(chat.handle(key(KeyCode::Esc)), Action::None);
        assert_eq!(chat.draft.text, "/n");
        assert!(!render(&mut chat, 40, 10).join("\n").contains("❯ /new"));
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::Send);
        chat.handle(key(KeyCode::Backspace));
        chat.handle(key(KeyCode::Up));
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::New);
        chat.started("busy".into());
        chat.handle(key(KeyCode::Char('/')));
        assert!(!render(&mut chat, 80, 12).join("\n").contains("❯ /model"));
        assert_eq!(chat.handle(key(KeyCode::Esc)), Action::Cancel);
    }

    #[test]
    fn shift_tab_cycles_permissions_in_picker_order_and_keeps_the_draft() {
        use Permissions::*;
        assert_eq!(Permissions::next_after(None), ReadOnly);
        assert_eq!(Permissions::next_after(Some(ReadOnly)), Workspace);
        assert_eq!(Permissions::next_after(Some(Workspace)), AllowAll);
        assert_eq!(Permissions::next_after(Some(AllowAll)), ReadOnly);

        let mut chat = Chat::default();
        chat.draft.insert("unsent");
        for shortcut in [
            key(KeyCode::BackTab),
            Event::Key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)),
            Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT)),
        ] {
            assert_eq!(chat.handle(shortcut), Action::CyclePermissions);
            assert_eq!(chat.draft.text, "unsent");
            assert!(!chat.diff.focused && chat.picker.is_none());
        }
        assert!(render(&mut chat, 120, 12)[11].contains("Shift+Tab permissions"));
        chat.started("busy".into());
        assert_eq!(chat.handle(key(KeyCode::BackTab)), Action::None);
    }

    #[test]
    fn shift_tab_respects_menus_and_diff_focus() {
        let mut chat = Chat::default();
        chat.draft.insert("/");
        assert_eq!(chat.handle(key(KeyCode::BackTab)), Action::None);
        assert!(render(&mut chat, 80, 12).join("\n").contains("❯ /new"));
        chat.picker = Some(Picker::Permissions(Permissions::Workspace));
        assert_eq!(chat.handle(key(KeyCode::BackTab)), Action::None);
        assert_eq!(chat.handle(key(KeyCode::Esc)), Action::None);
        let mut chat = chat_with_diff();
        assert_eq!(chat.handle(key(KeyCode::BackTab)), Action::CyclePermissions);
        assert!(!chat.diff.focused);
        chat.handle(key(KeyCode::Tab));
        assert!(chat.diff.focused);
        assert_eq!(chat.handle(key(KeyCode::BackTab)), Action::None);
        assert!(!chat.diff.focused);
    }

    #[test]
    fn permissions_picker_is_local_and_only_applies_on_enter() {
        let mut chat = Chat::default();
        chat.draft.insert("/permissions");
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::ChoosePermissions);
        assert!(chat.draft.text.is_empty());
        chat.picker = Some(Picker::Permissions(Permissions::ReadOnly));
        let screen = render(&mut chat, 80, 12).join("\n");
        assert!(
            screen.contains("❯ Read only")
                && screen.contains("No sandbox")
                && !screen.contains("Default")
        );
        chat.handle(key(KeyCode::Down));
        assert!(render(&mut chat, 22, 7).join("\n").contains("❯ Workspace"));
        assert_eq!(chat.handle(key(KeyCode::Esc)), Action::None);
        assert!(chat.picker.is_none());
        chat.picker = Some(Picker::Permissions(Permissions::ReadOnly));
        chat.handle(key(KeyCode::End));
        assert_eq!(
            chat.handle(key(KeyCode::Enter)),
            Action::ApplyPermissions(Permissions::AllowAll)
        );
        assert!(chat.picker.is_none());

        let mut info = session_info();
        info.permissions = Some(Permissions::AllowAll);
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal
            .draw(|frame| chat.draw(frame, &info, None))
            .unwrap();
        let footer: String = terminal.backend().buffer().content[80 * 11..]
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(footer.contains("Allow All"));
        chat.started("busy".into());
        chat.draft.insert("/permissions");
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::None);
    }

    fn expanded_text(draft: &Draft) -> String {
        let mut input = draft.expanded();
        assert_eq!(input.len(), 1);
        let Input::Text(text) = input.pop().unwrap() else {
            panic!("Expected a text-only draft");
        };
        text
    }

    #[test]
    fn images_keep_their_position_among_text_and_folded_pastes() {
        let mut chat = Chat::default();
        chat.draft.insert("图[Image]");
        let long = "line\n".repeat(20);
        chat.handle(Event::Paste(long.clone()));
        chat.draft.paste_image(vec![2]);
        chat.handle(key(KeyCode::Left));
        chat.draft.paste_image(vec![1]);
        chat.draft.insert("和");
        assert_eq!(
            chat.draft.text,
            "图[Image][Pasted 20 lines][Image]和[Image]"
        );
        assert!(matches!(
            chat.draft.expanded().as_slice(),
            [Input::Text(text), Input::Image([1]), Input::Text(and), Input::Image([2])]
                if text == &format!("图[Image]{long}") && and == "和"
        ));
        chat.handle(key(KeyCode::Delete));
        chat.handle(key(KeyCode::Left));
        chat.handle(key(KeyCode::Backspace));
        assert_eq!(expanded_text(&chat.draft), format!("图[Image]{long}和"));
    }

    #[test]
    fn image_only_drafts_can_be_queued_and_cleared() {
        let mut chat = Chat::default();
        let paste = Event::Key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
        assert_eq!(
            chat.connecting_input(paste.clone(), Action::None),
            Action::PasteImage
        );
        chat.draft.paste_image(vec![1]);
        let queued = chat.connecting_input(key(KeyCode::Enter), Action::None);
        assert_eq!(queued, Action::Send);
        assert_eq!(chat.connecting_input(paste.clone(), queued), Action::Send);
        assert!(matches!(
            chat.draft.expanded().as_slice(),
            [Input::Image([1])]
        ));
        chat.started("id".into());
        assert!(chat.draft.expanded().is_empty());
        assert!(render(&mut chat, 80, 12).join("\n").contains("[Image]"));
        assert_eq!(chat.handle(paste.clone()), Action::PasteImage);
        chat.draft.paste_image(vec![2]);
        chat.handle(Event::Key(KeyEvent::new(
            KeyCode::Char('u'),
            KeyModifiers::CONTROL,
        )));
        assert!(chat.draft.expanded().is_empty());
        chat.diff.focused = true;
        assert_eq!(chat.handle(paste), Action::None);
    }

    #[test]
    fn folded_pastes_remain_distinct_and_move_and_delete_atomically() {
        let mut chat = Chat::default();
        let a = "一\n".repeat(128);
        let b = "二\n".repeat(128);
        let literal = "🙂[Pasted 128 lines]";
        chat.draft.insert(literal);
        chat.handle(Event::Paste(b.clone()));
        chat.handle(key(KeyCode::Left));
        chat.handle(Event::Paste(a.replace('\n', "\r\n")));
        assert_eq!(
            chat.draft.text,
            format!("{literal}[Pasted 128 lines][Pasted 128 lines]")
        );
        assert_eq!(expanded_text(&chat.draft), format!("{literal}{a}{b}"));
        chat.handle(key(KeyCode::Right));
        chat.handle(key(KeyCode::Backspace));
        assert_eq!(expanded_text(&chat.draft), format!("{literal}{a}"));
        chat.handle(key(KeyCode::Home));
        chat.handle(key(KeyCode::Delete));
        chat.handle(key(KeyCode::Char('好')));
        chat.handle(key(KeyCode::End));
        chat.handle(key(KeyCode::Left));
        chat.handle(key(KeyCode::Delete));
        assert_eq!(expanded_text(&chat.draft), "好[Pasted 128 lines]");
        chat.handle(Event::Paste("文".repeat(2000)));
        assert!(chat.draft.text.ends_with("[Pasted 2000 chars]"));
        chat.handle(Event::Key(KeyEvent::new(
            KeyCode::Char('u'),
            KeyModifiers::CONTROL,
        )));
        assert!(chat.draft.expanded().is_empty());
    }

    #[test]
    fn queued_paste_preserves_payload_and_stays_compact_in_history() {
        let mut chat = Chat::default();
        chat.handle(Event::Paste("x\r\ny\r".into()));
        assert_eq!(chat.draft.text, "x\ny\n");
        let text = "unabridged\n".repeat(128);
        chat.connecting_input(Event::Paste(text.clone()), Action::None);
        let queued = chat.connecting_input(key(KeyCode::Enter), Action::None);
        assert_eq!(queued, Action::Send);
        assert_eq!(
            chat.connecting_input(key(KeyCode::Backspace), queued),
            Action::Send
        );
        assert_eq!(expanded_text(&chat.draft), format!("x\ny\n{text}"));
        chat.started("t".into());
        let screen = render(&mut chat, 80, 12).join("\n");
        assert!(screen.contains("[Pasted 128 lines]") && !screen.contains("unabridged"));
        assert!(chat.draft.expanded().is_empty());
    }

    #[test]
    fn only_code_blocks_are_shaded_in_chat() {
        let mut chat = Chat::default();
        chat.messages.push(Role::User, "question".into());
        chat.messages
            .push(Role::Agent, "answer\n```rs\nlet a = 1;\n```\nend".into());
        chat.draft.insert("中文");
        let mut terminal = Terminal::new(TestBackend::new(60, 14)).unwrap();
        terminal
            .draw(|f| chat.draw(f, &session_info(), None))
            .unwrap();
        let b = terminal.backend().buffer();
        for (row, color) in [
            (0, Color::Reset),
            (2, Color::Reset),
            (3, T.surface),
            (4, Color::Reset),
            (10, Color::Reset),
            (11, Color::Reset),
            (12, Color::Reset),
        ] {
            assert_eq!(b[(58, row)].bg, color);
        }
        assert_eq!(b[(1, 0)].fg, T.accent);
        assert!((1..59).all(|x| b[(x, 0)].bg == Color::Reset));
        assert_eq!(b[(3, 0)].fg, Color::Reset);
        assert_eq!(b[(9, 3)].fg, T.ink);
        assert_eq!(b[(3, 11)].fg, Color::Reset);
        assert!((10..=12).all(|y| b[(0, y)].symbol() == " "));
        assert_eq!(b[(3, 11)].symbol(), "中");
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            Position::new(7, 11)
        );
    }

    #[test]
    fn timer_redraw_keeps_the_body_and_cursor_in_place() {
        let mut chat = chat_with_diff();
        chat.draft.insert("question");
        chat.started("turn".into());
        chat.draft.insert("draft\n中文");
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        let snapshot = terminal
            .draw(|f| chat.draw(f, &session_info(), None))
            .unwrap()
            .buffer
            .clone();
        let cursor = terminal.get_cursor_position().unwrap();
        let diff = chat.diff_area;
        chat.busy_since = Some(Instant::now() - Duration::from_secs(12));
        terminal
            .draw(|f| chat.draw(f, &session_info(), Some(&snapshot)))
            .unwrap();
        let after = terminal.backend().buffer();
        assert_eq!(&snapshot.content[..120 * 23], &after.content[..120 * 23]);
        let footer: String = after.content[120 * 23..]
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(footer.contains("working 12s"));
        assert_eq!(chat.diff_area, diff);
        assert_eq!(terminal.get_cursor_position().unwrap(), cursor);
    }

    #[test]
    fn elapsed_time_and_new_line_count_follow_turn_and_scroll_state() {
        let mut chat = Chat::default();
        chat.draft.insert("go");
        chat.started("t".into());
        chat.busy_since = Some(Instant::now() - Duration::from_secs(8));
        assert!(render(&mut chat, 80, 12)[11].contains("working 8s"));
        assert!(render(&mut chat, 23, 12)[11].contains("Esc cancel"));
        chat.update(Update::Delta {
            item_id: "i".into(),
            text: "line\n".repeat(20),
        });
        render(&mut chat, 80, 12);
        chat.handle(key(KeyCode::PageUp));
        assert!(!render(&mut chat, 80, 12)[7].contains('↓'));
        chat.update(Update::Delta {
            item_id: "i".into(),
            text: "extra\n".repeat(3),
        });
        assert!(render(&mut chat, 80, 12)[7].contains("↓ 3 new lines"));
        chat.handle(key(KeyCode::PageDown));
        chat.handle(key(KeyCode::PageDown));
        assert!(!render(&mut chat, 80, 12)[7].contains('↓'));
        finish_reply(&mut chat, "done");
        assert!(chat.busy_since.is_none());
        assert!(render(&mut chat, 80, 12)[11].contains("○ idle"));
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
            .draw(|frame| chat.draw_connecting(frame, &action, Wait::Connect))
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
    fn startup_preview_updates_the_footer_and_open_picker_without_changing_selection() {
        let mut terminal = Terminal::new(TestBackend::new(100, 15)).unwrap();
        let info = SessionInfo::initial("/work".into(), None, None, None);
        let mut chat = Chat::default();
        chat.draft.insert("unsent");
        let mut screen = |chat: &mut Chat| {
            terminal
                .draw(|frame| chat.draw(frame, &info, None))
                .unwrap();
            terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|c| c.symbol())
                .collect::<String>()
        };
        assert!(screen(&mut chat).ends_with("Codex default "));
        chat.picker = Some(Picker::Model(
            ModelPicker::new(vec![crate::session::Model::default()], &info).unwrap(),
        ));
        chat.defaults =
            model_picker::Defaults::parse("model = 'configured'\nmodel_reasoning_effort = 'high'")
                .unwrap();
        let preview = screen(&mut chat);
        assert!(preview.contains("Codex default ✓") && preview.matches("configured").count() == 2);
        assert!(preview.ends_with("configured high "));
        assert_eq!(
            chat.handle(key(KeyCode::Enter)),
            Action::ApplyModel(info.selection())
        );
        assert!(info.model.is_empty() && info.effort.is_none());
        assert_eq!(chat.draft.text, "unsent");
    }

    #[tokio::test]
    async fn startup_accepts_local_commands_and_deepseek_without_a_server() {
        let mut terminal = Terminal::new(TestBackend::new(120, 22)).unwrap();
        let mut connected = None;
        let events = futures_util::stream::iter(
            [
                Event::Paste("/new".into()),
                key(KeyCode::Enter),
                Event::Paste("/permissions".into()),
                key(KeyCode::Enter),
                key(KeyCode::Down),
                key(KeyCode::Enter),
                Event::Paste("unsent".into()),
                Event::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)),
                key(KeyCode::End),
                key(KeyCode::Right),
                key(KeyCode::Enter),
                key(KeyCode::Esc),
            ]
            .map(Ok),
        );
        let info = SessionInfo::initial("/missing/path".into(), None, None, None);
        chat_loop(&mut terminal, events, info, &mut connected)
            .await
            .unwrap();
        assert!(connected.is_none());
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(screen.contains("unsent") && screen.contains("Workspace"));
        assert!(screen.contains("deepseek-v4-pro max") && screen.contains("idle"));
    }

    #[tokio::test]
    async fn escape_drops_slow_first_connection_and_keeps_the_draft() {
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        let mut chat = Chat::default();
        chat.draft.insert("unsent");
        let mut events = futures_util::stream::iter([Ok(key(KeyCode::Esc))]);
        let action = chat
            .prepare_chat(&mut terminal, &mut events, Wait::Connect, async |_| {
                std::future::pending().await
            })
            .await
            .unwrap();
        assert_eq!(action, Action::None);
        assert!(chat.busy_since.is_none());
        assert_eq!(chat.draft.text, "unsent");
    }

    #[tokio::test]
    async fn failed_switch_never_sends_the_draft_on_the_previous_thread() {
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        let mut chat = Chat::default();
        chat.draft.insert("unsent");
        let mut events = futures_util::stream::pending();
        let action = chat
            .prepare_chat(&mut terminal, &mut events, Wait::Switch, async |_| {
                anyhow::bail!("refused")
            })
            .await
            .unwrap();
        assert_eq!(action, Action::None);
        assert_eq!(chat.draft.text, "unsent");
        assert!(render(&mut chat, 80, 12).join("").contains("refused"));
    }

    #[test]
    fn pending_thread_queues_picker_and_allows_immediate_exit() {
        let mut chat = Chat::default();
        let ctrl = |c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
        chat.draft.insert("draft");
        let queued = chat.connecting_input(ctrl('p'), Action::None);
        assert_eq!(queued, Action::ChooseModel);
        assert_eq!(chat.draft.text, "draft");
        assert_eq!(chat.connecting_input(ctrl('c'), queued), Action::Quit);
        assert_eq!(chat.connecting_input(ctrl('c'), Action::Send), Action::Quit);
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> Event {
        Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn click(chat: &mut Chat, x: u16, y: u16) -> Action {
        use MouseButton::Left;
        assert_eq!(
            chat.handle(mouse(MouseEventKind::Down(Left), x, y)),
            Action::None
        );
        chat.handle(mouse(MouseEventKind::Up(Left), x, y))
    }

    #[test]
    fn generated_image_replaces_in_place_and_keeps_drag_copy_literal() {
        let mut chat = Chat::default();
        let path = "images/设计 draft.png";
        chat.messages.activity(
            "img".into(),
            Activity::Tool("Generate image".into()),
            ActivityState::Running,
        );
        chat.messages.push(Role::Agent, "another message".into());
        chat.messages.activity(
            "img".into(),
            Activity::GeneratedImage(path.into()),
            ActivityState::Completed,
        );
        chat.messages.finish();
        let rows = render(&mut chat, 64, 12);
        assert!(!rows[0].contains("[Open]"));
        assert!(rows[2].contains("another message"));
        assert!(!rows.join("").contains("Generate image"));
        assert_eq!(click(&mut chat, 11, 0), Action::Reveal(path.into()));
        let end = 3 + path.width() as u16;
        assert_eq!(click(&mut chat, end, 0), Action::None);
        drag(&mut chat, (3, 0), (end - 1, 0));
        render(&mut chat, 64, 12);
        assert_eq!(
            chat.selection.take_pending_copy(),
            Some(Action::Copy(path.into()))
        );
    }

    #[test]
    fn wrapped_image_targets_follow_scrolling_and_cancel_on_drag() {
        use MouseButton::Left;
        let mut chat = Chat::default();
        let path = "art/abcdefghijklmnopqrstu.png";
        finish_reply(&mut chat, &format!("Here\n`{path}`\n1\n2\n3\n4\n5\n6\n7"));
        render(&mut chat, 22, 10);
        assert_eq!(click(&mut chat, 4, 0), Action::None);
        chat.scroll = 2;
        let rows = render(&mut chat, 22, 10);
        assert!(rows[0].contains(".png"));
        assert_eq!(click(&mut chat, 3, 0), Action::Reveal(path.into()));
        chat.handle(mouse(MouseEventKind::Down(Left), 3, 0));
        chat.handle(mouse(MouseEventKind::Drag(Left), 4, 0));
        assert_eq!(
            chat.handle(mouse(MouseEventKind::Up(Left), 3, 0)),
            Action::None
        );
    }

    #[test]
    fn files_and_images_share_one_action_only_after_the_reply_completes() {
        let mut chat = Chat::default();
        chat.messages.push(Role::User, "[Image] user.png".into());
        chat.messages.activity(
            "f".into(),
            Activity::File("Edit files", "folder/my code.rs".into()),
            ActivityState::Completed,
        );
        let text = "![preview](art/demo 1.png) and [file](reports/Q4 report.pdf)\n`src/lib.rs:42:5` README.md\n```\ncode.png\n```\n![remote](https://example.com/remote.png)".to_owned();
        chat.messages.delta("m".into(), text.clone());
        render(&mut chat, 80, 16);
        assert_eq!(click(&mut chat, 4, 5), Action::None);
        chat.messages.complete(Some("m".into()), text);
        let rows = render(&mut chat, 80, 16);
        assert!(!rows.join("").contains("[Open]"));
        for (y, name) in [
            (2, "folder/my code.rs"),
            (4, "art/demo 1.png"),
            (4, "reports/Q4 report.pdf"),
            (5, "src/lib.rs"),
            (5, "README.md"),
        ] {
            let row = &rows[y];
            let col = row[..row.find(name).unwrap()].width() as u16;
            assert_eq!(click(&mut chat, col, y as u16), Action::Reveal(name.into()));
        }
        for (x, y) in [(4, 0), (6, 6), (16, 7)] {
            assert_eq!(click(&mut chat, x, y), Action::None);
        }
    }

    #[test]
    fn git_diff_clicks_use_worktree_root_and_ignore_counts_and_drag() {
        let mut chat = chat_with_diff();
        let rows = render(&mut chat, 100, 24);
        let x = rows[1].find("demo.rs").unwrap() as u16;
        assert_eq!(
            click(&mut chat, x, 1),
            Action::Reveal(Path::new("/work").join("demo.rs"))
        );
        assert_eq!(click(&mut chat, x + 7, 1), Action::None);
        chat.handle(mouse(MouseEventKind::Down(MouseButton::Left), x, 1));
        chat.handle(mouse(MouseEventKind::Drag(MouseButton::Left), x + 1, 1));
        assert_eq!(
            chat.handle(mouse(MouseEventKind::Up(MouseButton::Left), x, 1)),
            Action::None
        );
    }

    fn drag(chat: &mut Chat, from: (u16, u16), to: (u16, u16)) {
        use MouseButton::Left;
        chat.handle(mouse(MouseEventKind::Down(Left), from.0, from.1));
        chat.handle(mouse(MouseEventKind::Drag(Left), to.0, to.1));
        chat.handle(mouse(MouseEventKind::Up(Left), to.0, to.1));
    }

    #[test]
    fn auto_copy_uses_the_release_position_once_and_keeps_ctrl_c_from_quitting() {
        use MouseButton::Left;
        let mut chat = Chat::default();
        chat.messages.push(Role::User, "hello 你好!".into());
        render(&mut chat, 60, 12);
        chat.handle(mouse(MouseEventKind::Down(Left), 3, 0));
        chat.handle(mouse(MouseEventKind::Drag(Left), 6, 0));
        assert!(render(&mut chat, 60, 12)[11].contains("Release to copy"));
        assert_eq!(chat.selection.take_pending_copy(), None);
        chat.handle(mouse(MouseEventKind::Up(Left), 12, 0));
        render(&mut chat, 60, 12);
        let copy = Action::Copy("hello 你好".into());
        assert_eq!(chat.selection.take_pending_copy().as_ref(), Some(&copy));
        assert!(render(&mut chat, 60, 12)[11].contains("Copy sent"));
        assert_eq!(chat.selection.take_pending_copy(), None);
        let ctrl_c = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(chat.handle(ctrl_c), copy);
    }

    #[test]
    fn clicks_cancelled_drags_and_blank_selections_leave_the_clipboard_alone() {
        use MouseButton::Left;
        let mut chat = Chat::default();
        chat.messages.push(Role::User, "hello   world".into());
        render(&mut chat, 60, 12);
        drag(&mut chat, (3, 0), (3, 0));
        render(&mut chat, 60, 12);
        assert_eq!(chat.selection.take_pending_copy(), None);
        chat.handle(mouse(MouseEventKind::Down(Left), 3, 0));
        chat.handle(mouse(MouseEventKind::Drag(Left), 7, 0));
        render(&mut chat, 60, 12);
        assert_eq!(chat.handle(key(KeyCode::Esc)), Action::None);
        chat.handle(mouse(MouseEventKind::Up(Left), 7, 0));
        render(&mut chat, 60, 12);
        assert_eq!(chat.selection.take_pending_copy(), None);
        for (from, to) in [(8, 10), (20, 30)] {
            drag(&mut chat, (from, 0), (to, 0));
            render(&mut chat, 60, 12);
            assert_eq!(chat.selection.take_pending_copy(), Some(Action::None));
            assert!(!chat.selection.active());
        }
    }

    #[test]
    fn reverse_selection_highlights_whole_graphemes_and_copies_rendered_markdown() {
        let mut chat = Chat::default();
        chat.messages
            .push(Role::Agent, "a**你好**e\u{301}🙂z".into());
        chat.draft.insert("unsent");
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal
            .draw(|f| chat.draw(f, &session_info(), None))
            .unwrap();
        // Start and end on the second cells of the emoji and the first Han character.
        drag(&mut chat, (10, 0), (5, 0));
        terminal
            .draw(|f| chat.draw(f, &session_info(), None))
            .unwrap();
        let b = terminal.backend().buffer();
        for x in [4, 6, 8, 9] {
            assert!(b[(x, 0)].modifier.contains(Modifier::REVERSED));
        }
        for x in [1, 3, 11] {
            assert!(!b[(x, 0)].modifier.contains(Modifier::REVERSED));
        }
        let ctrl_c = || Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(chat.handle(ctrl_c()), Action::Copy("你好e\u{301}🙂".into()));
        assert_eq!(chat.draft.text, "unsent");
        assert_eq!(chat.handle(ctrl_c()), Action::Quit);
    }

    #[test]
    fn mouse_copy_preserves_hard_breaks_and_code_indentation_across_wraps() {
        let mut chat = Chat::default();
        chat.messages
            .push(Role::User, "0123456789 abcdefghijklmnopqrstuv".into());
        chat.messages
            .push(Role::Agent, "```rs\n  let x = 1;\n  x\n```".into());
        let before = render(&mut chat, 14, 18);
        assert_eq!(before[0].trim(), "❯ 0123456789");
        assert_eq!(before[1].trim(), "abcdefghij");
        assert_eq!(before[2].trim(), "klmnopqrst");
        drag(&mut chat, (5, 0), (13, 17));
        render(&mut chat, 14, 18);
        assert_eq!(
            chat.handle(mouse(MouseEventKind::Down(MouseButton::Right), 6, 3)),
            Action::Copy("23456789 abcdefghijklmnopqrstuv\n\n  let x = 1;\n  x".into())
        );
    }

    #[test]
    fn selection_stays_on_history_rows_while_scrolling_and_streaming() {
        let mut chat = Chat {
            turn_id: Some("turn".into()),
            ..Default::default()
        };
        chat.messages
            .delta("a".into(), "one\ntwo\nthree\nfour\nfive\nsix".into());
        render(&mut chat, 60, 9);
        assert_eq!(chat.scroll, 2);
        chat.handle(mouse(MouseEventKind::Down(MouseButton::Left), 5, 3));
        chat.update(Update::Delta {
            item_id: "a".into(),
            text: "\nseven".into(),
        });
        render(&mut chat, 60, 9);
        assert_eq!(chat.scroll, 2);
        chat.handle(mouse(MouseEventKind::ScrollUp, 3, 0));
        render(&mut chat, 60, 9);
        chat.handle(mouse(MouseEventKind::Up(MouseButton::Left), 3, 0));
        render(&mut chat, 60, 9);
        assert_eq!(
            chat.selection.take_pending_copy(),
            Some(Action::Copy("two\nthree\nfour\nfive\nsix".into()))
        );
    }

    #[test]
    fn released_selection_stops_at_the_current_end_of_a_stream() {
        let mut chat = Chat::default();
        chat.messages.delta("a".into(), "hello".into());
        render(&mut chat, 60, 9);
        drag(&mut chat, (25, 0), (3, 0));
        render(&mut chat, 60, 9);
        assert_eq!(
            chat.selection.take_pending_copy(),
            Some(Action::Copy("hello".into()))
        );
        chat.messages.delta("a".into(), " world".into());
        render(&mut chat, 60, 9);
        assert_eq!(chat.selection.take_pending_copy(), None);
        assert_eq!(chat.selection.take(), "hello");
    }

    #[test]
    fn selection_excludes_other_panes_and_esc_clears_before_cancel() {
        let mut chat = chat_with_diff();
        chat.turn_id = Some("turn".into());
        chat.messages.push(Role::User, "hello world".into());
        render(&mut chat, 180, 20);
        for (x, y) in [(chat.diff_area.x, 0), (3, 17), (1, 0)] {
            drag(&mut chat, (x, y), (7, 0));
            assert!(!chat.selection.active());
        }
        drag(&mut chat, (3, 0), (7, 0));
        assert!(chat.selection.selected());
        assert_eq!(chat.handle(key(KeyCode::Esc)), Action::None);
        assert!(!chat.selection.active());
        assert_eq!(chat.handle(key(KeyCode::Esc)), Action::Cancel);
        drag(&mut chat, (3, 0), (3, 0));
        assert!(!chat.selection.active());
    }

    fn model_picker() -> Picker {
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
        Picker::Model(ModelPicker::new(models, &info).unwrap())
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
        chat.picker = Some(Picker::Model(
            ModelPicker::new(models, &session_info()).unwrap(),
        ));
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
    fn resume_picker_handles_loading_empty_selection_and_cancel() {
        let mut chat = Chat::default();
        finish_reply(&mut chat, "current answer");
        chat.handle(Event::Paste("/res".into()));
        assert!(render(&mut chat, 80, 14).join("").contains("❯ /resume"));
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::ChooseChat);
        assert!(chat.draft.text.is_empty());
        chat.picker = Some(Picker::Resume(resume::ResumePicker::new(
            "/work".into(),
            None,
        )));
        assert!(render(&mut chat, 80, 14).join("").contains("Loading chats"));
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::None);
        let Some(Picker::Resume(picker)) = &mut chat.picker else {
            panic!()
        };
        picker.loading = None;
        assert!(
            render(&mut chat, 80, 14)
                .join("")
                .contains("No other saved chats")
        );
        chat.handle(key(KeyCode::Esc));
        assert!(chat.picker.is_none());
        assert!(
            render(&mut chat, 80, 14)
                .join("")
                .contains("current answer")
        );

        let mut picker = resume::ResumePicker::new("/work".into(), None);
        picker.loading = None;
        picker.chats = serde_json::from_value(serde_json::json!([
            {"id":"one", "cwd":"/work", "name":"Named chat", "preview":"fallback"},
            {"id":"two", "cwd":"/work", "preview":"上次\n讨论", "model":"gpt"}
        ]))
        .unwrap();
        chat.picker = Some(Picker::Resume(picker));
        chat.handle(key(KeyCode::Up));
        let screen = render(&mut chat, 80, 14).join("");
        assert!(
            screen.contains("Named chat")
                && screen.replace(' ', "").contains("上次讨论")
                && screen.contains("gpt · two")
        );
        assert!(
            matches!(chat.handle(key(KeyCode::Enter)), Action::Resume(saved) if saved.id == "two")
        );
        assert!(chat.picker.is_none());
    }

    #[tokio::test]
    async fn cancelled_or_failed_resume_preserves_chat_and_unsent_draft() {
        let mut terminal = Terminal::new(TestBackend::new(80, 16)).unwrap();
        let mut chat = Chat::default();
        finish_reply(&mut chat, "current answer");
        let mut events = futures_util::stream::iter([
            Ok(Event::Paste("queued".into())),
            Ok(key(KeyCode::Enter)),
            Ok(key(KeyCode::Esc)),
            Ok(key(KeyCode::Esc)),
        ]);
        let action = chat
            .prepare_chat(&mut terminal, &mut events, Wait::Resume, async |_| {
                std::future::pending().await
            })
            .await
            .unwrap();
        assert_eq!(action, Action::None);
        assert_eq!(chat.draft.text, "queued");
        assert!(
            render(&mut chat, 80, 16)
                .join("")
                .contains("current answer")
        );

        chat.draft = Draft::default();
        let mut events = futures_util::stream::pending();
        let action = chat
            .prepare_chat(&mut terminal, &mut events, Wait::Resume, async |_| {
                anyhow::bail!("unavailable")
            })
            .await
            .unwrap();
        assert_eq!(action, Action::None);
        let screen = render(&mut chat, 80, 16).join("");
        assert!(screen.contains("current answer") && screen.contains("unavailable"));
    }

    #[tokio::test]
    async fn new_is_idle_only_and_clears_the_chat_view() {
        let mut chat = Chat::default();
        chat.draft.insert("old");
        chat.started("busy".into());
        chat.draft.insert("/new");
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::None);
        finish_reply(&mut chat, "old answer");
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::New);
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        let mut events = futures_util::stream::pending();
        let action = chat
            .prepare_chat(&mut terminal, &mut events, Wait::New, async |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(action, Action::None);
        assert!(chat.messages.is_empty() && chat.draft.text.is_empty());
        chat.draft.insert("/new task");
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::Send);
    }

    #[tokio::test]
    async fn new_chat_queues_only_for_the_new_thread_and_keeps_the_draft_on_failure() {
        use std::{cell::Cell, future::poll_fn, task::Poll};

        for success in [true, false] {
            let mut chat = Chat::default();
            finish_reply(&mut chat, "previous answer");
            let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
            // Resolve the request only after all keystrokes have been handled.
            let typed = Cell::new(false);
            let mut events = futures_util::stream::iter([
                Event::Paste("next question".into()),
                key(KeyCode::Enter),
                key(KeyCode::Char('!')),
            ])
            .map(|event| {
                typed.set(event == key(KeyCode::Char('!')));
                Ok(event)
            })
            .chain(futures_util::stream::pending());
            let action = chat
                .prepare_chat(&mut terminal, &mut events, Wait::New, async |_| {
                    poll_fn(|_| {
                        if typed.get() {
                            Poll::Ready(())
                        } else {
                            Poll::Pending
                        }
                    })
                    .await;
                    anyhow::ensure!(success, "refused");
                    Ok(())
                })
                .await
                .unwrap();
            let screen: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|c| c.symbol())
                .collect();
            assert!(screen.contains("message queued · Esc cancel · starting new chat"));
            assert_eq!(chat.draft.text, "next question");
            assert!(chat.busy_since.is_none());
            if success {
                assert_eq!(action, Action::Send);
                assert!(chat.messages.is_empty());
            } else {
                assert_eq!(action, Action::None);
                let screen = render(&mut chat, 80, 12).join("\n");
                assert!(screen.contains("previous answer") && screen.contains("refused"));
            }
        }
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
        assert_status_color(&mut chat, T.warning);
        assert!(screen[13].contains("gpt-5.5"));
        assert!(screen[13].contains("Esc decline"));
        chat.handle(key(KeyCode::Char('y')));
        chat.handle(mouse(MouseEventKind::ScrollDown, 30, 5));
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
    fn spinner_animates_from_the_first_frame() {
        assert_eq!(spinner(Duration::ZERO), "⠋ ");
        assert_eq!(spinner(TICK), "⠙ ");
        assert_eq!(spinner(TICK * 10), "⠋ ");
    }

    fn animated_status(footer: &str) -> &str {
        let (icon, status) = footer.trim_start().split_once(' ').unwrap();
        assert!(icon.chars().count() == 1 && "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏".contains(icon));
        status
    }

    #[test]
    fn footer_colors_follow_the_turn() {
        let mut chat = Chat::default();
        assert_status_color(&mut chat, T.muted);
        chat.started("turn1".into());
        assert_status_color(&mut chat, T.accent);
        assert!(animated_status(&render(&mut chat, 80, 12)[11]).starts_with("working · "));
        chat.update(Update::Status("Editing files…".into()));
        assert_status_color(&mut chat, T.accent);
        chat.update(Update::Delta {
            item_id: "item".into(),
            text: "answer".into(),
        });
        assert_status_color(&mut chat, T.streaming);
        chat.update(Update::Status(STOPPING.into()));
        assert_status_color(&mut chat, T.warning);
        finish_reply(&mut chat, "done");
        assert_status_color(&mut chat, T.muted);
    }

    fn assert_status_color(chat: &mut Chat, color: Color) {
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal
            .draw(|frame| chat.draw(frame, &session_info(), None))
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(1, 11)].fg, color);
        assert_eq!(buffer[(3, 11)].fg, color);
        let model = (1..79)
            .find(|&x| buffer[(x, 11)].symbol() == "g" && buffer[(x + 1, 11)].symbol() == "p")
            .unwrap();
        assert!(buffer[(model, 11)].modifier.contains(Modifier::BOLD));
        if model + 6 < 78 {
            assert_eq!(buffer[(78, 11)].fg, T.muted);
        }
    }

    #[test]
    fn footer_prioritizes_actions_when_the_model_does_not_fit() {
        let mut chat = Chat::default();
        let screen = render(&mut chat, 80, 12);
        assert!(!screen.join("\n").contains("TurtleShell"));
        assert_eq!(screen[10].trim(), "─".repeat(78));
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
        chat.update(Update::Activity {
            item_id: "cmd".into(),
            activity: Activity::Command("/bin/zsh -lc 'cargo test --locked'".into()),
            state: ActivityState::Running,
        });
        let screen = render(&mut chat, 80, 12);
        assert!(screen[0].contains("❯ test"));
        assert_eq!(screen[2].trim(), "$ cargo test --locked  · running");
        assert!(screen[7].trim().is_empty());
        assert!(animated_status(&screen[11]).starts_with("working · /work/project"));
        assert_eq!(screen.join("\n").matches("$ cargo test").count(), 1);

        let screen = render(&mut chat, 22, 12);
        assert!(screen[2].contains("$ cargo test"));
        assert!(animated_status(&screen[11]).starts_with("working"));
        assert!(screen[11].trim_end().ends_with("Esc cancel"));
        chat.update(Update::Activity {
            item_id: "cmd".into(),
            activity: Activity::Command("cargo test --locked".into()),
            state: ActivityState::Exit(0),
        });
        let screen = render(&mut chat, 80, 12);
        assert_eq!(screen[2].trim(), "$ cargo test --locked  · exit 0");
        assert!(animated_status(&screen[11]).starts_with("working"));
        chat.update(Update::Delta {
            item_id: "item".into(),
            text: "done".into(),
        });
        assert!(animated_status(&render(&mut chat, 22, 12)[11]).starts_with("streaming"));
        finish_reply(&mut chat, "done");
        assert!(render(&mut chat, 22, 12)[11].contains("○ idle"));
    }

    #[test]
    fn commands_keep_their_own_status_and_position_after_completion() {
        let mut chat = chat_with_diff();
        chat.draft.insert("test");
        chat.started("turn1".into());
        for (id, command) in [("a", "/bin/zsh -lc 'pwd; ls | wc -l'"), ("b", "cargo test")] {
            chat.update(Update::Activity {
                item_id: id.into(),
                activity: Activity::Command(command.into()),
                state: ActivityState::Running,
            });
        }
        for width in [150, 180] {
            let screen = render(&mut chat, width, 18);
            let entries: Vec<_> = screen
                .iter()
                .filter_map(|line| line.trim_start().strip_prefix("$ "))
                .map(|text| text.split('│').next().unwrap().trim())
                .collect();
            assert_eq!(
                entries,
                ["pwd", "ls | wc -l  · running", "cargo test  · running"]
            );
            assert!(animated_status(&screen[17]).starts_with("working · "));
        }

        chat.update(Update::Activity {
            item_id: "b".into(),
            activity: Activity::Command("cargo test".into()),
            state: ActivityState::Exit(1),
        });
        let screen = render(&mut chat, 180, 18).join("\n");
        assert!(screen.contains("$ ls | wc -l  · running"));
        assert!(screen.contains("$ cargo test  · exit 1"));
        chat.update(Update::Activity {
            item_id: "a".into(),
            activity: Activity::Command("pwd; ls | wc -l".into()),
            state: ActivityState::Exit(0),
        });
        finish_reply(&mut chat, "done");
        let screen = render(&mut chat, 180, 18).join("\n");
        assert_eq!(screen.matches("$ ").count(), 3);
        assert!(screen.contains("$ ls | wc -l  · exit 0"));
        assert!(screen.contains("$ cargo test  · exit 1"));
    }

    #[test]
    fn interleaved_tools_and_replies_keep_their_own_rows_across_turns() {
        let mut chat = Chat::default();
        chat.draft.insert("inspect");
        chat.started("t1".into());
        let tool = |id: &str, state| Update::Activity {
            item_id: id.into(),
            activity: Activity::Tool("files.read".into()),
            state,
        };
        chat.update(Update::AgentMessage {
            item_id: Some("p".into()),
            text: "Checking".into(),
        });
        chat.update(tool("a", ActivityState::Running));
        chat.update(Update::Activity {
            item_id: "cmd".into(),
            activity: Activity::Command("pwd".into()),
            state: ActivityState::Exit(0),
        });
        chat.update(tool("b", ActivityState::Running));
        chat.update(tool("b", ActivityState::Failed));
        chat.update(Update::Delta {
            item_id: "reply".into(),
            text: "Ans".into(),
        });
        let screen = render(&mut chat, 80, 24);
        assert_eq!(screen[2].trim(), "● Checking");
        assert_eq!(screen[4].trim(), "◆ files.read  · running");
        assert_eq!(screen[6].trim(), "$ pwd  · exit 0");
        assert_eq!(screen[8].trim(), "◆ files.read  · failed");
        assert_eq!(screen[10].trim(), "● Ans");
        chat.update(tool("a", ActivityState::Completed));
        finish_reply(&mut chat, "Answer");
        chat.draft.insert("again");
        chat.started("t2".into());
        chat.update(tool("a", ActivityState::Running));
        chat.update(Update::Delta {
            item_id: "reply".into(),
            text: "Partial".into(),
        });
        chat.update(Update::Finished(Err(anyhow::anyhow!("aborted"))));
        let screen = render(&mut chat, 80, 26);
        assert_eq!(screen[4].trim(), "◆ files.read  · done");
        assert_eq!(screen[8].trim(), "◆ files.read  · failed");
        assert_eq!(screen[10].trim(), "● Answer");
        assert_eq!(screen[14].trim(), "◆ files.read  · interrupted");
        assert_eq!(screen[16].trim(), "● Partial");
        assert_eq!(screen[18].trim(), "! aborted");
        drag(&mut chat, (3, 6), (30, 6));
        render(&mut chat, 80, 26);
        assert_eq!(
            chat.selection.take_pending_copy(),
            Some(Action::Copy("pwd".into()))
        );
    }

    #[test]
    fn compact_chat_keeps_icons_and_wrapped_messages_aligned() {
        let mut chat = Chat::default();
        let mut terminal = Terminal::new(TestBackend::new(40, 14)).unwrap();
        chat.draft.insert("Where do I start?");
        chat.started("turn1".into());
        assert!(chat.waiting());
        terminal
            .draw(|frame| chat.draw(frame, &session_info(), None))
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(1, 13)].fg, T.accent);
        assert_eq!(buffer[(3, 13)].symbol(), "w");

        let answer = "Start by reading the main function in src/main.rs.";
        chat.update(Update::Delta {
            item_id: "answer".into(),
            text: answer.into(),
        });
        assert!(!chat.waiting());
        chat.draft.insert("Next\nquestion");
        terminal
            .draw(|frame| chat.draw(frame, &session_info(), None))
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(1, 0)].symbol(), "❯");
        assert_eq!(buffer[(1, 0)].fg, T.accent);
        assert!(buffer[(1, 0)].modifier.contains(Modifier::BOLD));
        assert_eq!(buffer[(3, 0)].fg, Color::Reset);
        assert!(!buffer[(3, 0)].modifier.contains(Modifier::BOLD));
        assert_eq!(buffer[(1, 2)].symbol(), "●");
        assert_eq!(buffer[(1, 2)].fg, T.success);
        assert_eq!(buffer[(3, 2)].fg, Color::Reset);
        assert_eq!(buffer[(1, 3)].symbol(), " ");
        assert_ne!(buffer[(3, 3)].symbol(), " ");
        assert_eq!(buffer[(1, 10)].symbol(), "❯");
        assert_eq!(buffer[(3, 11)].symbol(), "q");
        finish_reply(&mut chat, answer);
        terminal
            .draw(|frame| chat.draw(frame, &session_info(), None))
            .unwrap();
        assert_eq!(terminal.backend().buffer()[(1, 2)].symbol(), "●");
    }

    #[test]
    fn newline_shortcuts_never_run_commands_queue_or_steer() {
        for newline in [
            KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        ] {
            let mut chat = Chat::default();
            chat.draft.insert("/new");
            assert!(chat.slash_open());
            assert_eq!(
                chat.connecting_input(Event::Key(newline), Action::None),
                Action::None
            );
            assert!(!chat.slash_open());
            chat.draft.insert("第一行");
            chat.handle(key(KeyCode::Left));
            assert_eq!(chat.handle(Event::Key(newline)), Action::None);
            assert_eq!(expanded_text(&chat.draft), "/new\n第一\n行");
            assert_eq!(chat.handle(key(KeyCode::Enter)), Action::Send);
            chat.started("turn".into());
            chat.draft.insert("follow");
            assert_eq!(chat.handle(Event::Key(newline)), Action::None);
            chat.draft.insert("up");
            assert_eq!(expanded_text(&chat.draft), "follow\nup");
            assert_eq!(chat.handle(key(KeyCode::Enter)), Action::Send);
        }
    }

    #[test]
    fn vertical_motion_preserves_columns_across_short_and_wrapped_lines() {
        let mut chat = Chat::default();
        chat.draft.insert("中文ab\nx\n\n1234");
        render(&mut chat, 80, 24);
        for prefix in ["中文ab\nx\n", "中文ab\nx", "中文"] {
            chat.handle(key(KeyCode::Up));
            assert_eq!(chat.draft.cursor, prefix.len());
        }
        chat.handle(key(KeyCode::Down));
        chat.handle(key(KeyCode::Home));
        assert_eq!(chat.draft.cursor, "中文ab\n".len());
        chat.handle(key(KeyCode::End));
        assert_eq!(chat.draft.cursor, "中文ab\nx".len());
        chat.handle(key(KeyCode::Up));
        assert_eq!(chat.draft.cursor, 0);

        chat.draft = Draft::default();
        chat.draft.insert("中abcd🐢");
        render(&mut chat, 10, 12); // Six editor columns.
        chat.handle(key(KeyCode::Up));
        assert_eq!(chat.draft.cursor, "中".len());
        chat.handle(key(KeyCode::Down));
        assert_eq!(chat.draft.cursor, chat.draft.text.len());
    }

    #[test]
    fn a_newline_after_a_full_row_only_breaks_once() {
        let mut chat = Chat::default();
        chat.draft.insert("中文\nnext\n");
        let (draft, cursor) = chat.draft.layout(4, 5);
        assert_eq!(draft.height(), 3);
        assert_eq!(cursor, Position::new(0, 2));
        chat.handle(key(KeyCode::Left));
        let (_, cursor) = chat.draft.layout(4, 5);
        assert_eq!(cursor, Position::new(3, 1));
    }

    #[test]
    fn vertical_motion_skips_the_interior_of_paste_labels() {
        let mut chat = Chat::default();
        let text = "long\n".repeat(12);
        chat.draft.paste(text.clone());
        chat.draft.insert("\nabc");
        render(&mut chat, 80, 24);
        chat.handle(key(KeyCode::Up));
        chat.handle(key(KeyCode::Char('!')));
        assert_eq!(expanded_text(&chat.draft), format!("!{text}\nabc"));
    }

    #[test]
    fn long_drafts_grow_then_scroll_with_the_cursor() {
        let mut chat = Chat::default();
        chat.draft.insert("one\ntwo\nthree\nfour\nfive\nsix");
        let screen = render(&mut chat, 60, 16);
        assert_eq!(screen[9].trim(), "❯ two");
        assert_eq!(screen[13].trim(), "six");
        for _ in 0..5 {
            chat.handle(key(KeyCode::Up));
        }
        let screen = render(&mut chat, 60, 16);
        assert_eq!(screen[9].trim(), "❯ one");
        assert_eq!(screen[13].trim(), "five");
        assert_eq!(chat.draft.cursor, 3);
    }

    #[test]
    fn ctrl_k_deletes_one_logical_line_and_keeps_other_pastes() {
        let mut chat = Chat::default();
        chat.draft.insert("前\n");
        chat.draft.paste_image(vec![1]);
        chat.draft.insert(&"很长的一行".repeat(10));
        let middle = chat.draft.cursor;
        chat.draft.paste("discard\n".repeat(20));
        chat.draft.insert("\n");
        chat.draft.paste_image(vec![2]);
        chat.draft.insert("\n");
        chat.draft.cursor = middle;
        render(&mut chat, 40, 16);
        let delete = Event::Key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert_eq!(chat.handle(delete.clone()), Action::None);
        assert_eq!(chat.draft.text, "前\n[Image]\n");
        assert_eq!(chat.draft.cursor, "前\n".len());
        assert!(matches!(
            chat.draft.expanded().as_slice(),
            [Input::Text(before), Input::Image([2]), Input::Text(after)]
                if before == "前\n" && after == "\n"
        ));
        chat.handle(key(KeyCode::End));
        chat.handle(key(KeyCode::Right));
        chat.handle(delete.clone());
        assert_eq!(chat.draft.text, "前\n[Image]");
        chat.handle(delete.clone());
        assert_eq!(chat.draft.text, "前");
        assert_eq!(chat.draft.cursor, "前".len());
        chat.handle(delete.clone());
        chat.handle(delete);
        assert!(chat.draft.text.is_empty());
        assert_eq!(chat.draft.cursor, 0);
    }

    #[test]
    fn terminal_shortcuts_move_by_line_character_and_word() {
        let mut chat = Chat::default();
        chat.draft.insert("前\ne\u{301} 中文/test_1\n后");
        chat.handle(key(KeyCode::Home));
        chat.handle(key(KeyCode::Left));
        let ctrl = |c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
        chat.handle(ctrl('a'));
        assert_eq!(chat.draft.cursor, "前\n".len());
        chat.handle(ctrl('f'));
        assert_eq!(chat.draft.cursor, "前\ne\u{301}".len());
        chat.handle(ctrl('b'));
        assert_eq!(chat.draft.cursor, "前\n".len());
        chat.handle(ctrl('e'));
        assert_eq!(chat.draft.cursor, "前\ne\u{301} 中文/test_1".len());
        for (modifier, left, right) in [
            (KeyModifiers::ALT, KeyCode::Char('b'), KeyCode::Char('f')),
            (KeyModifiers::ALT, KeyCode::Left, KeyCode::Right),
            (KeyModifiers::CONTROL, KeyCode::Left, KeyCode::Right),
        ] {
            for (code, prefix) in [
                (left, "前\ne\u{301} 中文/"),
                (left, "前\ne\u{301} "),
                (left, "前\n"),
                (right, "前\ne\u{301}"),
                (right, "前\ne\u{301} 中文"),
                (right, "前\ne\u{301} 中文/test_1"),
            ] {
                chat.handle(Event::Key(KeyEvent::new(code, modifier)));
                assert_eq!(chat.draft.cursor, prefix.len());
            }
        }
    }

    #[test]
    fn word_motion_treats_paste_labels_as_whole_words() {
        let mut chat = Chat::default();
        chat.draft.insert("one ");
        chat.draft.paste("long\n".repeat(12));
        chat.draft.paste_image(vec![1]);
        chat.draft.insert(" two");
        let label_end = "one [Pasted 12 lines]".len();
        let image_end = label_end + "[Image]".len();
        for i in [image_end + 1, label_end, 4, 0, 0] {
            chat.handle(Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT)));
            assert_eq!(chat.draft.cursor, i);
        }
        let end = chat.draft.text.len();
        for i in [3, label_end, image_end, end, end] {
            chat.handle(Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT)));
            assert_eq!(chat.draft.cursor, i);
        }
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
    fn steering_keeps_the_timer_and_open_streams_on_the_same_turn() {
        let mut chat = Chat::default();
        chat.draft.insert("first question");
        chat.started("turn1".into());
        let start = chat.busy_since;
        for (item, text) in [("progress", "checking"), ("answer", "a"), ("answer", "b")] {
            chat.update(Update::Delta {
                item_id: item.into(),
                text: text.into(),
            });
        }
        let screen = render(&mut chat, 80, 18);
        assert_eq!(screen[2].trim(), "● checking");
        assert_eq!(screen[4].trim(), "● ab");
        chat.draft.insert("follow-up");
        assert!(render(&mut chat, 80, 18)[17].contains("Enter steer"));
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::Send);
        assert_eq!(chat.draft.text, "follow-up");
        chat.sent();
        assert!(chat.draft.text.is_empty());
        assert_eq!(chat.busy_since, start);
        assert_eq!(chat.turn_id.as_deref(), Some("turn1"));
        assert!(chat.messages.streaming());
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::None);
        chat.update(Update::AgentMessage {
            item_id: Some("progress".into()),
            text: "checked".into(),
        });
        chat.update(Update::AgentMessage {
            item_id: Some("answer".into()),
            text: "abc".into(),
        });
        chat.draft.insert("next question");
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::Send);
        chat.error(anyhow::anyhow!("unsupported input"));
        chat.update(Update::Finished(Ok("abc".into())));
        let screen = render(&mut chat, 80, 18);
        assert_eq!(screen[0].trim(), "❯ first question");
        assert_eq!(screen[2].trim(), "● checked");
        assert_eq!(screen[4].trim(), "● abc");
        assert_eq!(screen[6].trim(), "❯ follow-up");
        assert_eq!(screen[8].trim(), "! unsupported input");
        assert_eq!(screen.join("\n").matches('●').count(), 2);
        assert_eq!(chat.draft.text, "next question");
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::Send);
    }

    #[test]
    fn steering_skips_local_commands_blank_input_and_stopping_turns() {
        let mut chat = Chat::default();
        chat.started("turn".into());
        for text in [
            "  ",
            " /new ",
            "/model",
            "/effort",
            "/permissions",
            "/resume",
        ] {
            chat.draft.insert(text);
            assert_eq!(chat.handle(key(KeyCode::Enter)), Action::None);
            assert_eq!(chat.draft.text, text);
            assert!(!render(&mut chat, 80, 12)[11].contains("Enter steer"));
            chat.draft = Draft::default();
        }
        chat.draft.insert("/tmp/file");
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::Send);
        chat.sent();
        chat.draft.paste_image(vec![1]);
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::Send);
        chat.update(Update::Status(STOPPING.into()));
        chat.update(Update::Status("retrying".into()));
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::None);
        assert!(!render(&mut chat, 80, 12)[11].contains("Enter steer"));
        chat.update(Update::Finished(Err(anyhow::anyhow!("interrupted"))));
        assert!(matches!(
            chat.draft.expanded().as_slice(),
            [Input::Image([1])]
        ));
        assert_eq!(chat.handle(key(KeyCode::Enter)), Action::Send);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn one_enter_starts_a_new_turn_only_when_steering_loses_the_race() {
        use crate::session::tests::{connect, requests};

        for order in ["finish; reject", "reject; finish"] {
            let dir = tempfile::tempdir().unwrap();
            let script = r#"
finish() {
    echo '{"method":"item/completed","params":{"threadId":"a","turnId":"old","item":{"type":"agentMessage","id":"msg","text":"old reply"}}}'
    echo '{"method":"turn/completed","params":{"threadId":"a","turn":{"id":"old","status":"completed"}}}'
}
reject() {
    echo '{"id":4,"error":{"code":-32600,"message":"no active turn to steer"}}'
}
receive
echo '{"id":3,"result":{"turn":{"id":"old"}}}'
receive
ORDER
receive
echo '{"id":5,"result":{"turn":{"id":"new"}}}'
receive
echo '{"id":6,"error":{"code":-32600,"message":"turn id mismatch"}}'
"#.replace("ORDER", order);
            let mut session = connect(&dir, &script).await;
            let mut chat = Chat::default();
            chat.draft.insert("first");
            chat.send(&mut session).await.unwrap();
            chat.draft.insert("follow-up");
            chat.draft.paste_image(vec![1]);
            assert_eq!(chat.handle(key(KeyCode::Enter)), Action::Send);
            chat.send(&mut session).await.unwrap();
            assert_eq!(chat.turn_id.as_deref(), Some("new"));
            assert!(chat.draft.expanded().is_empty());
            let screen = render(&mut chat, 80, 18);
            assert_eq!(screen[2].trim(), "● old reply");
            assert_eq!(screen[4].trim(), "❯ follow-up[Image]");
            assert!(!screen.join("\n").contains('!'));

            chat.draft.insert("keep me");
            let error = chat.send(&mut session).await.unwrap_err();
            assert!(error.to_string().contains("turn id mismatch"));
            assert_eq!(chat.draft.text, "keep me");
            assert_eq!(chat.turn_id.as_deref(), Some("new"));
            session.shutdown().await.unwrap();
            let sent = requests(&dir);
            assert_eq!(sent.len(), 7);
            assert_eq!(sent[4]["method"], "turn/steer");
            assert_eq!(sent[4]["params"]["expectedTurnId"], "old");
            assert_eq!(sent[5]["method"], "turn/start");
            assert_eq!(sent[5]["params"]["input"], sent[4]["params"]["input"]);
            assert!(sent[5]["params"].get("expectedTurnId").is_none());
            assert_eq!(sent[6]["params"]["expectedTurnId"], "new");
        }
    }

    #[test]
    fn escape_cancels_active_turn_and_exits_idle_chat() {
        let mut chat = Chat::default();
        chat.draft.insert("question");
        chat.started("turn1".into());
        assert_eq!(chat.handle(key(KeyCode::Esc)), Action::Cancel);
        chat.update(Update::Finished(Err(anyhow::anyhow!("aborted"))));
        assert_eq!(render(&mut chat, 80, 12)[2].trim(), "! aborted");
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
            .draw(|frame| chat.draw(frame, &session_info(), None))
            .unwrap();
        assert!(chat.bottom > 0);
        assert_eq!(chat.scroll, chat.bottom);
        chat.handle(key(KeyCode::PageUp));
        let offset = chat.scroll;
        assert!(offset < chat.bottom);
        finish_reply(&mut chat, &"word ".repeat(140));
        terminal
            .draw(|frame| chat.draw(frame, &session_info(), None))
            .unwrap();
        assert_eq!(chat.scroll, offset);
        chat.handle(key(KeyCode::PageDown));
        chat.handle(key(KeyCode::PageDown));
        assert_eq!(chat.scroll, chat.bottom);
    }

    #[test]
    fn wheel_scrolls_history_without_moving_the_editor_or_footer() {
        let mut chat = Chat::default();
        chat.messages.push(
            Role::Agent,
            (0..60).map(|i| format!("line {i}\n")).collect(),
        );
        chat.draft.insert("keep typing");
        let before = render(&mut chat, 144, 33);
        assert!(before[27].contains("line 59"));
        assert!(before[28].trim().is_empty());
        assert!(before[30].contains("❯ keep typing"));
        chat.handle(mouse(MouseEventKind::ScrollUp, 42, 12));
        let after = render(&mut chat, 144, 33);
        assert_eq!(chat.scroll, chat.bottom - 1);
        assert_ne!(before[0], after[0]);
        assert_eq!(before[29..], after[29..]);
        chat.handle(mouse(MouseEventKind::ScrollDown, 42, 12));
        chat.handle(mouse(MouseEventKind::ScrollDown, 42, 12));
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
            root: Some("/work".into()),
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
                finish_reply(&mut chat, text);
            }
            terminal
                .draw(|f| chat.draw(f, &session_info(), None))
                .unwrap();
            let b = terminal.backend().buffer();
            assert_eq!(b[(3, 0)].symbol(), "#");
            assert_eq!(b[(3, 2)].symbol(), "T");
            assert!(b[(3, 2)].modifier.contains(Modifier::BOLD));
            assert_eq!(b[(8, 2)].fg, T.accent);
        }
    }

    #[test]
    fn compact_list_leaves_sixteen_chat_rows_and_dims_only_the_inactive_draft() {
        let mut chat = chat_with_diff();
        chat.draft.insert("draft");
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|f| chat.draw(f, &session_info(), None))
            .unwrap();
        assert_eq!(chat.diff_area.height, 2);
        assert_eq!(chat.page + 1, 16);
        let b = terminal.backend().buffer();
        assert_eq!(b[(1, 21)].fg, T.accent);
        assert_eq!(b[(3, 21)].fg, Color::Reset);
        chat.handle(key(KeyCode::Tab));
        terminal
            .draw(|f| chat.draw(f, &session_info(), None))
            .unwrap();
        let b = terminal.backend().buffer();
        assert_eq!(b[(1, 1)].fg, T.accent);
        assert_eq!(b[(1, 21)].symbol(), "❯");
        assert_eq!(b[(1, 21)].fg, T.muted);
        assert_eq!(b[(3, 21)].fg, T.muted);
        assert!(!b[(3, 21)].modifier.contains(Modifier::DIM));
        assert_eq!(b[(3, 21)].bg, Color::Reset);
        assert!((20..=22).all(|y| b[(0, y)].symbol() == " "));
        assert_eq!(chat.draft.text, "draft");
    }

    #[test]
    fn stacked_diff_grows_on_focus_without_moving_the_draft() {
        let mut chat = chat_with_diff();
        chat.messages
            .push(Role::Agent, "history\n".repeat(30) + "latest reply");
        chat.draft.insert("first\nsecond\nthird");
        let before = render(&mut chat, 120, 32);
        assert_eq!(chat.diff_area, Rect::new(1, 0, 118, 2));
        assert!(before[0].contains("Git diff · 1 file") && before[0].contains("Tab files"));
        assert_eq!(before[2].trim(), "─".repeat(118));
        assert!(before[24].contains("latest reply"));
        assert!(before[27].contains("❯ first") && before[29].contains("third"));

        chat.handle(key(KeyCode::Tab));
        let focused = render(&mut chat, 120, 32);
        assert_eq!(chat.diff_area, Rect::new(1, 0, 118, 3));
        assert!(focused[2].contains("Enter view"));
        assert_eq!(focused[27].trim(), "❯ first");
        assert_eq!(focused[28].trim(), "second");
        assert_eq!(focused[29].trim(), "third");
        chat.handle(key(KeyCode::Right));
        let expanded = render(&mut chat, 120, 32);
        assert_eq!(chat.diff_area.height, 20);
        assert_eq!(expanded[24..31], focused[24..31]);
        chat.handle(key(KeyCode::Tab));
        let inline = render(&mut chat, 120, 32);
        assert_eq!(chat.diff_area.height, 15);
        assert_eq!(inline[24..31], before[24..31]);
        chat.handle(key(KeyCode::Tab));
        chat.handle(key(KeyCode::Left));
        chat.handle(key(KeyCode::Tab));
        assert_eq!(render(&mut chat, 120, 32), before);
    }

    #[test]
    fn resizing_switches_between_stacked_wide_and_single_pane_views() {
        let mut chat = chat_with_diff();
        chat.messages.push(Role::Agent, "reply".into());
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
            assert_eq!(chat.diff_area, Rect::new(1, 0, w - 2, h - 4));
            assert!(diff[0].contains("Git diff"));
            assert_eq!(diff[h as usize - 3].trim(), "❯ draft");
            chat.handle(key(KeyCode::Esc));
            assert_eq!(render(&mut chat, w, h), small);
        }
    }

    #[test]
    fn diff_focus_keeps_an_empty_editor_visible_and_restores_the_chat_cursor() {
        for (width, height) in [(220, 48), (80, 24), (38, 12), (80, 7)] {
            let mut chat = chat_with_diff();
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let y = height - 3;
            for code in [KeyCode::Tab, KeyCode::Enter, KeyCode::Tab] {
                chat.handle(key(code));
                terminal
                    .draw(|f| chat.draw(f, &session_info(), None))
                    .unwrap();
                let b = terminal.backend().buffer();
                assert_eq!(b[(1, y)].symbol(), "❯");
                for x in 1..width - 1 {
                    assert_eq!(b[(x, y)].bg, Color::Reset);
                    for row in [y - 1, y + 1] {
                        assert_eq!(b[(x, row)].symbol(), "─");
                        assert_eq!(b[(x, row)].fg, T.rule);
                        assert_eq!(b[(x, row)].bg, Color::Reset);
                    }
                }
                assert!(chat.diff_area.bottom() < y);
            }
            assert!(!chat.diff.focused);
            terminal.backend_mut().assert_cursor_position((3, y));
        }
    }

    #[test]
    fn ime_commits_keep_the_cursor_between_the_input_rules() {
        let mut chat = Chat::default();
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal
            .draw(|f| chat.draw(f, &session_info(), None))
            .unwrap();
        for (event, x) in [
            (key(KeyCode::Char('中')), 5),
            (key(KeyCode::Char('文')), 7),
            (Event::Paste("输入".into()), 11),
        ] {
            chat.handle(event);
            terminal
                .draw(|f| chat.draw(f, &session_info(), None))
                .unwrap();
            terminal.backend_mut().assert_cursor_position((x, 9));
            let buffer = terminal.backend().buffer();
            assert!((1..79).all(|col| buffer[(col, 9)].bg == Color::Reset));
            assert_eq!(buffer[(x, 8)].symbol(), "─");
            assert_eq!(buffer[(x, 10)].symbol(), "─");
        }
        assert_eq!(chat.draft.text, "中文输入");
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
            terminal
                .draw(|f| chat.draw(f, &session_info(), None))
                .unwrap();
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
            terminal
                .draw(|f| chat.draw(f, &session_info(), None))
                .unwrap();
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
        chat.messages.push(Role::Agent, "history\n".repeat(50));
        for (w, h, x, y) in [(120, 18, 80, 6), (80, 24, 12, 5), (180, 24, 100, 6)] {
            let before = render(&mut chat, w, h);
            assert!(
                before[h as usize - 1]
                    .trim_end()
                    .ends_with("(openai) gpt-5.5")
            );
            let offset = chat.scroll;
            chat.handle(mouse(MouseEventKind::ScrollDown, x, y));
            let after = render(&mut chat, w, h);
            assert_ne!(before[y as usize], after[y as usize]);
            assert_eq!(chat.scroll, offset);
            assert!(!chat.diff.focused);
            chat.handle(key(KeyCode::Tab));
            render(&mut chat, w, h);
            let focused_offset = chat.scroll;
            chat.handle(mouse(MouseEventKind::ScrollUp, 12, h - 5));
            assert_eq!(chat.scroll, focused_offset - 1);
            assert!(chat.diff.focused);
            chat.handle(key(KeyCode::Esc));
        }
    }

    fn render(chat: &mut Chat, w: u16, h: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| chat.draw(frame, &session_info(), None))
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

    #[test]
    fn footer_keeps_diff_errors_when_space_allows() {
        let mut chat = Chat::default();
        chat.diff
            .update(Err(anyhow::anyhow!("cannot read repository")));
        assert!(
            render(&mut chat, 120, 12)[11]
                .trim_end()
                .ends_with("Diff unavailable · cannot read repository")
        );
        assert!(
            render(&mut chat, 64, 12)[11]
                .trim_end()
                .ends_with("Diff unavailable")
        );
        assert!(
            render(&mut chat, 40, 12)[11]
                .trim_end()
                .ends_with("gpt-5.5")
        );
    }

    #[tokio::test]
    async fn outside_git_the_footer_and_tab_leave_chat_alone() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("example"), "data").unwrap();
        let mut stream = std::pin::pin!(crate::diff::watch(dir.path().to_owned()));
        let mut chat = Chat::default();
        let before = render(&mut chat, 120, 24);
        refresh(&mut chat, &mut stream).await;
        assert_eq!(chat.handle(key(KeyCode::Tab)), Action::None);
        assert_eq!(render(&mut chat, 120, 24), before);
        assert!(!chat.diff.focused && chat.diff_area.is_empty());
        crate::diff::tests::init_repo(dir.path());
        refresh(&mut chat, &mut stream).await;
        assert_eq!(render(&mut chat, 120, 24), before);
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
        for (w, h) in [(202, 18), (80, 24), (50, 18), (28, 12)] {
            let screen = render(&mut chat, w, h);
            let status = screen[h as usize - 1].trim();
            assert!(status.starts_with("○ idle · "));
            if w >= 80 {
                assert!(status.ends_with("Shift+Tab permissions · (openai) gpt-5.5"));
                assert!(!status.contains("Ctrl+V") && !status.contains("Ctrl+P"));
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
        assert!(screen[23].trim_end().ends_with("(openai) gpt-5.5"));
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
