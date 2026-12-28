//! Portable history is independent of Codex thread IDs and UI scrollback.
use std::collections::VecDeque;

use serde_json::{Value, json};

// Bound replay even when the original provider has already compacted its thread.
// Keep complete exchanges together, including the most recent oversized turn.
const REPLAY_BYTES: usize = 256 * 1024;
const TOOL_BYTES: usize = 4096;
const SUMMARY_BYTES: usize = 16 * 1024;

struct Exchange {
    prompts: Vec<String>,
    assistant: String,
}

impl Exchange {
    fn bytes(&self) -> usize {
        self.prompts.iter().map(String::len).sum::<usize>() + self.assistant.len()
    }
}

// Only accept assistant text inside a Codex compaction. In particular, ignore
// reasoning, encrypted compaction artifacts, tools, and ordinary replies.
#[derive(Default)]
pub(super) struct Capture {
    text: Option<String>,
}

impl Capture {
    pub fn observe(&mut self, method: &str, item: &Value) -> Option<String> {
        match method {
            "item/started" if item["type"] == "contextCompaction" => {
                self.text = Some(String::new())
            }
            "rawResponseItem/completed"
                if item["type"] == "message" && item["role"] == "assistant" =>
            {
                let text = self.text.as_mut()?;
                for part in item["content"].as_array()? {
                    if part["type"] == "output_text"
                        && let Some(value) = part["text"].as_str()
                    {
                        text.push_str(clip(value, SUMMARY_BYTES.saturating_sub(text.len())));
                    }
                }
            }
            "item/completed" if item["type"] == "contextCompaction" => {
                return self.text.take().filter(|s| !s.trim().is_empty());
            }
            _ => {}
        }
        None
    }
}

fn clip(text: &str, limit: usize) -> &str {
    &text[..text.floor_char_boundary(limit.min(text.len()))]
}

// If a gateway returns opaque data or can't compact, retain the user's goal
// and the beginning and outcome of earlier replies. Never cut UTF-8 in half.
fn excerpt(text: &str, budget: usize) -> String {
    if text.len() <= budget {
        return text.to_owned();
    }
    let end = text.ceil_char_boundary(text.len() - budget / 2);
    format!("{} … {}", clip(text, budget / 2), &text[end..])
}

fn messages(summary: &str, exchanges: &VecDeque<Exchange>) -> Vec<Value> {
    let mut items = Vec::new();
    if !summary.is_empty() {
        let text = format!("[Earlier conversation summary]\n{summary}");
        items.push(json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}));
    }
    for Exchange { prompts, assistant } in exchanges {
        for user in prompts {
            items.push(
                json!({"type":"message","role":"user","content":[{"type":"input_text","text":user}]}),
            );
        }
        items.push(json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":assistant}]}));
    }
    items
}

#[derive(Default)]
pub(super) struct History {
    exchanges: VecDeque<Exchange>,
    bytes: usize,
    older: VecDeque<Exchange>,
    older_bytes: usize,
    summary: String,
    capture: Capture,
    pending: Vec<String>,
    tools: String,
}

impl History {
    pub fn begin(&mut self, text: String) {
        self.capture = Capture::default();
        self.pending = vec![text];
        self.tools.clear();
    }

    pub fn steer(&mut self, text: String) {
        self.pending.push(text);
    }

    pub fn is_empty(&self) -> bool {
        self.exchanges.is_empty() && self.summary.is_empty()
    }

    // Do not replay provider-specific call IDs, raw tool payloads, approvals,
    // elicitation responses, reasoning or intermediate assistant messages.
    pub fn tool(&mut self, item: &Value) {
        if self.tools.len() >= TOOL_BYTES {
            return;
        }
        let status = item["status"].as_str().unwrap_or("unknown");
        let note = match item["type"].as_str() {
            Some("commandExecution") => {
                let code = item["exitCode"]
                    .as_i64()
                    .map(|n| format!(" (exit {n})"))
                    .unwrap_or_default();
                format!("Command {status}{code}")
            }
            Some("fileChange") => {
                let paths = item["changes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|change| change["path"].as_str())
                    .collect::<Vec<_>>();
                format!("File change {status} {paths:?}")
            }
            Some("mcpToolCall") => format!("MCP {}.{} {status}", item["server"], item["tool"]),
            _ => return,
        };
        if self.tools.len() + note.len() < TOOL_BYTES {
            self.tools.push_str(&note);
            self.tools.push('\n');
        }
    }

    pub fn finish(&mut self, answer: &str) {
        if self.pending.is_empty() {
            return;
        }
        let assistant = if self.tools.is_empty() {
            answer.to_owned()
        } else {
            format!("[Prior tool results]\n{}\n{answer}", self.tools)
        };
        let exchange = Exchange {
            prompts: std::mem::take(&mut self.pending),
            assistant,
        };
        self.bytes += exchange.bytes();
        self.exchanges.push_back(exchange);
        while self.bytes > REPLAY_BYTES && self.exchanges.len() > 1 {
            let exchange = self.pop_oldest();
            self.older_bytes += exchange.bytes();
            self.older.push_back(exchange);
        }
        // Bound memory between switches, even if Codex hasn't compacted yet.
        while self.older_bytes > REPLAY_BYTES {
            self.fold_oldest();
        }
    }

    fn pop_oldest(&mut self) -> Exchange {
        let exchange = self.exchanges.pop_front().unwrap();
        self.bytes -= exchange.bytes();
        exchange
    }

    fn fold_oldest(&mut self) {
        let exchange = self.older.pop_front().unwrap();
        self.older_bytes -= exchange.bytes();
        self.summary.push_str(&format!(
            "\nUser: {}\nAssistant: {}",
            excerpt(&exchange.prompts.join("\nUser: "), 512),
            excerpt(&exchange.assistant, 768)
        ));
        if self.summary.len() > SUMMARY_BYTES {
            self.summary = excerpt(&self.summary, SUMMARY_BYTES - 8);
        }
    }

    pub fn observe(&mut self, method: &str, item: &Value) {
        if let Some(summary) = self.capture.observe(method, item) {
            self.save_summary(Some(summary));
            // Preserve the exact wording of the latest exchanges as well.
            while self.exchanges.len() > 2 {
                self.pop_oldest();
            }
        }
    }

    pub fn needs_summary(&self) -> bool {
        !self.older.is_empty()
    }

    pub fn summary_input(&self) -> Vec<Value> {
        messages(&self.summary, &self.older)
    }

    pub fn save_summary(&mut self, summary: Option<String>) {
        if let Some(text) = summary {
            self.summary = text;
            self.older.clear();
            self.older_bytes = 0;
        } else {
            while !self.older.is_empty() {
                self.fold_oldest();
            }
        }
    }

    pub fn items(&self) -> Vec<Value> {
        messages(&self.summary, &self.exchanges)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_completed_pairs_and_only_selected_tool_metadata() {
        let mut history = History::default();
        history.begin("interrupted".into());
        history.steer("unfinished follow-up".into());
        history.tool(&json!({"type":"fileChange","changes":[{"path":"not-completed"}]}));
        history.begin("用户".into());
        history.tool(&json!({"type":"reasoning","content":["hidden"]}));
        history.tool(&json!({"type":"commandExecution","command":"secret","aggregatedOutput":"secret","status":"failed","exitCode":2}));
        history.tool(&json!({"type":"fileChange","changes":[{"path":"src/lib.rs","diff":"secret"}],"status":"completed"}));
        history.tool(&json!({"type":"mcpToolCall","tool":"read","server":"files","arguments":"secret","result":"secret","status":"completed"}));
        history.finish("答复");
        history.finish("duplicate");
        let items = history.items();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["content"][0]["text"], "用户");
        let reply = items[1]["content"][0]["text"].as_str().unwrap();
        for expected in ["exit 2", "src/lib.rs", "files", "read", "答复"] {
            assert!(reply.contains(expected));
        }
        for excluded in [
            "secret",
            "not-completed",
            "hidden",
            "interrupted",
            "unfinished follow-up",
            "duplicate",
        ] {
            assert!(!reply.contains(excluded));
        }
    }

    #[test]
    fn captures_only_readable_native_compaction_text_and_keeps_recent_turns() {
        let mut history = History::default();
        for i in 0..4 {
            history.begin(format!("ask {i}"));
            history.finish(&format!("answer {i}"));
        }
        let compact = json!({"type":"contextCompaction"});
        let message = |s: &str| json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":s}]});
        history.observe("rawResponseItem/completed", &message("ordinary"));
        history.observe("item/started", &compact);
        history.observe(
            "rawResponseItem/completed",
            &json!({"type":"reasoning","encrypted_content":"private"}),
        );
        history.observe(
            "rawResponseItem/completed",
            &message("remember constraints"),
        );
        history.observe("item/completed", &compact);
        history.observe("item/started", &compact);
        history.observe(
            "rawResponseItem/completed",
            &json!({"type":"compaction","encrypted_content":"opaque"}),
        );
        history.observe("item/completed", &compact);
        let items = history.items();
        assert_eq!(items.len(), 5);
        assert_eq!(
            items[0]["content"][0]["text"],
            "[Earlier conversation summary]\nremember constraints"
        );
        assert_eq!(items[1]["content"][0]["text"], "ask 2");
        assert_eq!(items[4]["content"][0]["text"], "answer 3");
    }

    #[test]
    fn long_chats_evict_whole_turns_and_preserve_the_latest_one() {
        let mut history = History::default();
        history.begin("older".into());
        history.steer("clarification".into());
        history.finish("earlier");
        history.begin("current".into());
        let follow_up = "海".repeat(REPLAY_BYTES / 3);
        history.steer(follow_up.clone());
        history.finish("answer");
        assert!(history.needs_summary());
        assert_eq!(
            history.summary_input()[1]["content"][0]["text"],
            "clarification"
        );
        history.save_summary(None);
        let items = history.items();
        assert_eq!(items.len(), 4);
        let summary = items[0]["content"][0]["text"].as_str().unwrap();
        assert!(summary.contains("older") && summary.contains("clarification"));
        assert_eq!(items[1]["content"][0]["text"], "current");
        assert_eq!(items[2]["content"][0]["text"], follow_up);
        assert_eq!(items[3]["content"][0]["text"], "answer");
    }
}
