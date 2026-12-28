use std::time::{SystemTime, UNIX_EPOCH};

use crossterm::event::KeyCode;
use futures_util::future::LocalBoxFuture;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Style, Stylize},
    text::Line,
    widgets::{Block, BorderType, Clear, List, ListState, Padding},
};

use super::{Action, T, picker::centered, plain_text, theme};
use crate::session::{SavedChat, Session};

pub(super) struct ResumePicker {
    pub loading: Option<LocalBoxFuture<'static, anyhow::Result<Vec<SavedChat>>>>,
    pub chats: Vec<SavedChat>,
    selected: usize,
}

impl ResumePicker {
    pub fn new(cwd: std::path::PathBuf, session: Option<&Session>) -> Self {
        let current = session.map(|s| s.thread_id().to_owned());
        Self {
            loading: Some(Box::pin(SavedChat::list(cwd, current))),
            chats: Vec::new(),
            selected: 0,
        }
    }

    pub fn handle(&mut self, code: KeyCode) -> Option<Action> {
        let count = self.chats.len();
        self.selected = match code {
            KeyCode::Esc => return Some(Action::None),
            _ if count == 0 => return None,
            KeyCode::Enter => {
                return Some(Action::Resume(Box::new(self.chats[self.selected].clone())));
            }
            KeyCode::Up => (self.selected + count - 1) % count,
            KeyCode::Down => (self.selected + 1) % count,
            KeyCode::PageUp => self.selected.saturating_sub(10),
            KeyCode::PageDown => (self.selected + 10).min(count - 1),
            KeyCode::Home => 0,
            KeyCode::End => count - 1,
            _ => return None,
        };
        None
    }

    pub fn draw(&self, frame: &mut Frame, area: Rect) {
        let count = self.chats.len();
        let panel = centered(area, 100, count.clamp(1, 15) as u16 + 5);
        let mut block = Block::bordered()
            .border_type(BorderType::Rounded)
            .title(" Resume chat ".fg(T.accent).bold())
            .style(T.panel(T.surface))
            .border_style(Style::new().fg(T.rule))
            .padding(Padding::horizontal(1));
        if count > 0 && panel.width >= 32 {
            block = block
                .title(Line::from(format!(" {}/{} ", self.selected + 1, count)).right_aligned());
        }
        let inner = block.inner(panel);
        frame.render_widget(Clear, panel);
        frame.render_widget(block, panel);
        let [list, detail, hints] = Layout::vertical([
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(inner);
        let Some(selected) = self.chats.get(self.selected) else {
            let message = if self.loading.is_some() {
                "Loading chats…"
            } else {
                "No other saved chats in this directory."
            };
            frame.render_widget(message.fg(T.muted), list);
            frame.render_widget(theme::keys("Esc close"), hints);
            return;
        };

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let rows = self.chats.iter().map(|chat| {
            let title = chat
                .name
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| (!chat.preview.trim().is_empty()).then_some(chat.preview.as_str()))
                .unwrap_or(&chat.id);
            let mut line = Line::default();
            if list.width >= 32 {
                let age = chat
                    .updated_at
                    .map(|t| relative_time(now.saturating_sub(t)))
                    .unwrap_or_default();
                line.push_span(format!("{age:<11}").fg(T.muted));
            }
            line.push_span(plain_text(title));
            line
        });
        let rows = List::new(rows)
            .highlight_symbol("❯ ")
            .highlight_style(Style::new().bg(T.wash).bold());
        let mut state = ListState::default().with_selected(Some(self.selected));
        frame.render_stateful_widget(rows, list, &mut state);
        let mut line = Line::default();
        for label in [&selected.model_provider, &selected.model]
            .into_iter()
            .flatten()
        {
            line.push_span(plain_text(label));
            line.push_span(" · ");
        }
        line.push_span(plain_text(&selected.id));
        frame.render_widget(line.fg(T.muted), detail);
        let hint = if hints.width >= 38 {
            "↑↓ select   Enter resume   Esc cancel"
        } else {
            "↑↓  Enter  Esc"
        };
        frame.render_widget(theme::keys(hint), hints);
    }
}

fn relative_time(seconds: u64) -> String {
    match seconds {
        0..60 => "just now".into(),
        60..3600 => format!("{}m ago", seconds / 60),
        3600..86400 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86400),
    }
}
