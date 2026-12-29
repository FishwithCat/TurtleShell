use std::{collections::HashMap, path::PathBuf};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    credentials::Secret,
    prompt::{FileUpdateChange, Prompt, Reply},
    rpc::{Client, RequestId, Warmup},
};

mod deepseek;
pub use deepseek::MissingKey;
mod history;
mod resume;
pub use resume::SavedChat;
#[cfg(all(test, unix))]
pub(crate) mod tests;
use history::History;

pub enum Input<'a> {
    Text(String),
    Image(&'a [u8]),
}

pub enum Update {
    UserMessage(String),
    Delta {
        item_id: String,
        text: String,
    },
    AgentMessage {
        item_id: Option<String>,
        text: String,
    },
    Activity {
        item_id: String,
        activity: Activity,
        state: ActivityState,
    },
    Status(String),
    Prompt(Prompt),
    Resolved(RequestId),
    Finished(Result<String>),
}

pub enum Activity {
    Command(String),
    Tool(String),
    File(&'static str, String),
    GeneratedImage(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ActivityState {
    Running,
    Completed,
    Failed,
    Declined,
    Interrupted,
    Exit(i64),
}

fn activity(item: &Value, completed: bool) -> Option<Update> {
    let kind = item["type"].as_str()?;
    let detail = |name: &str, value: &Value| match value.as_str().filter(|s| !s.is_empty()) {
        Some(text) => format!("{name} · {text}"),
        None => name.to_owned(),
    };
    let file = |name: &'static str, value: &Value| match value.as_str().filter(|s| !s.is_empty()) {
        Some(path) => Activity::File(name, path.into()),
        None => Activity::Tool(name.into()),
    };
    let state = if !completed {
        ActivityState::Running
    } else {
        match item["status"].as_str() {
            Some("declined") => ActivityState::Declined,
            Some("interrupted" | "cancelled") => ActivityState::Interrupted,
            _ if kind == "commandExecution"
                && let Some(code) = item["exitCode"].as_i64() =>
            {
                ActivityState::Exit(code)
            }
            Some("failed") => ActivityState::Failed,
            _ if item["success"] == false || !item["failure"].is_null() => ActivityState::Failed,
            _ => ActivityState::Completed,
        }
    };
    // Keep raw arguments, command output and tool results out of the transcript.
    let activity = match kind {
        "commandExecution" => {
            Activity::Command(item["command"].as_str().unwrap_or("Shell command").into())
        }
        "mcpToolCall" => Activity::Tool(match (item["server"].as_str(), item["tool"].as_str()) {
            (Some(server), Some(tool)) => format!("{server}.{tool}"),
            _ => "MCP tool".into(),
        }),
        "dynamicToolCall" => Activity::Tool(detail("Tool", &item["tool"])),
        "collabAgentToolCall" => Activity::Tool(detail("Agent", &item["tool"])),
        "webSearch" => Activity::Tool(detail("Web search", &item["query"])),
        "fileChange" => file("Edit files", &item["changes"][0]["path"]),
        "imageView" => file("View image", &item["path"]),
        "imageGeneration" => match item["savedPath"].as_str() {
            Some(path) if state == ActivityState::Completed && !path.is_empty() => {
                Activity::GeneratedImage(path.into())
            }
            _ => Activity::Tool("Generate image".into()),
        },
        _ => return None,
    };
    Some(Update::Activity {
        item_id: item["id"].as_str()?.into(),
        activity,
        state,
    })
}

#[derive(Clone, PartialEq)]
pub struct SessionInfo {
    pub model: String,
    pub effort: Option<String>,
    pub provider: Option<String>,
    pub cwd: PathBuf,
    pub permissions: Option<Permissions>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Permissions {
    ReadOnly,
    #[value(alias = "workspace-write")]
    Workspace,
    AllowAll,
}

impl Permissions {
    fn from_policy(sandbox: &Value, approval: &Value) -> Option<Self> {
        match sandbox["type"].as_str()? {
            "readOnly" if sandbox["networkAccess"] != true => Some(Self::ReadOnly),
            "workspaceWrite" if sandbox["networkAccess"] != true => Some(Self::Workspace),
            "dangerFullAccess" if approval == "never" => Some(Self::AllowAll),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Selection {
    pub provider: Option<String>,
    pub model: String,
    pub effort: Option<String>,
}

#[derive(Clone, Default, Deserialize)]
pub struct Model {
    #[serde(skip)]
    pub provider: Option<String>,
    #[serde(rename = "model", alias = "slug")]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    hidden: bool,
    #[serde(
        rename = "supportedReasoningEfforts",
        alias = "supported_reasoning_levels",
        default
    )]
    pub efforts: Vec<Effort>,
    #[serde(rename = "defaultReasoningEffort", alias = "default_reasoning_level")]
    pub default_effort: Option<String>,
}

#[derive(Clone, Deserialize)]
pub struct Effort {
    #[serde(rename = "reasoningEffort", alias = "effort")]
    pub name: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelPage {
    data: Vec<Model>,
    next_cursor: Option<String>,
}

impl Model {
    pub fn current(info: &SessionInfo) -> Self {
        Self {
            name: info.model.clone(),
            provider: info.provider.clone(),
            efforts: info
                .effort
                .iter()
                .map(|level| Effort {
                    name: level.clone(),
                    description: String::new(),
                })
                .collect(),
            ..Self::default()
        }
    }

    pub fn picker_models(mut models: Vec<Self>, provider: Option<&str>) -> Vec<Self> {
        if provider == Some(deepseek::ID) {
            // A custom provider without a catalog can get Codex's bundled GPT list.
            models.retain(|m| m.name.starts_with("deepseek-"));
        } else if provider.is_none() {
            // Before thread/start, these slugs use the same routing as -m.
            models.retain(|m| !deepseek::is_model(&m.name));
        }
        for model in &mut models {
            model.provider = provider.map(str::to_owned);
        }
        for model in deepseek::models() {
            if !models
                .iter()
                .any(|m| m.provider == model.provider && m.name == model.name)
            {
                models.push(model);
            }
        }
        models
    }
}

#[derive(Clone, Copy)]
enum Open<'a> {
    Prompt,
    Chat,
    Resume(&'a SavedChat),
}

struct Thread {
    ephemeral: bool,
    id: String,
    info: SessionInfo,
    deepseek: Option<deepseek::Setup>,
}

pub struct Session {
    client: Client,
    thread: Thread,
    default_provider: Option<String>,
    // Only replay explicit selections. Inherited profiles may have additional restrictions.
    permission_override: Option<Permissions>,
    history: History,
    answer: Option<String>,
    patches: HashMap<(String, String), Vec<FileUpdateChange>>,
}

impl Session {
    pub async fn start(
        cwd: PathBuf,
        model: Option<String>,
        effort: Option<String>,
        permissions: Option<Permissions>,
        interactive: bool,
        input: Option<&Secret>,
    ) -> Result<Self> {
        // Let Codex inherit the working directory. An explicit thread/start cwd can grant trust.
        let client = Client::start(&cwd, interactive).await?;
        let info = SessionInfo::initial(cwd, model, effort, permissions);
        Ok(Self::connect(client, &info, Open::Prompt, input).await?.0)
    }

    async fn connect(
        mut client: Client,
        info: &SessionInfo,
        mode: Open<'_>,
        input: Option<&Secret>,
    ) -> Result<(Self, Vec<Update>)> {
        let (thread, replacement, response) = Thread::open(
            &mut client,
            info.cwd.clone(),
            &info.selection(),
            mode,
            input,
        )
        .await?;
        if let Some(next) = replacement {
            let _ = std::mem::replace(&mut client, next).shutdown().await;
        }
        let default_provider = match &thread.deepseek {
            Some(setup) => Some(setup.default_provider.clone()),
            None => thread.info.provider.clone(),
        };
        let mut session = Self {
            client,
            thread,
            default_provider,
            permission_override: None,
            history: History::default(),
            answer: None,
            patches: HashMap::new(),
        };
        let updates = match mode {
            Open::Resume(saved) => saved.restore(&mut session, response).await?,
            _ => {
                session.prepare_model(info.effort.as_deref(), input).await?;
                Vec::new()
            }
        };
        if let Some(permissions) = info.permissions {
            session.set_permissions(permissions).await?;
        }
        Ok((session, updates))
    }

    async fn prepare_model(&mut self, effort: Option<&str>, input: Option<&Secret>) -> Result<()> {
        // Without -m we only learn the configured provider from thread/start.
        // Apply the same credential lookup before sending the first message.
        if self.thread.needs_deepseek_setup(&self.info().model) {
            let mut selected = self.info().selection();
            if effort.is_some() {
                selected.effort = effort.map(str::to_owned);
            }
            self.replace_thread(selected, input, false).await?;
        }
        // Codex accepts arbitrary effort strings at thread creation. Check known models
        // before sending a prompt, without restricting unlisted custom models.
        if let Some(level) = effort
            && let Some(model) = self
                .active_models()
                .await?
                .iter()
                .find(|m| m.name == self.info().model)
        {
            ensure!(
                model.efforts.iter().any(|e| e.name == level),
                "Unsupported reasoning effort '{level}' for {}. Use /model in chat to see available levels.",
                model.name,
            );
        }
        Ok(())
    }

    pub fn info(&self) -> &SessionInfo {
        &self.thread.info
    }

    pub async fn set_permissions(&mut self, permissions: Permissions) -> Result<()> {
        self.thread
            .set_permissions(&mut self.client, permissions)
            .await?;
        self.permission_override = Some(permissions);
        Ok(())
    }

    async fn active_models(&mut self) -> Result<Vec<Model>> {
        if self.thread.deepseek.is_some() {
            return Ok(deepseek::models().collect());
        }
        Self::default_models(&mut self.client, self.default_provider.as_deref()).await
    }

    async fn default_models(client: &mut Client, provider: Option<&str>) -> Result<Vec<Model>> {
        let mut models = Vec::new();
        let mut params = json!({});
        if let Some(provider) = provider {
            params["modelProvider"] = provider.into();
        }
        loop {
            let page: ModelPage =
                serde_json::from_value(client.call("model/list", params.clone()).await?)
                    .context("Invalid model list from Codex")?;
            models.extend(
                page.data
                    .into_iter()
                    .filter(|m| !m.hidden && !m.name.is_empty()),
            );
            let Some(cursor) = page.next_cursor else {
                return Ok(models);
            };
            params["cursor"] = cursor.into();
        }
    }

    pub fn default_provider(&self) -> Option<&str> {
        self.default_provider.as_deref()
    }

    // A separate client lets closing the picker cancel a slow refresh without
    // leaving an outstanding RPC on the chat connection.
    pub async fn fetch_models(cwd: PathBuf, provider: Option<String>) -> Result<Vec<Model>> {
        let mut client = Client::start(&cwd, true).await?;
        Self::default_models(&mut client, provider.as_deref()).await
    }

    pub async fn set_model(&mut self, selection: Selection, input: Option<&Secret>) -> Result<()> {
        if self.needs_new_thread(&selection) {
            return self.replace_thread(selection, input, true).await;
        }
        let Selection { model, effort, .. } = selection;
        let mut params = json!({"threadId": self.thread.id, "model": model});
        if let Some(level) = effort.as_deref() {
            params["effort"] = level.into();
        }
        self.client.call("thread/settings/update", params).await?;
        self.thread.info.model = model;
        self.thread.info.effort = effort;
        Ok(())
    }

    fn needs_new_thread(&self, selection: &Selection) -> bool {
        selection.provider != self.thread.info.provider
            || self.thread.needs_deepseek_setup(&selection.model)
    }

    pub fn will_summarize(&self, selection: &Selection) -> bool {
        self.needs_new_thread(selection) && self.history.needs_summary()
    }

    pub async fn new_chat(&mut self, selection: Selection, input: Option<&Secret>) -> Result<()> {
        self.replace_thread(selection, input, false).await?;
        self.history = History::default();
        Ok(())
    }

    async fn replace_thread(
        &mut self,
        selection: Selection,
        input: Option<&Secret>,
        replay: bool,
    ) -> Result<()> {
        let mode = if self.thread.ephemeral {
            Open::Prompt
        } else {
            Open::Chat
        };
        let (mut candidate, mut replacement, _) = Thread::open(
            &mut self.client,
            self.thread.info.cwd.clone(),
            &selection,
            mode,
            input,
        )
        .await?;

        let target = replacement.as_mut().unwrap_or(&mut self.client);
        if let Some(mode) = self.permission_override
            && let Err(error) = candidate.set_permissions(target, mode).await
        {
            candidate.unsubscribe(target).await;
            return Err(error);
        }

        if replay && self.history.needs_summary() {
            let input = self.history.summary_input();
            let summary = self.thread.summarize(&mut self.client, input).await.ok();
            self.history.save_summary(summary);
        }

        let target = replacement.as_mut().unwrap_or(&mut self.client);
        if replay
            && !self.history.is_empty()
            && let Err(err) = target
                .call(
                    "thread/inject_items",
                    json!({
                        "threadId":candidate.id, "items":self.history.items()
                    }),
                )
                .await
        {
            candidate.unsubscribe(target).await;
            return Err(err);
        }
        let previous = std::mem::replace(&mut self.thread, candidate);
        self.patches.clear();
        self.answer = None;
        if let Some(next) = replacement {
            let _ = std::mem::replace(&mut self.client, next).shutdown().await;
        } else {
            previous.unsubscribe(&mut self.client).await;
        }
        Ok(())
    }

    pub async fn shutdown(self) -> Result<()> {
        self.client.shutdown().await
    }

    pub async fn start_turn(&mut self, text: String) -> Result<String> {
        self.start_turn_with_inputs(vec![Input::Text(text)]).await
    }

    pub async fn start_turn_with_inputs(&mut self, parts: Vec<Input<'_>>) -> Result<String> {
        let (params, history) = self.turn_input(parts)?;
        let response = self.client.call("turn/start", params).await?;
        let id = field(&response["turn"], "id")?.to_owned();
        self.answer = None;
        self.history.begin(history);
        Ok(id)
    }

    pub async fn steer(&mut self, turn_id: &str, parts: Vec<Input<'_>>) -> Result<()> {
        let (mut params, history) = self.turn_input(parts)?;
        // The turn may have ended while Enter was waiting in the terminal queue.
        params["expectedTurnId"] = turn_id.into();
        let response = self.client.call("turn/steer", params).await?;
        ensure!(
            field(&response, "turnId")? == turn_id,
            "Codex acknowledged a different turn for the follow-up."
        );
        self.history.steer(history);
        Ok(())
    }

    fn turn_input(&self, parts: Vec<Input<'_>>) -> Result<(Value, String)> {
        let mut input = Vec::with_capacity(parts.len());
        let mut history = String::new();
        for part in parts {
            match part {
                Input::Text(text) => {
                    history.push_str(&text);
                    input.push(json!({"type":"text","text":text,"text_elements":[]}));
                }
                Input::Image(png) => {
                    ensure!(
                        self.thread.deepseek.is_none()
                            || deepseek::input_modalities(&self.info().model).contains(&"image"),
                        "{} accepts text only. Press Ctrl+P to switch to {} for images.",
                        self.info().model,
                        deepseek::FLASH
                    );
                    // Portable history may be replayed to a different provider.
                    history.push_str("[Image]");
                    let mut url = String::from("data:image/png;base64,");
                    STANDARD.encode_string(png, &mut url);
                    let mut image = json!({"type":"image"});
                    image["url"] = url.into();
                    input.push(image);
                }
            }
        }
        let mut params = json!({"threadId": self.thread.id});
        params["input"] = Value::Array(input);
        Ok((params, history))
    }

    pub async fn interrupt(&mut self, turn_id: &str) -> Result<()> {
        self.client
            .call(
                "turn/interrupt",
                json!({
                    "threadId": self.thread.id, "turnId": turn_id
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

    fn completed_item(&mut self, item: &Value) -> Result<Option<Update>> {
        self.history.tool(item);
        if item["type"] == "agentMessage" {
            // Single-prompt output and replay use only the final answer.
            let text = field(item, "text")?.to_owned();
            self.answer = Some(text.clone());
            return Ok(Some(Update::AgentMessage {
                item_id: item["id"].as_str().map(str::to_owned),
                text,
            }));
        }
        let update = activity(item, true);
        // An image-only turn may have no agent message. A later text answer wins.
        if let Some(Update::Activity {
            activity: Activity::GeneratedImage(path),
            state: ActivityState::Completed,
            ..
        }) = &update
        {
            self.answer.get_or_insert_with(|| path.clone());
        }
        Ok(update)
    }

    fn notification(
        &mut self,
        method: &str,
        p: &Value,
        turn_id: Option<&str>,
    ) -> Result<Option<Update>> {
        let current =
            |id: &Value| p["threadId"] == self.thread.id && turn_id.is_some_and(|turn| id == turn);
        let item = &p["item"];
        let turn = &p["turn"];
        if current(&p["turnId"]) {
            self.history.observe(method, item);
        }
        match method {
            "thread/settings/updated" if p["threadId"] == self.thread.id => {
                let settings = &p["threadSettings"];
                if let Some(sandbox) = settings.get("sandboxPolicy") {
                    self.thread.info.permissions =
                        Permissions::from_policy(sandbox, &settings["approvalPolicy"]);
                }
                self.thread.info.model = field(settings, "model")?.to_owned();
                self.thread.info.effort = settings["effort"].as_str().map(str::to_owned);
                Ok(None)
            }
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
            "item/started" | "item/completed" => {
                let completed = method == "item/completed";
                // Approval requests may concern a child thread, even though its
                // activity must not appear in the current chat.
                if item["type"] == "fileChange" {
                    let key = (field(p, "threadId")?.into(), field(item, "id")?.into());
                    if completed {
                        self.patches.remove(&key);
                    } else {
                        self.patches
                            .insert(key, serde_json::from_value(item["changes"].clone())?);
                    }
                }
                if !current(&p["turnId"]) {
                    return Ok(None);
                }
                if completed {
                    self.completed_item(item)
                } else {
                    Ok(activity(item, false))
                }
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
                if let Ok(text) = &answer {
                    self.history.finish(text);
                }
                Ok(Some(Update::Finished(answer)))
            }
            _ => Ok(None),
        }
    }
}

impl SessionInfo {
    pub fn initial(
        cwd: PathBuf,
        model: Option<String>,
        effort: Option<String>,
        permissions: Option<Permissions>,
    ) -> Self {
        let provider = model
            .as_deref()
            .is_some_and(deepseek::is_model)
            .then(|| deepseek::ID.to_owned());
        // An empty name stands for the inherited model until thread/start resolves it.
        Self {
            cwd,
            model: model.unwrap_or_default(),
            provider,
            effort,
            permissions,
        }
    }

    pub async fn start(&self, warmup: Option<Warmup>, key: Option<&Secret>) -> Result<Session> {
        let client = Client::for_chat(&self.cwd, warmup).await?;
        Ok(Session::connect(client, self, Open::Chat, key).await?.0)
    }

    pub fn selection(&self) -> Selection {
        Selection {
            provider: self.provider.clone(),
            model: self.model.clone(),
            effort: self.effort.clone(),
        }
    }
}

impl Thread {
    async fn set_permissions(&mut self, client: &mut Client, mode: Permissions) -> Result<()> {
        let (sandbox, approval) = match mode {
            Permissions::ReadOnly => ("readOnly", "never"),
            Permissions::Workspace => ("workspaceWrite", "on-request"),
            Permissions::AllowAll => ("dangerFullAccess", "never"),
        };
        let params = json!({
            "threadId": self.id,
            "sandboxPolicy": {"type": sandbox},
            "approvalPolicy": approval,
        });
        client.call("thread/settings/update", params).await?;
        self.info.permissions = Some(mode);
        Ok(())
    }

    fn needs_deepseek_setup(&self, model: &str) -> bool {
        self.deepseek.is_none()
            && self.info.provider.as_deref() == Some(deepseek::ID)
            && deepseek::is_model(model)
    }

    async fn open(
        client: &mut Client,
        cwd: PathBuf,
        selection: &Selection,
        mode: Open<'_>,
        input: Option<&Secret>,
    ) -> Result<(Self, Option<Client>, Value)> {
        let provider = selection.provider.as_deref();
        let model = (!selection.model.is_empty()).then_some(selection.model.as_str());
        let effort = selection.effort.as_deref();
        let ephemeral = matches!(mode, Open::Prompt);
        let (method, mut params) = match mode {
            Open::Resume(saved) => (
                "thread/resume",
                json!({"threadId":saved.id,"excludeTurns":saved.paginated()}),
            ),
            _ => {
                let mut params = json!({"ephemeral":ephemeral});
                if client.interactive {
                    params["experimentalRawEvents"] = true.into();
                }
                ("thread/start", params)
            }
        };
        if let Some(id) = provider {
            params["modelProvider"] = id.into();
        }
        if let Some(model) = model {
            params["model"] = model.into();
        }
        if let Some(level) = effort {
            params["config"] = json!({"model_reasoning_effort": level});
        }
        let (deepseek, mut replacement) = if provider == Some(deepseek::ID) {
            let (setup, replacement) = deepseek::Setup::load(client, &cwd, input).await?;
            setup.configure(&mut params);
            (Some(setup), replacement)
        } else {
            (None, None)
        };
        let client = replacement.as_mut().unwrap_or(client);
        let response = client.call(method, params).await?;
        let thread_id = field(&response["thread"], "id")?.to_owned();
        let info = SessionInfo {
            permissions: Permissions::from_policy(
                &response["sandbox"],
                &response["approvalPolicy"],
            ),
            cwd: response["cwd"].as_str().map(PathBuf::from).unwrap_or(cwd),
            model: field(&response, "model")?.into(),
            effort: response["reasoningEffort"].as_str().map(str::to_owned),
            provider: response["modelProvider"]
                .as_str()
                .or_else(|| response["thread"]["modelProvider"].as_str())
                .map(str::to_owned),
        };
        let thread = Self {
            ephemeral,
            id: thread_id,
            info,
            deepseek,
        };
        if provider.is_some()
            && (thread.info.provider.as_deref() != provider
                || model.is_some_and(|m| m != thread.info.model))
        {
            thread.unsubscribe(client).await;
            anyhow::bail!("Codex did not select the requested provider and model.");
        }
        Ok((thread, replacement, response))
    }

    // Use Codex's tool-free compaction operation on an isolated copy of just
    // the older turns. A failed switch must never compact the live thread.
    async fn summarize(&self, client: &mut Client, items: Vec<Value>) -> Result<String> {
        let mut params = json!({
            "ephemeral":true, "experimentalRawEvents":true,
            "model":self.info.model, "modelProvider":self.info.provider,
            "config":{"compact_prompt":"Summarize the prior conversation for another coding assistant. Preserve user goals, constraints, decisions, file paths, progress, tests and open questions. Use the user's language. Omit secrets and raw tool data. Do not perform the task. Keep it under 1500 words."}
        });
        if let Some(setup) = &self.deepseek {
            setup.configure(&mut params);
        }
        let response = client.call("thread/start", params).await?;
        let id = field(&response["thread"], "id")?;
        let result = async {
            let provider = response["modelProvider"]
                .as_str()
                .or_else(|| response["thread"]["modelProvider"].as_str());
            ensure!(
                provider == self.info.provider.as_deref() && response["model"] == self.info.model,
                "Unexpected compaction provider or model"
            );
            client
                .call("thread/inject_items", json!({"threadId":id, "items":items}))
                .await?;
            client
                .call("thread/compact/start", json!({"threadId":id}))
                .await?;
            let mut capture = history::Capture::default();
            tokio::time::timeout(std::time::Duration::from_secs(45), async {
                loop {
                    let event = client.next_for_thread(id).await?;
                    let method = field(&event, "method")?;
                    if let Some(text) = capture.observe(method, &event["params"]["item"]) {
                        return Ok(text);
                    }
                    ensure!(
                        method != "turn/completed" && method != "error",
                        "No readable summary"
                    );
                }
            })
            .await?
        }
        .await;
        let _ = client
            .call("thread/unsubscribe", json!({"threadId":id}))
            .await;
        result
    }

    async fn unsubscribe(self, client: &mut Client) {
        // Let Codex unload the unused thread. Failure to clean up must
        // not roll back a successful transfer or mask a replay error.
        let _ = client
            .call("thread/unsubscribe", json!({"threadId":self.id}))
            .await;
    }
}

fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str> {
    value[name]
        .as_str()
        .with_context(|| format!("Expected string field {name} from Codex"))
}
