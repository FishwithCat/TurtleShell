//! Restore a native Codex thread. Its saved turns are for display and for
//! future provider switches only. Sending them again would duplicate context.
use std::path::Path;

use super::*;

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SavedChat {
    pub id: String,
    pub name: Option<String>,
    #[serde(default)]
    pub preview: String,
    pub updated_at: Option<u64>,
    pub model: Option<String>,
    pub model_provider: Option<String>,
    reasoning_effort: Option<String>,
    cwd: PathBuf,
    history_mode: Option<String>,
    #[serde(default)]
    ephemeral: bool,
}

impl SavedChat {
    pub async fn list(cwd: PathBuf, current: Option<String>) -> Result<Vec<Self>> {
        let mut client = Client::start(&cwd, true).await?;
        Self::list_with(&mut client, &cwd, current.as_deref()).await
    }

    async fn list_with(
        client: &mut Client,
        cwd: &Path,
        current: Option<&str>,
    ) -> Result<Vec<Self>> {
        let mut chats = Vec::new();
        let mut params = json!({
            "cwd":cwd, "archived":false, "modelProviders":[],
            "sourceKinds":["cli","vscode","appServer"], "sortKey":"updated_at",
            "sortDirection":"desc", "limit":100
        });
        loop {
            for row in page(client, "thread/list", &mut params).await? {
                let chat: Self = serde_json::from_value(row).context("Invalid chat from Codex")?;
                if !chat.ephemeral && chat.cwd == cwd && Some(chat.id.as_str()) != current {
                    chats.push(chat);
                }
            }
            if params["cursor"].is_null() {
                return Ok(chats);
            }
        }
    }

    pub async fn resume(
        &self,
        cwd: &Path,
        warmup: Option<Warmup>,
        permissions: Option<Permissions>,
        key: Option<&Secret>,
    ) -> Result<(Session, Vec<Update>)> {
        ensure!(self.cwd == cwd, "This chat belongs to another directory.");
        let client = Client::for_chat(cwd, warmup).await?;
        self.resume_with(client, permissions, key).await
    }

    async fn resume_with(
        &self,
        client: Client,
        permissions: Option<Permissions>,
        key: Option<&Secret>,
    ) -> Result<(Session, Vec<Update>)> {
        let info = SessionInfo {
            cwd: self.cwd.clone(),
            model: self.model.clone().unwrap_or_default(),
            provider: self.model_provider.clone(),
            effort: self.reasoning_effort.clone(),
            permissions,
        };
        Session::connect(client, &info, Open::Resume(self), key).await
    }

    pub(super) fn paginated(&self) -> bool {
        self.history_mode.as_deref() == Some("paginated")
    }

    pub(super) async fn restore(
        &self,
        session: &mut Session,
        response: Value,
    ) -> Result<Vec<Update>> {
        ensure!(
            session.thread.id == self.id,
            "Codex returned a different chat."
        );
        ensure!(
            session.info().cwd == self.cwd
                && response["thread"]["cwd"]
                    .as_str()
                    .is_none_or(|dir| Path::new(dir) == self.cwd),
            "Codex resumed a chat in another directory."
        );
        let mut updates = Vec::new();
        if !self.paginated() {
            let turns = response["thread"]["turns"]
                .as_array()
                .context("Missing saved turns from Codex")?;
            session.restore_turns(turns, &mut updates)?;
            return Ok(updates);
        }

        // Discard each page's raw tool output and image bytes before reading the next.
        let mut params = json!({
            "threadId": self.id, "sortDirection":"asc", "itemsView":"full", "limit":50
        });
        loop {
            let turns = page(&mut session.client, "thread/turns/list", &mut params).await?;
            session.restore_turns(&turns, &mut updates)?;
            if params["cursor"].is_null() {
                return Ok(updates);
            }
        }
    }
}

async fn page(client: &mut Client, method: &str, params: &mut Value) -> Result<Vec<Value>> {
    let mut response = client.call(method, params.clone()).await?;
    let cursor = &response["nextCursor"];
    ensure!(
        cursor.is_null() || (cursor.is_string() && cursor != &params["cursor"]),
        "Invalid {method} cursor from Codex"
    );
    params["cursor"] = cursor.clone();
    let data = response["data"]
        .as_array_mut()
        .with_context(|| format!("Invalid {method} response from Codex"))?;
    Ok(std::mem::take(data))
}

impl Session {
    pub fn thread_id(&self) -> &str {
        &self.thread.id
    }

    pub fn permission_override(&self) -> Option<Permissions> {
        self.permission_override
    }

    fn restore_turns(&mut self, turns: &[Value], updates: &mut Vec<Update>) -> Result<()> {
        for turn in turns {
            let mut first = true;
            for item in turn["items"]
                .as_array()
                .context("Missing saved chat items")?
            {
                if item["type"] == "userMessage" {
                    let text = user_text(item)?;
                    if first {
                        self.history.begin(text.clone());
                        first = false;
                    } else {
                        self.history.steer(text.clone());
                    }
                    updates.push(Update::UserMessage(text));
                } else if let Some(update) = self.completed_item(item)? {
                    updates.push(update);
                }
            }
            let answer = self.answer.take();
            let status = field(turn, "status")?;
            ensure!(
                status != "inProgress",
                "This chat still has an active turn."
            );
            let result = if status == "completed" {
                if !first && let Some(text) = &answer {
                    self.history.finish(text);
                }
                Ok(String::new())
            } else {
                Err(anyhow::Error::msg(
                    turn["error"]["message"]
                        .as_str()
                        .map_or_else(|| format!("Turn {status}."), str::to_owned),
                ))
            };
            // Item ids may repeat across turns.
            updates.push(Update::Finished(result));
        }
        Ok(())
    }
}

fn user_text(item: &Value) -> Result<String> {
    let mut text = String::new();
    for part in item["content"]
        .as_array()
        .context("Missing user message content")?
    {
        text.push_str(match part["type"].as_str() {
            Some("text") => field(part, "text")?,
            Some("image" | "localImage") => "[Image]",
            Some("audio" | "localAudio") => "[Audio]",
            Some("skill" | "mention") => field(part, "name")?,
            _ => continue,
        });
    }
    Ok(text)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::session::tests::{client, requests};

    #[tokio::test]
    async fn lists_only_other_persistent_chats_here_and_resumes_without_replaying() {
        let dir = tempfile::tempdir().unwrap();
        let mut client = client(&dir, r#"
receive
echo '{"id":2,"result":{"data":[{"id":"current","cwd":"/work"},{"id":"other","cwd":"/elsewhere"},{"id":"temp","cwd":"/work","ephemeral":true}],"nextCursor":"next"}}'
receive
echo '{"id":3,"result":{"data":[{"id":"saved","cwd":"/work","modelProvider":"openai","model":"gpt","reasoningEffort":"high","historyMode":"paginated"}]}}'
receive
echo '{"id":4,"result":{"thread":{"id":"saved","turns":[]},"cwd":"/work","modelProvider":"openai","model":"gpt","reasoningEffort":"high"}}'
receive
echo '{"id":5,"result":{"data":[{"status":"completed","items":[{"type":"userMessage","content":[{"type":"text","text":"first"},{"type":"image","url":"secret"}]},{"type":"agentMessage","id":"a","text":"thinking aloud"},{"type":"commandExecution","id":"c","command":"pwd","aggregatedOutput":"secret","status":"completed","exitCode":0},{"type":"userMessage","content":[{"type":"text","text":"follow-up"}]},{"type":"reasoning","text":"secret"},{"type":"agentMessage","id":"b","text":"done"}]}],"nextCursor":"more"}}'
receive
echo '{"id":6,"result":{"data":[{"status":"interrupted","items":[{"type":"userMessage","content":[{"type":"text","text":"unfinished"}]}]}]}}'
receive
echo '{"id":7,"result":{}}'
receive
echo '{"id":8,"result":{"turn":{"id":"next-turn"}}}'
"#).await;
        let chats = SavedChat::list_with(&mut client, Path::new("/work"), Some("current"))
            .await
            .unwrap();
        assert_eq!(chats.len(), 1);
        let (mut session, updates) = chats[0]
            .resume_with(client, Some(Permissions::ReadOnly), None)
            .await
            .unwrap();
        assert_eq!(session.permission_override(), Some(Permissions::ReadOnly));
        assert!(matches!(&updates[..], [
            Update::UserMessage(text),
            Update::AgentMessage { .. },
            Update::Activity { state: ActivityState::Exit(0), .. },
            Update::UserMessage(_),
            Update::AgentMessage { .. },
            Update::Finished(Ok(_)),
            Update::UserMessage(_),
            Update::Finished(Err(_)),
        ] if text == "first[Image]"));
        let replay = session.history.items();
        assert_eq!(replay.len(), 3);
        assert_eq!(replay[1]["content"][0]["text"], "follow-up");
        let replay = json!(replay).to_string();
        assert!(replay.contains("exit 0") && replay.contains("done"));
        assert!(
            !replay.contains("secret")
                && !replay.contains("unfinished")
                && !replay.contains("thinking aloud")
        );
        session.start_turn("continue".into()).await.unwrap();
        session.shutdown().await.unwrap();

        let r = requests(&dir);
        assert_eq!(r[2]["method"], "thread/list");
        assert_eq!(r[2]["params"]["cwd"], "/work");
        assert_eq!(r[3]["params"]["cursor"], "next");
        assert_eq!(r[4]["method"], "thread/resume");
        assert_eq!(
            r[4]["params"],
            json!({"threadId":"saved","modelProvider":"openai","model":"gpt","config":{"model_reasoning_effort":"high"},"excludeTurns":true})
        );
        assert_eq!(r[5]["method"], "thread/turns/list");
        assert_eq!(r[5]["params"]["sortDirection"], "asc");
        assert_eq!(r[6]["params"]["cursor"], "more");
        assert_eq!(r[7]["method"], "thread/settings/update");
        assert_eq!(r[8]["method"], "turn/start");
        assert_eq!(r[8]["params"]["threadId"], "saved");
        assert!(!json!(r).to_string().contains("first"));
    }

    #[tokio::test]
    async fn legacy_resume_reads_inline_turns_and_checks_the_target() {
        let saved: SavedChat = serde_json::from_value(json!({"id":"saved","cwd":"/work"})).unwrap();
        for (id, cwd) in [
            ("saved", "/work"),
            ("wrong", "/work"),
            ("saved", "/different"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let response = json!({"id":2,"result":{"model":"demo","cwd":cwd,"thread":{"id":id,"turns":[
                {"status":"completed","items":[{"type":"agentMessage","text":"old reply"}]}
            ]}}});
            let client = client(&dir, &format!("receive\necho '{response}'")).await;
            let result = saved.resume_with(client, None, None).await;
            if id == "saved" && cwd == "/work" {
                let (session, updates) = result.unwrap();
                assert!(
                    matches!(&updates[0], Update::AgentMessage {text, ..} if text == "old reply")
                );
                assert_eq!(session.permission_override(), None);
                session.shutdown().await.unwrap();
            } else {
                assert!(result.is_err());
            }
        }
    }
}
