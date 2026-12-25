use clap::ValueEnum;
use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Style, Stylize},
    text::Line,
    widgets::{Block, BorderType, Clear, List, ListState, Padding},
};

use super::{Action, ModelPicker, Permissions, SessionInfo, T, theme};

pub(super) enum Picker {
    Model(ModelPicker),
    Permissions(Permissions),
}

impl Picker {
    pub fn handle(&mut self, code: KeyCode) -> Option<Action> {
        match self {
            Self::Model(model) => model.handle(code),
            Self::Permissions(mode) => {
                let modes = Permissions::value_variants();
                let index = modes.iter().position(|m| m == mode).unwrap();
                let count = modes.len();
                *mode = match code {
                    KeyCode::Esc => return Some(Action::None),
                    KeyCode::Enter => return Some(Action::ApplyPermissions(*mode)),
                    KeyCode::Up => modes[(index + count - 1) % count],
                    KeyCode::Down => Permissions::next_after(Some(*mode)),
                    KeyCode::Home => modes[0],
                    KeyCode::End => modes[count - 1],
                    _ => return None,
                };
                None
            }
        }
    }

    pub fn draw(&self, frame: &mut Frame, area: Rect, info: &SessionInfo) {
        match self {
            Self::Model(model) => model.draw(frame, area, info),
            Self::Permissions(selected) => selected.draw(frame, area, info.permissions),
        }
    }
}

pub(super) fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = area.width.min(width);
    let height = area.height.min(height);
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

impl Permissions {
    pub(super) fn next_after(current: Option<Self>) -> Self {
        let modes = Self::value_variants();
        let next = modes
            .iter()
            .position(|&m| Some(m) == current)
            .map_or(0, |i| i + 1);
        modes[next % modes.len()]
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::ReadOnly => "Read only",
            Self::Workspace => "Workspace",
            Self::AllowAll => "Allow All",
        }
    }

    fn draw(self, frame: &mut Frame, area: Rect, current: Option<Self>) {
        let modes = Self::value_variants();
        let panel = centered(area, 72, modes.len() as u16 + 4);
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .title(" Permissions ".fg(T.accent).bold())
            .style(T.panel(T.surface))
            .border_style(Style::new().fg(T.rule))
            .padding(Padding::horizontal(1));
        let inner = block.inner(panel);
        frame.render_widget(Clear, panel);
        frame.render_widget(block, panel);

        let rows = modes.iter().map(|&mode| {
            let description = match mode {
                Self::ReadOnly => "Read files without writes or network access",
                Self::Workspace => "Edit the workspace, request wider access",
                Self::AllowAll => "No sandbox or approval prompts",
            };
            let color = if mode == Self::AllowAll {
                T.warning
            } else {
                T.muted
            };
            let mut line = Line::from(mode.label().bold());
            if Some(mode) == current {
                line.push_span(" ✓".fg(T.success));
            }
            line.push_span(" ".repeat(14usize.saturating_sub(line.width())));
            line.push_span(description.fg(color));
            line
        });
        let list = List::new(rows)
            .highlight_symbol("❯ ")
            .highlight_style(Style::new().bg(T.wash));
        let mut state = ListState::default().with_selected(modes.iter().position(|&m| m == self));
        frame.render_stateful_widget(list, inner, &mut state);
        if inner.height > modes.len() as u16 {
            let hint = if inner.width >= 40 {
                "↑↓ select   Enter apply   Esc cancel"
            } else {
                "↑↓  Enter  Esc"
            };
            frame.render_widget(
                theme::keys(hint),
                Rect::new(inner.x, inner.bottom() - 1, inner.width, 1),
            );
        }
    }
}
