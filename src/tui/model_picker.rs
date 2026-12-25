use anyhow::{Result, ensure};
use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListState, Padding},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::{Action, SessionInfo, plain_text};
use crate::session::Model;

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
            .position(|m| m.name == info.model)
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

    pub fn selection(&self) -> Action {
        let model = &self.models[self.selected];
        let effort = self.effort_index().map(|i| model.efforts[i].name.clone());
        Action::ApplyModel(model.name.clone(), effort)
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
        let width = area.width.min(100);
        let height = (self.models.len() + 6).min(area.height as usize) as u16;
        let panel = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        );
        let title = if width >= 30 {
            " Model and reasoning effort "
        } else {
            " Model / effort "
        };
        let mut block = Block::bordered()
            .title(title.bold())
            .border_style(Style::new().dark_gray())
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
        let rows = self.models.iter().map(|model| {
            let mut line = Line::from(plain_text(&model.name));
            if model.name == info.model {
                line.push_span(" ✓".green());
            }
            if name_width + 18 < list.width as usize {
                line.push_span(" ".repeat(name_width + 4 - line.width()));
                line.push_span(detail(
                    &model.description,
                    list.width as usize - name_width - 6,
                ));
            }
            line
        });
        let models = List::new(rows)
            .highlight_symbol("❯ ")
            .highlight_style(Style::new().cyan().bold());
        let mut state = ListState::default().with_selected(Some(self.selected));
        frame.render_stateful_widget(models, list, &mut state);
        frame.render_widget(Block::new().borders(Borders::TOP).dark_gray(), divider);

        let model = &self.models[self.selected];
        let mut line = Line::from("Effort  ".bold());
        if let Some(index) = self.effort_index() {
            for (i, level) in model.efforts.iter().enumerate() {
                if i == index {
                    line.push_span(plain_text(&level.name).cyan().bold().reversed());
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
                    plain_text(&level.name).cyan().bold(),
                    " ›".into(),
                ]);
            }
            frame.render_widget(
                detail(&level.description, description.width as usize),
                description,
            );
        } else {
            line.push_span("Not configurable".dark_gray());
        }
        frame.render_widget(line, effort);
        let help = if hints.width >= 48 {
            "↑↓ model   ←→ effort   Enter apply   Esc cancel"
        } else {
            "↑↓  ←→  Enter  Esc"
        };
        frame.render_widget(help, hints);
    }
}

fn detail(text: &str, width: usize) -> Span<'_> {
    let text = plain_text(text).dark_gray();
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
    prefix.dark_gray()
}
