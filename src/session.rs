use std::{collections::HashMap, path::PathBuf};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use crate::{
    prompt::{FileUpdateChange, Prompt, Reply},
    rpc::{Client, RequestId},
};

pub enum Update {
    Delta { item_id: String, text: String },
    CommandStarted { item_id: String, command: String },
    CommandFinished { item_id: String },
    Status(String),
    Prompt(Prompt),
    Resolved(RequestId),
    Finished(Result<String>),
}

pub struct SessionInfo {
    pub model: String,
    pub provider: Option<String>,
    pub cwd: PathBuf,
}

pub struct Session {
    client: Client,
    thread_id: String,
    pub info: SessionInfo,
    answer: Option<String>,
    patches: HashMap<(String, String), Vec<FileUpdateChange>>,
}

impl Session {
    pub async fn start(cwd: PathBuf, model: Option<String>, interactive: bool) -> Result<Self> {
        // Let Codex inherit the working directory. An explicit thread/start cwd can grant trust.
        let mut client = Client::start(&cwd, interactive).await?;
        let mut params = json!({"ephemeral":true});
        if let Some(model) = model {
            params["model"] = model.into();
        }
        let session = client.call("thread/start", params).await?;
        let thread_id = field(&session["thread"], "id")?.to_owned();
        let model = field(&session, "model")?;
        Ok(Self {
            client,
            thread_id,
            info: SessionInfo {
                cwd: session["cwd"].as_str().map(PathBuf::from).unwrap_or(cwd),
                model: model.into(),
                provider: session["modelProvider"]
                    .as_str()
                    .or_else(|| session["thread"]["modelProvider"].as_str())
                    .map(str::to_owned),
            },
            answer: None,
            patches: HashMap::new(),
        })
    }

    pub async fn shutdown(self) -> Result<()> {
        self.client.shutdown().await
    }

    pub async fn start_turn(&mut self, text: String) -> Result<String> {
        let response = self
            .client
            .call(
                "turn/start",
                json!({
                    "threadId": self.thread_id,
                    "input": [{"type":"text","text":text,"text_elements":[]}],
                }),
            )
            .await?;
        self.answer = None;
        Ok(field(&response["turn"], "id")?.to_owned())
    }

    pub async fn interrupt(&mut self, turn_id: &str) -> Result<()> {
        self.client
            .call(
                "turn/interrupt",
                json!({
                    "threadId": self.thread_id, "turnId": turn_id
                }),
            )
            .await?;
        Ok(())
    }

    pub async fn respond(&mut self, id: RequestId, reply: Reply) -> Result<()> {
        let result = match reply {
            Reply::Send(value) => value,
            Reply::Verify(params) => {
                match self.client.call("userVerification/verify", params).await {
                    Ok(verified) if verified["proof"].is_object() => {
                        json!({"action":"accept", "content":verified["proof"]})
                    }
                    _ => json!({"action":"cancel"}),
                }
            }
        };
        self.client.send(json!({"id":id,"result":result})).await
    }

    // Only the read is cancellable by the TUI. Finish any response write outside select!.
    pub async fn next_event(&mut self) -> Result<Value> {
        self.client.next_event().await
    }

    pub async fn handle_event(
        &mut self,
        event: Value,
        turn_id: Option<&str>,
    ) -> Result<Option<Update>> {
        if let Some(id) = event.get("id").cloned() {
            ensure!(event["method"].is_string(), "Unexpected Codex response");
            // A server request can come from a child agent or MCP between turns.
            if let Some(prompt) = Prompt::new(event, &self.patches) {
                return Ok(Some(Update::Prompt(prompt)));
            }
            self.client
                .send(json!({"id":id,"error":{
                    "code":-32601,"message":"No client handler is registered for this request."
                }}))
                .await?;
            return Ok(None);
        }
        self.notification(field(&event, "method")?, &event["params"], turn_id)
    }

    fn notification(
        &mut self,
        method: &str,
        p: &Value,
        turn_id: Option<&str>,
    ) -> Result<Option<Update>> {
        let current =
            |id: &Value| p["threadId"] == self.thread_id && turn_id.is_some_and(|turn| id == turn);
        let item = &p["item"];
        let turn = &p["turn"];
        match method {
            "serverRequest/resolved" => Ok(Some(Update::Resolved(serde_json::from_value(
                p["requestId"].clone(),
            )?))),
            "item/agentMessage/delta" if current(&p["turnId"]) => Ok(Some(Update::Delta {
                item_id: field(p, "itemId")?.to_owned(),
                text: field(p, "delta")?.to_owned(),
            })),
            "item/fileChange/patchUpdated" => {
                self.patches.insert(
                    (field(p, "threadId")?.into(), field(p, "itemId")?.into()),
                    serde_json::from_value(p["changes"].clone())?,
                );
                Ok(None)
            }
            "item/started" => {
                let status = match field(item, "type")? {
                    "fileChange" => {
                        self.patches.insert(
                            (field(p, "threadId")?.into(), field(item, "id")?.into()),
                            serde_json::from_value(item["changes"].clone())?,
                        );
                        "Editing files…".into()
                    }
                    "commandExecution" if current(&p["turnId"]) => {
                        return Ok(Some(Update::CommandStarted {
                            item_id: field(item, "id")?.into(),
                            command: field(item, "command")?.into(),
                        }));
                    }
                    "mcpToolCall" => format!(
                        "Calling {}.{}",
                        field(item, "server")?,
                        field(item, "tool")?
                    ),
                    "webSearch" => "Searching the web…".into(),
                    "collabAgentToolCall" => format!("Agent · {}", field(item, "tool")?),
                    _ => return Ok(None),
                };
                Ok(current(&p["turnId"]).then_some(Update::Status(status)))
            }
            "item/completed" => {
                match field(item, "type")? {
                    "commandExecution" if current(&p["turnId"]) => {
                        return Ok(Some(Update::CommandFinished {
                            item_id: field(item, "id")?.into(),
                        }));
                    }
                    "agentMessage" if current(&p["turnId"]) => {
                        self.answer = Some(field(item, "text")?.into())
                    }
                    "fileChange" => {
                        self.patches
                            .remove(&(field(p, "threadId")?.into(), field(item, "id")?.into()));
                    }
                    _ => {}
                }
                Ok(None)
            }
            "error" if current(&p["turnId"]) => {
                let message = field(&p["error"], "message")?.to_owned();
                if p["willRetry"] == true {
                    Ok(Some(Update::Status(message)))
                } else {
                    Ok(Some(Update::Finished(Err(anyhow::Error::msg(message)))))
                }
            }
            "turn/completed" if current(&turn["id"]) => {
                let answer = match field(turn, "status")? {
                    "completed" => self.answer.take().context("The model returned no text."),
                    status => Err(anyhow::Error::msg(
                        turn["error"]["message"]
                            .as_str()
                            .map_or_else(|| format!("Turn {status}."), str::to_owned),
                    )),
                };
                Ok(Some(Update::Finished(answer)))
            }
            _ => Ok(None),
        }
    }
}

fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str> {
    value[name]
        .as_str()
        .with_context(|| format!("Expected string field {name} from Codex"))
}
