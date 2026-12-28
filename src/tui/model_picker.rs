use std::{env, fs, path::PathBuf};

use anyhow::{Result, ensure};
use crossterm::event::KeyCode;
use futures_util::future::LocalBoxFuture;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Style, Stylize},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, List, ListState, Padding},
};
use serde::Deserialize;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::theme::{self, THEME as T};
use super::{Action, SessionInfo, plain_text};
use crate::session::{Model, Selection, Session};

fn model_label(name: &str) -> &str {
    if name.is_empty() {
        "Codex default"
    } else {
        name
    }
}

fn codex_home() -> Option<PathBuf> {
    env::var_os("CODEX_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|p| p.join(".codex")))
}

// Preview only. Leave the model unset in thread/start so Codex can resolve
// project settings and any changes made since the UI opened.
#[derive(Default)]
pub(super) struct Defaults {
    model: String,
    effort: Option<String>,
}

impl Defaults {
    pub fn read() -> Option<Self> {
        let config = fs::read_to_string(codex_home()?.join("config.toml")).ok()?;
        Self::parse(&config)
    }

    pub fn parse(config: &str) -> Option<Self> {
        let root = toml_edit::Document::parse(config).ok()?;
        let profile = match root.get("profile") {
            Some(name) => Some(root.get("profiles")?.get(name.as_str()?)?.as_table_like()?),
            None => None,
        };
        let setting = |key: &str| {
            profile
                .and_then(|p| p.get(key))
                .or_else(|| root.get(key))?
                .as_str()
                .filter(|value| !value.trim().is_empty() && !value.contains(char::is_control))
                .map(str::to_owned)
        };
        Some(Self {
            model: setting("model")?,
            effort: setting("model_reasoning_effort"),
        })
    }

    pub fn display<'a>(&'a self, info: &'a SessionInfo) -> (&'a str, Option<&'a str>) {
        if info.model.is_empty() {
            (
                model_label(&self.model),
                info.effort.as_deref().or(self.effort.as_deref()),
            )
        } else {
            (&info.model, info.effort.as_deref())
        }
    }
}

#[derive(Deserialize)]
struct Cache {
    models: Vec<CachedModel>,
}

#[derive(Deserialize)]
struct CachedModel {
    visibility: String,
    #[serde(flatten)]
    model: Model,
}

fn cached_models() -> Option<Vec<Model>> {
    let bytes = fs::read(codex_home()?.join("models_cache.json")).ok()?;
    parse_cache(&bytes)
}

fn parse_cache(bytes: &[u8]) -> Option<Vec<Model>> {
    let cache: Cache = serde_json::from_slice(bytes).ok()?;
    Some(
        cache
            .models
            .into_iter()
            .filter(|m| m.visibility == "list" && !m.model.name.is_empty())
            .map(|m| m.model)
            .collect(),
    )
}

#[derive(Default)]
pub(super) struct Catalog {
    models: Option<Vec<Model>>,
}

impl Catalog {
    pub fn open(&mut self, info: &SessionInfo, session: Option<&Session>) -> Result<ModelPicker> {
        let rows = self.rows(info, session);
        let mut picker = ModelPicker::new(rows, info)?;
        picker.provider = session
            .and_then(Session::default_provider)
            .map(str::to_owned);
        Ok(picker)
    }

    fn rows(&mut self, info: &SessionInfo, session: Option<&Session>) -> Vec<Model> {
        let provider = session.and_then(Session::default_provider);
        let models = self
            .models
            .get_or_insert_with(|| cached_models().unwrap_or_default());
        // Keep the current default-provider model available for switching back
        // even if the disk cache is missing or doesn't include a custom model.
        if info.provider.as_deref() == provider
            && !info.model.is_empty()
            && !models.iter().any(|m| m.name == info.model)
        {
            models.insert(0, Model::current(info));
        }
        let mut rows = Model::picker_models(models.to_vec(), provider);
        if !rows
            .iter()
            .any(|m| m.name == info.model && m.provider == info.provider)
        {
            rows.insert(0, Model::current(info));
        }
        if session.is_none() && !info.model.is_empty() {
            rows.insert(0, Model::default());
        }
        rows
    }

    pub fn refreshed(
        &mut self,
        picker: &mut ModelPicker,
        info: &SessionInfo,
        session: Option<&Session>,
        result: Result<Vec<Model>>,
    ) {
        picker.refresh = None;
        let Ok(models) = result else {
            picker.failed = true;
            return;
        };
        self.models = Some(models);
        let mut rows = self.rows(info, session);
        let current = &picker.models[picker.selected];
        if let Some(index) = rows
            .iter()
            .position(|m| m.name == current.name && m.provider == current.provider)
        {
            picker.selected = index;
        } else {
            // Never move Enter to a different model while the user is choosing.
            picker.selected = picker.selected.min(rows.len());
            rows.insert(picker.selected, current.clone());
        }
        picker.models = rows;
    }
}

pub(super) struct ModelPicker {
    models: Vec<Model>,
    selected: usize,
    preferred: Option<String>,
    cwd: PathBuf,
    provider: Option<String>,
    pub refresh: Option<LocalBoxFuture<'static, Result<Vec<Model>>>>,
    failed: bool,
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
            cwd: info.cwd.clone(),
            provider: None,
            refresh: None,
            failed: false,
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
            KeyCode::Char('r' | 'R') if self.refresh.is_none() => {
                self.failed = false;
                self.refresh = Some(Box::pin(Session::fetch_models(
                    self.cwd.clone(),
                    self.provider.clone(),
                )));
                return None;
            }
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

    pub fn draw(&self, frame: &mut Frame, area: Rect, info: &SessionInfo, defaults: &Defaults) {
        let panel = super::picker::centered(
            area,
            100,
            (self.models.len() + 6).min(u16::MAX as usize) as u16,
        );
        let (width, height) = (panel.width, panel.height);
        let title = if width >= 30 {
            " Model and reasoning effort "
        } else {
            " Model / effort "
        };
        let mut block = Block::bordered()
            .border_type(BorderType::Rounded)
            .title(title.fg(T.accent).bold())
            .style(T.panel(T.surface))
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
            .map(|m| plain_text(model_label(&m.name)).width())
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
            let name = plain_text(model_label(&model.name));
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
                let description = if model.name.is_empty() {
                    &defaults.model
                } else {
                    &model.description
                };
                line.push_span(detail(description, remaining));
            }
            line
        });
        let models = List::new(rows)
            .highlight_symbol("❯ ")
            .highlight_style(Style::new().bg(T.wash));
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
                            .bg(T.wash)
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
        } else if model.name.is_empty() {
            line.push_span(
                defaults
                    .effort
                    .as_deref()
                    .unwrap_or("Codex default")
                    .fg(T.muted),
            );
        } else {
            line.push_span("Not configurable".fg(T.muted));
        }
        frame.render_widget(line, effort);
        let help = if self.refresh.is_some() {
            "Refreshing…   Enter apply   Esc cancel"
        } else if self.failed {
            "Refresh failed   R retry   Enter apply   Esc cancel"
        } else if hints.width >= 60 {
            "↑↓ model   ←→ effort   R refresh   Enter apply   Esc cancel"
        } else if hints.width >= 48 {
            "↑↓ model   ←→ effort   R refresh   Enter   Esc"
        } else {
            "↑↓  ←→  R refresh  Enter  Esc"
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_uses_active_profile_and_inherits_missing_fields() {
        let defaults = Defaults::parse(
            r#"
            model = "base"
            model_reasoning_effort = "high"
            profile = "work"
            [profiles.work]
            model = 'custom'
            [profiles.other]
            model_reasoning_effort = "low"
            "#,
        )
        .unwrap();
        let mut info = SessionInfo::initial("/work".into(), None, None, None);
        assert_eq!(defaults.display(&info), ("custom", Some("high")));
        info.effort = Some("medium".into());
        assert_eq!(defaults.display(&info), ("custom", Some("medium")));
        info.model = "explicit".into();
        info.effort = None;
        assert_eq!(defaults.display(&info), ("explicit", None));
    }

    #[test]
    fn preview_ignores_invalid_or_missing_models() {
        for config in [
            "model =",
            "model = ' '",
            "[profiles.other]\nmodel = 'other'",
            "model = 42",
        ] {
            assert!(Defaults::parse(config).is_none());
        }
    }

    #[test]
    fn reads_listed_models_and_efforts_from_codex_cache() {
        let models = parse_cache(
            br#"{"models":[
            {"slug":"hidden","visibility":"hide"},
            {"slug":"gpt","visibility":"list","default_reasoning_level":"high",
             "supported_reasoning_levels":[{"effort":"high","description":"More reasoning"}]}
        ]}"#,
        )
        .unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].name, "gpt");
        assert_eq!(models[0].default_effort.as_deref(), Some("high"));
        assert_eq!(models[0].efforts[0].name, "high");
        assert!(parse_cache(b"invalid").is_none());
    }

    #[test]
    fn deepseek_is_available_without_cache_and_stays_selected_during_refresh() {
        let info = SessionInfo::initial("/work".into(), None, None, None);
        let mut catalog = Catalog {
            models: Some(vec![]),
        };
        let mut picker = catalog.open(&info, None).unwrap();
        assert!(picker.refresh.is_none());
        picker.navigate(KeyCode::Down);
        picker.navigate(KeyCode::Right);
        picker.handle(KeyCode::Char('r'));
        assert!(picker.refresh.is_some());
        let models = serde_json::from_str(r#"[{"model":"new"}]"#).unwrap();
        catalog.refreshed(&mut picker, &info, None, Ok(models));
        assert_eq!(
            picker.handle(KeyCode::Enter),
            Some(Action::ApplyModel(Selection {
                provider: Some("deepseek".into()),
                model: "deepseek-flash".into(),
                effort: Some("max".into()),
            }))
        );
    }
}
