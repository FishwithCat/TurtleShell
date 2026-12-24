use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};

use anyhow::Result;
use codex_app_server_protocol::{
    CommandExecutionApprovalDecision, FileUpdateChange, McpServerElicitationRequest, RequestId,
    ServerRequest, ToolRequestUserInputQuestion, UserVerificationVerifyParams,
};
use serde_json::{Value, json};

#[derive(Debug, PartialEq, Clone)]
pub enum Reply {
    Send(Value),
    Verify(UserVerificationVerifyParams),
}

pub struct Prompt {
    pub id: RequestId,
    pub details: String,
    pub hint: &'static str,
    pub secret: bool,
    pub decline: Reply,
    kind: Kind,
}

enum Kind {
    Confirm(Reply),
    Form,
    Questions(VecDeque<ToolRequestUserInputQuestion>, Value),
}

impl Prompt {
    pub fn new(
        request: ServerRequest,
        patches: &HashMap<(String, String), Vec<FileUpdateChange>>,
    ) -> Option<Self> {
        use McpServerElicitationRequest as Mcp;
        use ServerRequest as R;
        let mut prompt = Self {
            id: request.id().clone(),
            details: String::new(),
            hint: "Allow once? [y/N]",
            secret: false,
            decline: Reply::Send(json!({"decision": "decline"})),
            kind: Kind::Confirm(Reply::Send(json!({"decision": "accept"}))),
        };
        match request {
            R::CommandExecutionRequestApproval { params, .. } => {
                if params
                    .available_decisions
                    .as_ref()
                    .is_some_and(|decisions| {
                        !decisions.contains(&CommandExecutionApprovalDecision::Accept)
                    })
                {
                    return None;
                }
                if params.command.is_none() && params.network_approval_context.is_none() {
                    return None;
                }
                let mut details = format!("{:?}", params.kind);
                if let Some(cwd) = params.cwd {
                    details.push_str(&format!(" in {:?}", cwd.as_str()));
                }
                if let Some(environment) = params.environment_id {
                    details.push_str(&format!(" ({environment:?})"));
                }
                if let Some(command) = params.command {
                    details.push_str(&format!("\n{command}"));
                }
                if let Some(network) = params.network_approval_context {
                    details.push_str(&format!("\nNetwork {}", json!(network)));
                }
                if let Some(permissions) = params.additional_permissions {
                    details.push_str(&format!("\nPermissions {}", json!(permissions)));
                }
                if let Some(reason) = params.reason {
                    details.push_str(&format!("\n{reason}"));
                }
                prompt.details = details;
            }
            R::FileChangeRequestApproval { params, .. } => {
                let mut details = "Apply file changes?".to_owned();
                if let Some(reason) = params.reason {
                    details.push_str(&format!("\n{reason}"));
                }
                if let Some(root) = params.grant_root {
                    details.push_str(&format!("\nRequested write root {root:?}"));
                }
                let changes = patches.get(&(params.thread_id, params.item_id))?;
                for change in changes {
                    details.push_str(&format!(
                        "\n{:?} {:?}\n{}",
                        change.kind, change.path, change.diff
                    ));
                }
                prompt.details = details;
            }
            R::PermissionsRequestApproval { params, .. } => {
                prompt.hint = "Grant for this turn? [y/N]";
                prompt.details = format!(
                    "Permissions in {:?}\n{}\n{:#}",
                    params.cwd.as_str(),
                    params.reason.unwrap_or_default(),
                    json!(params.permissions)
                );
                if let Some(environment) = params.environment_id {
                    prompt
                        .details
                        .push_str(&format!("\nEnvironment {environment:?}"));
                }
                prompt.kind = Kind::Confirm(Reply::Send(
                    json!({"permissions": params.permissions, "scope": "turn"}),
                ));
                prompt.decline = Reply::Send(json!({"permissions": {}, "scope": "turn"}));
            }
            R::ToolRequestUserInput { params, .. } => {
                prompt.decline = Reply::Send(json!({"answers": {}}));
                prompt.kind = Kind::Questions(params.questions.into(), json!({}));
                prompt.show_question()?;
            }
            R::McpServerElicitationRequest { params, .. } => {
                prompt.decline = Reply::Send(json!({"action": "decline"}));
                prompt.kind = Kind::Confirm(Reply::Send(json!({"action": "accept"})));
                let (message, schema, meta) = match params.request {
                    Mcp::Url { message, url, .. } => {
                        prompt.hint = "Completed in browser? [y/N]";
                        (format!("{message}\n{url}"), None, None)
                    }
                    Mcp::Form {
                        message,
                        requested_schema,
                        meta,
                    } => (message, Some(json!(requested_schema)), meta),
                    Mcp::OpenAiForm {
                        message,
                        requested_schema,
                        meta,
                    }
                    | Mcp::OpenAiElicitationForm {
                        message,
                        requested_schema,
                        meta,
                    } => (message, Some(requested_schema), meta),
                    Mcp::UserVerification {
                        title,
                        description,
                        challenge,
                        ..
                    } => {
                        prompt.hint = "Verify with this device? [y/N]";
                        prompt.decline = Reply::Send(json!({"action":"cancel"}));
                        let message = format!("{title}\n{description}");
                        prompt.kind = Kind::Confirm(Reply::Verify(UserVerificationVerifyParams {
                            title,
                            description,
                            challenge,
                        }));
                        (message, None, None)
                    }
                };
                prompt.details = format!("MCP server {:?}\n{message}", params.server_name);
                if let Some(meta) = meta {
                    prompt.details.push_str(&format!("\n{meta:#}"));
                }
                if let Some(schema) = schema {
                    if schema["properties"]
                        .as_object()
                        .is_some_and(|p| p.is_empty())
                    {
                        prompt.kind =
                            Kind::Confirm(Reply::Send(json!({"action":"accept", "content":{}})));
                    } else {
                        prompt.details.push_str(&format!("\n{schema:#}"));
                        prompt.hint = "Send JSON object or leave blank to decline";
                        prompt.kind = Kind::Form;
                    }
                }
            }
            // Client-supplied dynamic tools, attestation and legacy v1 requests are not advertised.
            _ => return None,
        }
        Some(prompt)
    }

    fn show_question(&mut self) -> Option<()> {
        let Kind::Questions(questions, _) = &self.kind else {
            return None;
        };
        let question = questions.front()?;
        self.secret = question.is_secret;
        self.hint = "Answer or leave blank to skip";
        self.details = format!("{}\n{}", question.header, question.question);
        for (i, option) in question.options.iter().flatten().enumerate() {
            self.details.push_str(&format!(
                "\n{}. {} — {}",
                i + 1,
                option.label,
                option.description
            ));
        }
        Some(())
    }

    // None keeps the prompt open for the next question or an invalid answer.
    pub fn answer(&mut self, input: &str) -> Option<Reply> {
        let input = if self.secret { input } else { input.trim() };
        if input.is_empty() {
            return Some(self.decline.clone());
        }
        match &mut self.kind {
            Kind::Confirm(accept) => match input.to_ascii_lowercase().as_str() {
                "y" | "yes" => Some(accept.clone()),
                "n" | "no" => Some(self.decline.clone()),
                _ => {
                    self.hint = "Type y to approve or n to decline";
                    None
                }
            },
            Kind::Form => match serde_json::from_str::<Value>(input) {
                Ok(value @ Value::Object(_)) => {
                    Some(Reply::Send(json!({"action":"accept", "content":value})))
                }
                _ => {
                    self.hint = "Expected a JSON object. Leave blank to decline";
                    None
                }
            },
            Kind::Questions(questions, answers) => {
                let question = questions.pop_front()?;
                let option = input
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| question.options.as_ref()?.get(i.checked_sub(1)?));
                let answer = option.map_or(input, |o| o.label.as_str());
                answers[question.id] = json!({"answers":[answer]});
                if questions.is_empty() {
                    Some(Reply::Send(json!({"answers":answers})))
                } else {
                    self.show_question();
                    None
                }
            }
        }
    }

    pub fn read_response(&mut self, interactive: bool) -> Result<Reply> {
        loop {
            if !interactive {
                eprintln!(
                    "Declined a Codex request that needs interactive input. Run tsh in chat to review it."
                );
                return Ok(self.decline.clone());
            }
            for line in self.details.lines() {
                eprintln!("{}", line.replace(char::is_control, " "));
            }
            eprint!("{} ", self.hint);
            io::stderr().flush()?;
            let line = if self.secret {
                crate::tui::read_hidden_line()?
            } else {
                let mut line = String::new();
                io::stdin().read_line(&mut line)?;
                line
            };
            if let Some(response) = self.answer(&line) {
                return Ok(response);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(method: &str, params: Value) -> ServerRequest {
        let mut base = json!({"threadId":"t","turnId":"one","itemId":"call","startedAtMs":0});
        base.as_object_mut()
            .unwrap()
            .extend(params.as_object().unwrap().clone());
        serde_json::from_value(json!({"id": 42, "method":method, "params":base})).unwrap()
    }

    fn check(req: &ServerRequest, reply: Reply, expected: Value) {
        let Reply::Send(response) = reply else {
            panic!("expected ordinary reply")
        };
        assert_eq!(response, expected);
        req.response_from_result(response).unwrap();
    }

    #[test]
    fn command_approval_needs_an_explicit_yes_and_only_applies_once() {
        let req = request(
            "item/commandExecution/requestApproval",
            json!({
                "command":"cargo test", "cwd":"/tmp", "reason":"Run tests",
                "availableDecisions":["accept", "acceptForSession", "decline"]
            }),
        );
        let mut prompt = Prompt::new(req.clone(), &HashMap::new()).unwrap();
        assert_eq!(prompt.id, RequestId::Integer(42));
        assert!(prompt.details.contains("cargo test"));
        assert!(prompt.details.contains("Run tests"));
        assert!(prompt.answer("maybe").is_none());
        check(
            &req,
            prompt.read_response(false).unwrap(),
            json!({"decision":"decline"}),
        );
        check(
            &req,
            prompt.answer("").unwrap(),
            json!({"decision":"decline"}),
        );
        check(
            &req,
            prompt.answer("yes").unwrap(),
            json!({"decision":"accept"}),
        );
    }

    #[test]
    fn patch_approval_shows_the_requested_change_in_the_right_thread() {
        let req = request("item/fileChange/requestApproval", json!({}));
        let mut patches = HashMap::new();
        assert!(Prompt::new(req.clone(), &patches).is_none());
        patches.insert(
            ("t".into(), "call".into()),
            vec![FileUpdateChange {
                path: "src/main.rs".into(),
                kind: codex_app_server_protocol::PatchChangeKind::Add,
                diff: "fn main() {}".into(),
            }],
        );
        let mut prompt = Prompt::new(req.clone(), &patches).unwrap();
        assert!(prompt.details.contains("src/main.rs"));
        assert!(prompt.details.contains("fn main() {}"));
        check(
            &req,
            prompt.answer("y").unwrap(),
            json!({"decision":"accept"}),
        );
    }

    #[test]
    fn grants_only_requested_permissions_for_the_current_turn() {
        let req = request(
            "item/permissions/requestApproval",
            json!({
                "cwd":"/tmp", "permissions":{"network":{"enabled":true}}
            }),
        );
        let mut prompt = Prompt::new(req.clone(), &HashMap::new()).unwrap();
        check(
            &req,
            prompt.answer("n").unwrap(),
            json!({"scope":"turn","permissions":{}}),
        );
        check(
            &req,
            prompt.answer("y").unwrap(),
            json!({
                "scope":"turn","permissions":{"network":{"enabled":true},"fileSystem":null}
            }),
        );
    }

    #[test]
    fn user_input_keeps_answers_by_question_id() {
        let req = request(
            "item/tool/requestUserInput",
            json!({"questions":[
                {"id":"a","header":"Language","question":"Which one?",
                 "options":[{"label":"Rust","description":"Use Rust"}]},
                {"id":"b","header":"Key","question":"Which key?","isSecret":true}
            ]}),
        );
        let mut prompt = Prompt::new(req.clone(), &HashMap::new()).unwrap();
        assert!(prompt.details.contains("1. Rust"));
        assert!(prompt.answer("1").is_none());
        assert!(prompt.secret);
        check(
            &req,
            prompt.answer("test").unwrap(),
            json!({"answers":{
                "a":{"answers":["Rust"]},"b":{"answers":["test"]}
            }}),
        );
    }

    #[test]
    fn mcp_form_accepts_structured_input_and_declines_when_unattended() {
        let req = request(
            "mcpServer/elicitation/request",
            json!({
                "mode":"form", "serverName":"local", "message":"Pick a color",
                "requestedSchema":{"type":"object","properties":{"color":{"type":"string"}}}
            }),
        );
        let mut prompt = Prompt::new(req.clone(), &HashMap::new()).unwrap();
        check(
            &req,
            prompt.read_response(false).unwrap(),
            json!({"action":"decline"}),
        );
        assert!(prompt.answer("yes").is_none());
        check(
            &req,
            prompt.answer(r#"{"color":"red"}"#).unwrap(),
            json!({"action":"accept","content":{"color":"red"}}),
        );
    }
}
