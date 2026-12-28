//! Preserve the order in which items first appeared, even when they finish out of order.
use std::collections::HashMap;

use ratatui::{
    style::Stylize,
    text::{Line, Span},
};

use super::{Role, T, command, history::HistoryLine, markdown, paths, plain_text};
use crate::session::{Activity, ActivityState};

enum Entry {
    Text(Role, String),
    Call {
        role: Role,
        lines: Vec<String>,
        state: ActivityState,
    },
}

#[derive(Default)]
pub(super) struct Transcript {
    entries: Vec<Entry>,
    // Indices are valid until the turn ends. IDs can be reused in later turns.
    items: HashMap<String, usize>,
}

impl Transcript {
    pub fn push(&mut self, role: Role, text: String) {
        self.entries.push(Entry::Text(role, text));
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn delta(&mut self, id: String, text: String) {
        if let Some(&index) = self.items.get(&id) {
            if let Entry::Text(Role::Streaming, partial) = &mut self.entries[index] {
                partial.push_str(&text);
            }
        } else {
            self.items.insert(id, self.entries.len());
            self.push(Role::Streaming, text);
        }
    }

    pub fn complete(&mut self, id: Option<String>, text: String) {
        let index = match id {
            Some(id) => *self.items.entry(id).or_insert(self.entries.len()),
            // Some servers omit the ID on completion. Only match an open stream.
            None => self
                .entries
                .iter()
                .rposition(|entry| matches!(entry, Entry::Text(Role::Streaming, _)))
                .unwrap_or(self.entries.len()),
        };
        if index == self.entries.len() {
            self.push(Role::Agent, text);
        } else if let Entry::Text(role, partial) = &mut self.entries[index] {
            *role = Role::Agent;
            if !text.is_empty() {
                *partial = text;
            }
        }
    }

    pub fn activity(&mut self, id: String, activity: Activity, state: ActivityState) {
        if let Some(&index) = self.items.get(&id) {
            if let Activity::GeneratedImage(path) = activity {
                self.entries[index] = Entry::Text(Role::File(""), path);
            } else if let Entry::Call {
                state: previous, ..
            } = &mut self.entries[index]
            {
                *previous = state;
            }
            return;
        }
        self.items.insert(id, self.entries.len());
        let (role, lines) = match activity {
            Activity::Command(command) => (Role::Command, command::running_lines(&command)),
            Activity::Tool(label) => (Role::Tool, vec![label]),
            Activity::File(label, path) => (Role::File(label), vec![path]),
            Activity::GeneratedImage(path) => return self.push(Role::File(""), path),
        };
        self.entries.push(Entry::Call { role, lines, state });
    }

    pub fn streaming(&self) -> bool {
        self.items
            .values()
            .any(|&i| matches!(self.entries[i], Entry::Text(Role::Streaming, _)))
    }

    pub fn finish(&mut self) {
        for (_, index) in self.items.drain() {
            match &mut self.entries[index] {
                Entry::Text(role @ Role::Streaming, _) => *role = Role::Agent,
                Entry::Call { state, .. } if *state == ActivityState::Running => {
                    *state = ActivityState::Interrupted
                }
                _ => {}
            }
        }
    }

    pub fn lines<'a>(&'a self, width: u16, status: Option<&'a str>) -> Vec<HistoryLine<'a>> {
        let mut history = Vec::new();
        let mut append = |role, text: &'a str, separate: bool, state: Option<ActivityState>| {
            let lines = if matches!(role, Role::Agent | Role::Streaming) {
                markdown::lines(text)
            } else if let Role::File(label) = role {
                let mut line = Line::default();
                if !label.is_empty() {
                    line.push_span(label);
                    line.push_span(" · ");
                }
                line.push_span(paths::span(text));
                vec![line]
            } else {
                text.lines().map(|s| Line::from(plain_text(s))).collect()
            };
            if separate && !history.is_empty() && !lines.is_empty() {
                history.push(HistoryLine::default());
            }
            let count = lines.len();
            for (i, line) in lines.into_iter().enumerate() {
                let suffix = state.filter(|_| i + 1 == count).map(state_label);
                history.push(HistoryLine::new(line, role, i == 0, width, suffix));
            }
        };
        for entry in &self.entries {
            match entry {
                Entry::Text(role, text) => append(*role, text, true, None),
                Entry::Call { role, lines, state } => {
                    // One exit code applies to the whole shell invocation.
                    for (i, text) in lines.iter().enumerate() {
                        let last = i + 1 == lines.len();
                        append(*role, text, i == 0, last.then_some(*state));
                    }
                }
            }
        }
        if let Some(status) = status {
            append(Role::Status, status, true, None);
        }
        history
    }
}

fn state_label(state: ActivityState) -> Span<'static> {
    let (label, color) = match state {
        ActivityState::Running => ("running".into(), T.accent),
        ActivityState::Completed => ("done".into(), T.success),
        ActivityState::Failed => ("failed".into(), T.error),
        ActivityState::Declined => ("declined".into(), T.warning),
        ActivityState::Interrupted => ("interrupted".into(), T.warning),
        ActivityState::Exit(code) => (
            format!("exit {code}"),
            if code == 0 { T.success } else { T.error },
        ),
    };
    format!("  · {label}").fg(color)
}
