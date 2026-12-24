use std::{collections::HashMap, path::PathBuf, sync::Arc};

use anyhow::{Context, Result, bail};
use codex_app_server_client::{
    DEFAULT_IN_PROCESS_CHANNEL_CAPACITY, EmbeddedNetworkPolicy, InProcessAppServerClient,
    InProcessClientStartArgs, InProcessServerEvent,
};
use codex_app_server_protocol::{
    ClientRequest, FileUpdateChange, JSONRPCErrorError, RequestId, SandboxPolicy,
    ServerNotification, ThreadItemPayload, ThreadStartParams, ThreadStartResponse,
    TurnInterruptParams, TurnInterruptResponse, TurnStartParams, TurnStartResponse, TurnStatus,
    UserInput, UserVerificationVerifyResponse,
};
use codex_config::LoaderOverrides;
use codex_core::config::{ConfigBuilder, ConfigOverrides};
use codex_core_api::{
    Arg0DispatchPaths, EnvironmentManager, ExecServerRuntimeOptions, SessionSource,
    ThreadStoreConfig, init_state_db,
};
use codex_feedback::CodexFeedback;
use codex_install_context::InstallContext;
use serde_json::json;

use crate::prompt::{Prompt, Reply};

pub fn code_mode_warning() -> Option<String> {
    let host = InstallContext::current().code_mode_host_program();
    (!host.is_file()).then(|| format!(
        "Code mode tools are unavailable. Missing {}. From the TurtleShell repository, run `cargo install --path . --locked` or `cargo build --locked --bins` for a local build.",
        host.display()
    ))
}

pub enum Update {
    Delta { item_id: String, text: String },
    Status(String),
    Prompt(Prompt),
    Resolved(RequestId),
    Finished(Result<String>),
}

pub struct Session {
    client: InProcessAppServerClient,
    thread_id: String,
    request_number: i64,
    pub cwd: PathBuf,
    pub description: String,
    answer: Option<String>,
    patches: HashMap<(String, String), Vec<FileUpdateChange>>,
}

impl Session {
    pub async fn start(
        paths: Arg0DispatchPaths,
        cwd: PathBuf,
        model: Option<String>,
        interactive: bool,
    ) -> Result<Self> {
        // An explicit thread/start cwd can grant trust. Set the loader's default instead.
        let loader_overrides = LoaderOverrides {
            default_cwd: Some(cwd.clone().try_into()?),
            ..Default::default()
        };
        let policy = EmbeddedNetworkPolicy::load(&loader_overrides).await;
        let mut config = ConfigBuilder::default()
            .loader_overrides(loader_overrides.clone())
            .harness_overrides(ConfigOverrides {
                cwd: Some(cwd),
                model: model.clone(),
                ephemeral: Some(true),
                codex_self_exe: paths.codex_self_exe.clone(),
                codex_linux_sandbox_exe: paths.codex_linux_sandbox_exe.clone(),
                ..Default::default()
            })
            .build()
            .await
            .context("Failed to load the Codex configuration")?;
        config.experimental_thread_store = ThreadStoreConfig::InMemory {
            id: "turtleshell".into(),
        };
        policy.activate(&mut config);
        let runtime = ExecServerRuntimeOptions::from_optional_paths(
            paths.codex_self_exe.clone(),
            paths.codex_linux_sandbox_exe.clone(),
        )?;
        #[cfg(target_os = "macos")]
        let runtime =
            runtime.with_allowed_symlinked_codex_home(codex_config::allowed_symlinked_codex_home(
                &config.config_layer_stack,
                &config.codex_home,
            ));
        let environment = EnvironmentManager::from_codex_home(
            config.codex_home.clone(),
            Some(runtime),
            policy.bind(config.http_client_factory()),
        )
        .await?;

        let client = InProcessAppServerClient::start(InProcessClientStartArgs {
            required_human_approval: interactive,
            arg0_paths: paths,
            state_db: init_state_db(&config).await,
            config: Arc::new(config),
            cli_overrides: vec![],
            loader_overrides,
            strict_config: false,
            cloud_config_bundle: Default::default(),
            embedded_network_policy: policy,
            feedback: CodexFeedback::new(),
            log_db: None,
            environment_manager: Arc::new(environment),
            config_warnings: vec![],
            session_source: if interactive {
                SessionSource::Cli
            } else {
                SessionSource::Exec
            },
            enable_codex_api_key_env: true,
            client_name: "turtleshell".into(),
            client_version: env!("CARGO_PKG_VERSION").into(),
            experimental_api: true,
            mcp_server_openai_form_elicitation: true,
            opt_out_notification_methods: vec![],
            channel_capacity: DEFAULT_IN_PROCESS_CHANNEL_CAPACITY,
        })
        .await
        .context("Failed to start the embedded Codex app server")?;

        let result = client
            .request_typed::<ThreadStartResponse>(ClientRequest::ThreadStart {
                request_id: RequestId::Integer(0),
                params: ThreadStartParams {
                    model,
                    ephemeral: Some(true),
                    ..Default::default()
                },
            })
            .await;
        let session = match result {
            Ok(session) => session,
            Err(error) => {
                let _ = client.shutdown().await;
                return Err(error).context("Failed to start the Codex session");
            }
        };
        let profile = session
            .active_permission_profile
            .as_ref()
            .map(|p| p.id.as_str())
            .unwrap_or(match session.sandbox {
                SandboxPolicy::ReadOnly { .. } => "read-only",
                SandboxPolicy::WorkspaceWrite { .. } => "workspace-write",
                SandboxPolicy::DangerFullAccess => "full access",
                SandboxPolicy::ExternalSandbox { .. } => "external sandbox",
            });
        Ok(Self {
            client,
            thread_id: session.thread.id,
            request_number: 0,
            cwd: session.cwd.to_path_buf(),
            description: format!("{} · {profile}", session.model),
            answer: None,
            patches: HashMap::new(),
        })
    }

    pub async fn shutdown(self) -> Result<()> {
        Ok(self.client.shutdown().await?)
    }

    pub async fn start_turn(&mut self, text: String) -> Result<String> {
        self.request_number += 1;
        let response: TurnStartResponse = self
            .client
            .request_typed(ClientRequest::TurnStart {
                request_id: RequestId::Integer(self.request_number),
                params: TurnStartParams {
                    thread_id: self.thread_id.clone(),
                    input: vec![UserInput::Text {
                        text,
                        text_elements: vec![],
                    }],
                    ..Default::default()
                },
            })
            .await?;
        self.answer = None;
        Ok(response.turn.id)
    }

    pub async fn interrupt(&mut self, turn_id: &str) -> Result<()> {
        self.request_number += 1;
        self.client
            .request_typed::<TurnInterruptResponse>(ClientRequest::TurnInterrupt {
                request_id: RequestId::Integer(self.request_number),
                params: TurnInterruptParams {
                    thread_id: self.thread_id.clone(),
                    turn_id: turn_id.into(),
                },
            })
            .await?;
        Ok(())
    }

    pub async fn respond(&mut self, id: RequestId, reply: Reply) -> Result<()> {
        let response = match reply {
            Reply::Send(value) => value,
            Reply::Verify(params) => {
                self.request_number += 1;
                let result = self
                    .client
                    .request_typed::<UserVerificationVerifyResponse>(
                        ClientRequest::UserVerificationVerify {
                            request_id: RequestId::Integer(self.request_number),
                            params,
                        },
                    )
                    .await;
                match result {
                    Ok(verified) => json!({"action":"accept", "content":verified.proof}),
                    Err(_) => json!({"action":"cancel"}),
                }
            }
        };
        Ok(self.client.resolve_server_request(id, response).await?)
    }

    pub async fn next_update(&mut self, turn_id: Option<&str>) -> Result<Update> {
        loop {
            let event = self
                .client
                .next_event()
                .await
                .context("The Codex session closed.")?;
            match event {
                InProcessServerEvent::Lagged { skipped } => bail!("Missed {skipped} Codex events."),
                InProcessServerEvent::ServerRequest(request) => {
                    // Requests may also come from a child agent or an MCP server between turns.
                    let id = request.id().clone();
                    if let Some(prompt) = Prompt::new(*request, &self.patches) {
                        return Ok(Update::Prompt(prompt));
                    }
                    self.client
                        .reject_server_request(
                            id,
                            JSONRPCErrorError {
                                code: -32601,
                                message: "No client handler is registered for this request.".into(),
                                data: None,
                            },
                        )
                        .await?;
                }
                InProcessServerEvent::ServerNotification(notification) => {
                    if let Some(update) = self.notification(*notification, turn_id) {
                        return Ok(update);
                    }
                }
            }
        }
    }

    fn notification(
        &mut self,
        notification: ServerNotification,
        turn_id: Option<&str>,
    ) -> Option<Update> {
        use ServerNotification as N;
        use ThreadItemPayload as Item;
        let current = |thread: &str, turn: &str| thread == self.thread_id && Some(turn) == turn_id;
        match notification {
            N::ServerRequestResolved(event) => Some(Update::Resolved(event.request_id)),
            N::AgentMessageDelta(event) if current(&event.thread_id, &event.turn_id) => {
                Some(Update::Delta {
                    item_id: event.item_id,
                    text: event.delta,
                })
            }
            N::FileChangePatchUpdated(event) => {
                self.patches
                    .insert((event.thread_id, event.item_id), event.changes);
                None
            }
            N::ItemStarted(event) => {
                let active = current(&event.thread_id, &event.turn_id);
                let status = match event.item.payload {
                    Item::FileChange { id, changes, .. } => {
                        self.patches.insert((event.thread_id, id), changes);
                        "Editing files…".into()
                    }
                    Item::CommandExecution { command, .. } => format!("Running {command}"),
                    Item::McpToolCall { server, tool, .. } => format!("Calling {server}.{tool}"),
                    Item::WebSearch(_) => "Searching the web…".into(),
                    Item::CollabAgentToolCall { tool, .. } => format!("Agent · {tool:?}"),
                    _ => return None,
                };
                active.then_some(Update::Status(status))
            }
            N::ItemCompleted(event) => {
                match event.item.payload {
                    Item::AgentMessage { text, .. }
                        if current(&event.thread_id, &event.turn_id) =>
                    {
                        self.answer = Some(text)
                    }
                    Item::FileChange { id, .. } => {
                        self.patches.remove(&(event.thread_id, id));
                    }
                    _ => {}
                }
                None
            }
            N::Error(event) if current(&event.thread_id, &event.turn_id) => {
                if event.will_retry {
                    Some(Update::Status(event.error.message))
                } else {
                    Some(Update::Finished(Err(anyhow::Error::msg(
                        event.error.message,
                    ))))
                }
            }
            N::TurnCompleted(event) if current(&event.thread_id, &event.turn.id) => {
                let answer = match event.turn.status {
                    TurnStatus::Completed => {
                        self.answer.take().context("The model returned no text.")
                    }
                    _ => Err(anyhow::Error::msg(event.turn.error.map_or_else(
                        || format!("Turn {:?}.", event.turn.status),
                        |error| error.message,
                    ))),
                };
                Some(Update::Finished(answer))
            }
            _ => None,
        }
    }
}
