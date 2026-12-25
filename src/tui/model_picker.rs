use anyhow::{Result, ensure};
use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Style, Stylize},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, List, ListState, Padding},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::theme::{self, THEME as T};
use super::{Action, SessionInfo, plain_text};
use crate::session::{Model, Selection};

pub(super) struct ModelPicker {
    models: Vec<Model>,
    selected: usize,
    preferred: Option<String>,
}

impl ModelPicker {
    pub fn new(models: Vec<Model>, info: &SessionInfo) -> Result<Self> {
        ensure!(!models.is_empty(), "Codex returned no available models.");
        let selected = models
            .iter()
            .position(|m| m.name == info.model && m.provider == info.provider)
            .unwrap_or(0);
        Ok(Self {
            models,
            selected,
            preferred: info.effort.clone(),
        })
    }

    // Browsing past a model without the preferred level must not lose that preference.
    fn effort_index(&self) -> Option<usize> {
        let model = &self.models[self.selected];
        let find = |level: &str| model.efforts.iter().position(|e| e.name == level);
        self.preferred
            .as_deref()
            .and_then(find)
            .or_else(|| model.default_effort.as_deref().and_then(find))
            .or_else(|| (!model.efforts.is_empty()).then_some(0))
    }

    pub fn handle(&mut self, code: KeyCode) -> Option<Action> {
        match code {
            KeyCode::Esc => return Some(Action::None),
            KeyCode::Enter => {}
            _ => {
                self.navigate(code);
                return None;
            }
        }
        let model = &self.models[self.selected];
        let effort = self.effort_index().map(|i| model.efforts[i].name.clone());
        Some(Action::ApplyModel(Selection {
            provider: model.provider.clone(),
            model: model.name.clone(),
            effort,
        }))
    }

    pub fn navigate(&mut self, code: KeyCode) {
        let count = self.models.len();
        match code {
            KeyCode::Up => self.selected = (self.selected + count - 1) % count,
            KeyCode::Down => self.selected = (self.selected + 1) % count,
            KeyCode::Home => self.selected = 0,
            KeyCode::End => self.selected = count - 1,
            KeyCode::Left | KeyCode::Right => {
                let Some(index) = self.effort_index() else {
                    return;
                };
                let levels = &self.models[self.selected].efforts;
                let step = if code == KeyCode::Left {
                    levels.len() - 1
                } else {
                    1
                };
                self.preferred = Some(levels[(index + step) % levels.len()].name.clone());
            }
            _ => {}
        }
    }

    pub fn draw(&self, frame: &mut Frame, area: Rect, info: &SessionInfo) {
        let centered = |width: u16, height: u16| {
            let width = area.width.min(width);
            let height = area.height.min(height);
            Rect::new(
                area.x + (area.width - width) / 2,
                area.y + (area.height - height) / 2,
                width,
                height,
            )
        };
        let panel = centered(100, (self.models.len() + 6).min(u16::MAX as usize) as u16);
        let (width, height) = (panel.width, panel.height);
        let title = if width >= 30 {
            " Model and reasoning effort "
        } else {
            " Model / effort "
        };
        let mut block = Block::bordered()
            .border_type(BorderType::Rounded)
            .title(title.fg(T.accent).bold())
            .style(Style::new().bg(T.surface))
            .border_style(Style::new().fg(T.rule))
            .padding(Padding::horizontal(1));
        if width >= 44 && self.models.len() + 6 > height as usize {
            let position = format!(" {}/{} ", self.selected + 1, self.models.len());
            block = block.title(Line::from(position).right_aligned());
        }
        let inner = block.inner(panel);
        frame.render_widget(Clear, panel);
        frame.render_widget(block, panel);
        let [list, divider, effort, description, hints] = Layout::vertical([
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(u16::from(height >= 7)),
            Constraint::Length(1),
        ])
        .areas(inner);

        let name_width = self
            .models
            .iter()
            .map(|m| plain_text(&m.name).width())
            .max()
            .unwrap();
        let provider_width = self
            .models
            .iter()
            .filter_map(|model| model.provider.as_deref())
            .map(|name| plain_text(name).width())
            .max()
            .unwrap_or_default();
        let rows = self.models.iter().enumerate().map(|(index, model)| {
            let name = plain_text(&model.name);
            let mut line = Line::from(if index == self.selected {
                name.fg(T.accent).bold()
            } else {
                name
            });
            if model.name == info.model && model.provider == info.provider {
                line.push_span(" ✓".fg(T.success));
            }
            let space = (name_width + 4).saturating_sub(line.width());
            line.push_span(" ".repeat(space));
            if provider_width > 0 {
                let label = plain_text(model.provider.as_deref().unwrap_or_default()).fg(T.muted);
                let gap = provider_width - label.width() + 2;
                line.push_span(label);
                line.push_span(" ".repeat(gap));
            }
            let remaining = (list.width as usize).saturating_sub(line.width() + 2);
            if remaining >= 12 {
                line.push_span(detail(&model.description, remaining));
            }
            line
        });
        let models = List::new(rows)
            .highlight_symbol("❯ ")
            .highlight_style(Style::new().bg(T.selection));
        let mut state = ListState::default().with_selected(Some(self.selected));
        frame.render_stateful_widget(models, list, &mut state);
        frame.render_widget(Block::new().borders(Borders::TOP).fg(T.rule), divider);

        let model = &self.models[self.selected];
        let mut line = Line::from("Effort  ".bold());
        if let Some(index) = self.effort_index() {
            for (i, level) in model.efforts.iter().enumerate() {
                if i == index {
                    line.push_span(
                        format!("[{}]", plain_text(&level.name).content)
                            .fg(T.accent)
                            .bg(T.selection)
                            .bold(),
                    );
                } else {
                    line.push_span(plain_text(&level.name));
                }
                line.push_span("  ");
            }
            let level = &model.efforts[index];
            if line.width() > effort.width as usize {
                let label = if effort.width as usize >= 12 + plain_text(&level.name).width() {
                    "Effort  ‹ "
                } else {
                    "‹ "
                };
                line = Line::from(vec![
                    label.into(),
                    plain_text(&level.name).fg(T.accent).bold(),
                    " ›".into(),
                ]);
            }
            frame.render_widget(
                detail(&level.description, description.width as usize),
                description,
            );
        } else {
            line.push_span("Not configurable".fg(T.muted));
        }
        frame.render_widget(line, effort);
        let help = if hints.width >= 48 {
            "↑↓ model   ←→ effort   Enter apply   Esc cancel"
        } else {
            "↑↓  ←→  Enter  Esc"
        };
        frame.render_widget(theme::keys(help), hints);
    }
}

fn detail(text: &str, width: usize) -> Span<'_> {
    let text = plain_text(text).fg(T.muted);
    if text.width() <= width {
        return text;
    }
    let mut remaining = width.saturating_sub(1);
    let mut prefix = String::new();
    for grapheme in text.content.graphemes(true) {
        let Some(left) = remaining.checked_sub(grapheme.width()) else {
            break;
        };
        prefix.push_str(grapheme);
        remaining = left;
    }
    prefix.push('…');
    prefix.fg(T.muted)
}
