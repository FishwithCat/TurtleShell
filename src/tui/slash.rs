use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Style, Stylize},
    text::Line,
    widgets::{Clear, List, ListState},
};

use super::{Action, Chat, T, theme};

struct Command {
    name: &'static str,
    description: &'static str,
    action: Action,
}

const COMMANDS: [Command; 5] = [
    Command {
        name: "/model",
        description: "Choose a model",
        action: Action::ChooseModel,
    },
    Command {
        name: "/effort",
        description: "Set reasoning effort",
        action: Action::ChooseModel,
    },
    Command {
        name: "/permissions",
        description: "Choose an access level",
        action: Action::ChoosePermissions,
    },
    Command {
        name: "/resume",
        description: "Resume a saved chat",
        action: Action::ChooseChat,
    },
    Command {
        name: "/new",
        description: "Start a new chat",
        action: Action::New,
    },
];

#[derive(Default)]
pub(super) struct Menu {
    selected: usize,
    dismissed: bool,
}

impl Chat {
    pub(super) fn slash_open(&self) -> bool {
        !self.candidates().is_empty()
    }

    fn candidates(&self) -> Vec<Command> {
        let query = &self.draft.text;
        if self.slash.dismissed
            || self.turn_id.is_some()
            || self.diff.focused
            || self.picker.is_some()
            || !self.prompts.is_empty()
            || self.draft.cursor != query.len()
            || !query.starts_with('/')
        {
            return Vec::new();
        }
        COMMANDS
            .into_iter()
            .filter(|c| c.name.starts_with(query))
            .collect()
    }

    pub(super) fn slash_key(&mut self, code: KeyCode) -> Option<Action> {
        let mut commands = self.candidates();
        if commands.is_empty() {
            return None;
        }
        let count = commands.len();
        let index = self.slash.selected % count;
        match code {
            KeyCode::Up | KeyCode::BackTab => self.slash.selected = (index + count - 1) % count,
            KeyCode::Down => self.slash.selected = (index + 1) % count,
            KeyCode::Esc => self.slash.dismissed = true,
            KeyCode::Tab => {
                self.draft
                    .insert(&commands[index].name[self.draft.text.len()..]);
                self.slash.dismissed = true;
            }
            KeyCode::Enter => {
                self.draft = Default::default();
                self.slash = Menu::default();
                return Some(commands.swap_remove(index).action);
            }
            _ => return None,
        }
        Some(Action::None)
    }

    pub(super) fn local_command(&self) -> Option<Action> {
        let text = self.draft.text.trim();
        COMMANDS
            .into_iter()
            .find(|c| c.name == text)
            .map(|c| c.action)
    }

    pub(super) fn submit(&mut self) -> Action {
        if let Some(action) = self.local_command() {
            self.draft = Default::default();
            self.slash = Menu::default();
            action
        } else {
            Action::Send
        }
    }

    pub(super) fn draw_slash(&self, frame: &mut Frame, area: Rect) {
        let commands = self.candidates();
        if commands.is_empty() {
            return;
        }
        let hint = theme::keys("  ↑↓ select   Tab complete   Enter run   Esc close");
        let show_hint =
            area.width as usize >= hint.width() && area.height as usize > commands.len();
        let height = (commands.len() as u16 + u16::from(show_hint)).min(area.height);
        let panel = Rect::new(area.x, area.bottom() - height, area.width.min(52), height);
        frame.render_widget(Clear, panel);
        let list = Rect {
            height: height - u16::from(show_hint),
            ..panel
        };
        let mut state =
            ListState::default().with_selected(Some(self.slash.selected % commands.len()));
        let rows = commands.iter().map(|c| {
            Line::from(vec![
                format!("{:14}", c.name).fg(T.accent).bold(),
                c.description.fg(T.muted),
            ])
        });
        frame.render_stateful_widget(
            List::new(rows)
                .style(T.panel(T.surface))
                .highlight_symbol("❯ ")
                .highlight_style(Style::new().bg(T.wash)),
            list,
            &mut state,
        );
        if show_hint {
            frame.render_widget(
                hint.style(T.panel(T.surface)),
                Rect::new(panel.x, list.bottom(), panel.width, 1),
            );
        }
    }
}
