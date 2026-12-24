use std::io::{self, IsTerminal, Read, Write};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use codex_core::config::{ConfigBuilder, ConfigOverrides};
use codex_core::{McpServersDisabled, RestrictRootCapabilities};
use codex_core_api::{
    Arg0DispatchPaths, AskForApproval, AuthManager, CodexAppsToolsCache,
    CodexHomeUserInstructionsProvider, CodexThread, Config, EnvironmentManager, EventMsg,
    ExecServerRuntimeOptions, Feature, ModelCatalogSettings, PermissionProfile, SessionSource,
    StartIfIdleSubmission, StartThreadOptions, ThreadManager, ThreadStoreBuilder,
    ThreadStoreConfig, TurnInputRequest, UserInput, WebSearchMode, arg0_dispatch_or_else,
    build_startup_models, empty_extension_registry, passthrough_image_store,
    resolve_installation_id,
};

mod diff;
mod tui;

#[derive(Parser)]
#[command(
    name = "tsh",
    version,
    about = "Chat with a read-only Codex agent in the current directory"
)]
struct Args {
    #[arg(
        short,
        long,
        help = "Override the model configured in Codex for this run"
    )]
    model: Option<String>,

    #[arg(
        trailing_var_arg = true,
        help = "Run one prompt and exit. Omit to open chat or read a piped prompt"
    )]
    prompt: Vec<String>,
}

fn main() -> Result<()> {
    arg0_dispatch_or_else(run)
}

fn read_prompt(words: &[String], mut stdin: impl Read) -> Result<String> {
    let mut prompt = words.join(" ");
    if words.is_empty() {
        stdin
            .read_to_string(&mut prompt)
            .context("Failed to read the prompt from standard input")?;
    }
    ensure!(!prompt.trim().is_empty(), "The prompt cannot be blank.");
    Ok(prompt)
}

async fn run(paths: Arg0DispatchPaths) -> Result<()> {
    let args = Args::parse();
    let cwd = std::env::current_dir().context("Failed to determine the working directory")?;
    let stdin = io::stdin();
    let prompt = if args.prompt.is_empty() && stdin.is_terminal() {
        ensure!(
            io::stdout().is_terminal(),
            "Chat requires a terminal. Provide a prompt or pipe one into standard input."
        );
        None
    } else {
        Some(read_prompt(&args.prompt, stdin)?)
    };

    let mut config = ConfigBuilder::default()
        .harness_overrides(ConfigOverrides {
            cwd: Some(cwd),
            model: args.model,
            permission_profile: Some(PermissionProfile::read_only()),
            approval_policy: Some(AskForApproval::Never),
            ephemeral: Some(true),
            codex_self_exe: paths.codex_self_exe,
            codex_linux_sandbox_exe: paths.codex_linux_sandbox_exe,
            ..Default::default()
        })
        .build()
        .await
        .context("Failed to load the Codex configuration")?;
    config.experimental_thread_store = ThreadStoreConfig::InMemory {
        id: "turtleshell".into(),
    };
    config.notify = None;
    config.agents_enabled = false;
    config.web_search_mode.set(WebSearchMode::Disabled)?;
    for feature in [
        Feature::CodexHooks,
        Feature::Plugins,
        Feature::Apps,
        Feature::MultiAgentV2,
        Feature::DefaultModeRequestUserInput,
    ] {
        config.features.disable(feature)?;
    }

    let manager = create_manager(&config).await?;
    let mut options = StartThreadOptions::new(config);
    options.thread_extension_init.insert(McpServersDisabled);
    options
        .thread_extension_init
        .insert(RestrictRootCapabilities);
    let session = manager
        .start_thread(options)
        .await
        .context("Failed to start the Codex session")?;

    let result = match prompt {
        Some(prompt) => run_turn(&session.thread, prompt).await.map(Some),
        None => tui::run(&session.thread, &session.session_configured)
            .await
            .map(|()| None),
    };
    let shutdown = session.thread.shutdown_and_wait().await;
    let _ = manager.remove_thread(&session.thread_id).await;
    let answer = result?;
    shutdown.context("Failed to close the Codex session")?;
    if let Some(answer) = answer {
        writeln!(io::stdout().lock(), "{answer}")?;
    }
    Ok(())
}

async fn create_manager(config: &Config) -> Result<ThreadManager> {
    let auth = AuthManager::shared_from_config(config, true).await?;
    let home = &config.codex_home;
    let startup = build_startup_models(
        config,
        auth,
        resolve_installation_id(home).await?,
        Arc::new(ModelCatalogSettings::disk(home.to_path_buf())),
    );
    let paths = ExecServerRuntimeOptions::from_optional_paths(
        config.codex_self_exe.clone(),
        config.codex_linux_sandbox_exe.clone(),
    )?;
    let environment = EnvironmentManager::from_codex_home(
        home.clone(),
        Some(paths),
        config.http_client_factory(),
    )
    .await?;

    Ok(ThreadManager::new(
        config,
        startup,
        CodexAppsToolsCache::default(),
        SessionSource::Exec,
        Arc::new(environment),
        empty_extension_registry(),
        Arc::new(CodexHomeUserInstructionsProvider::new(home.clone())),
        None,
        passthrough_image_store(),
        ThreadStoreBuilder::from_config(config, None).build(),
        None,
        None,
        None,
    ))
}

async fn start_turn(thread: &CodexThread, prompt: String) -> Result<String> {
    let input = UserInput::Text {
        text: prompt,
        text_elements: vec![],
    };
    let request = TurnInputRequest::user_input(vec![input]);
    match thread.start_turn_if_idle(request).await? {
        StartIfIdleSubmission::Started { turn_id, .. } => Ok(turn_id),
        StartIfIdleSubmission::NotSubmitted { reason } => {
            bail!("Failed to submit the task: {reason:?}")
        }
    }
}

enum Update {
    Delta { item_id: String, text: String },
    Status(String),
    Finished(Result<String>),
}

async fn next_update(thread: &CodexThread, turn_id: Option<&str>) -> Result<Update> {
    loop {
        let event = thread.next_event().await?;
        match event.msg {
            EventMsg::ShutdownComplete => bail!("The Codex session closed."),
            // A failed turn may still emit a completion after its error.
            _ if Some(event.id.as_str()) != turn_id => continue,
            EventMsg::AgentMessageContentDelta(delta) => {
                return Ok(Update::Delta {
                    item_id: delta.item_id,
                    text: delta.delta,
                });
            }
            EventMsg::StreamError(error) => return Ok(Update::Status(error.message)),
            EventMsg::TurnComplete(turn) => {
                let result = match turn.error {
                    Some(error) => Err(anyhow::Error::msg(error.message)),
                    None => turn
                        .last_agent_message
                        .context("The model returned no text."),
                };
                return Ok(Update::Finished(result));
            }
            EventMsg::Error(error) => {
                return Ok(Update::Finished(Err(anyhow::Error::msg(error.message))));
            }
            EventMsg::TurnAborted(turn) => {
                let message = turn
                    .error
                    .map_or_else(|| "The task was aborted.".into(), |e| e.message);
                return Ok(Update::Finished(Err(anyhow::Error::msg(message))));
            }
            EventMsg::ExecApprovalRequest(_)
            | EventMsg::ApplyPatchApprovalRequest(_)
            | EventMsg::RequestPermissions(_)
            | EventMsg::RequestUserInput(_)
            | EventMsg::ElicitationRequest(_)
            | EventMsg::DynamicToolCallRequest(_) => bail!(
                "TurtleShell does not support interactive tool requests or additional permissions."
            ),
            _ => {}
        }
    }
}

async fn run_turn(thread: &CodexThread, prompt: String) -> Result<String> {
    let turn_id = start_turn(thread, prompt).await?;
    loop {
        if let Update::Finished(result) = next_update(thread, Some(&turn_id)).await? {
            return result;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_take_priority_over_stdin() {
        let args = Args::parse_from(["tsh", "-m", "demo", "Explain", "Cargo.toml"]);
        assert_eq!(args.model.as_deref(), Some("demo"));
        assert_eq!(
            read_prompt(&args.prompt, &b"ignored"[..]).unwrap(),
            "Explain Cargo.toml"
        );
    }

    #[test]
    fn preserves_piped_text() {
        let text = "Explain each line\n  let x = 42;\n";
        assert_eq!(read_prompt(&[], text.as_bytes()).unwrap(), text);
    }

    #[test]
    fn rejects_blank_input() {
        assert!(read_prompt(&[], &b" \n"[..]).is_err());
        assert!(read_prompt(&[" ".into()], io::empty()).is_err());
    }
}
