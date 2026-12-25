use std::io::{self, IsTerminal, Read, Write};

use anyhow::{Context, Result, ensure};
use clap::Parser;

mod credentials;
mod diff;
mod prompt;
mod rpc;
mod session;
mod tui;

use session::{Permissions, Session, Update};

#[derive(Parser)]
#[command(
    name = "tsh",
    version,
    about = "Chat, run commands and edit files with Codex in the current directory"
)]
struct Args {
    #[arg(
        short,
        long,
        help = "Override the model configured in Codex for this run"
    )]
    model: Option<String>,

    #[arg(
        short,
        long,
        value_parser = clap::builder::NonEmptyStringValueParser::new(),
        help = "Set reasoning effort for this run (see /model in chat for available levels)"
    )]
    effort: Option<String>,

    #[arg(long, value_enum, help = "Set permissions for this run")]
    permissions: Option<Permissions>,

    #[arg(
        long,
        conflicts_with = "permissions",
        help = "Allow unrestricted file and network access without Codex approval prompts"
    )]
    allow_all: bool,

    #[arg(
        trailing_var_arg = true,
        help = "Run one prompt and exit. Omit to open chat or read a piped prompt"
    )]
    prompt: Vec<String>,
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

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    let permissions = if args.allow_all {
        Some(Permissions::AllowAll)
    } else {
        args.permissions
    };
    let cwd = std::env::current_dir().context("Failed to determine the working directory")?;
    let stdin = io::stdin();
    if args.prompt.is_empty() && stdin.is_terminal() {
        ensure!(
            io::stdout().is_terminal(),
            "Chat requires a terminal. Provide a prompt or pipe one into standard input."
        );
        return tui::run(|key| {
            let (cwd, model, effort) = (cwd.clone(), args.model.clone(), args.effort.clone());
            async move { Session::start(cwd, model, effort, permissions, true, key.as_ref()).await }
        })
        .await;
    }

    let prompt = read_prompt(&args.prompt, stdin.lock())?;
    let interactive = stdin.is_terminal() && io::stderr().is_terminal();
    let mut session = match Session::start(
        cwd.clone(),
        args.model.clone(),
        args.effort.clone(),
        permissions,
        interactive,
        None,
    )
    .await
    {
        Err(err) if interactive && err.is::<session::MissingKey>() => {
            eprint!("DeepSeek API Key (hidden, this run only) › ");
            let text = credentials::Secret::new(tui::read_hidden_line()?);
            let key = credentials::key(&text).context("DeepSeek sign-in cancelled.")?;
            Session::start(
                cwd,
                args.model,
                args.effort,
                permissions,
                interactive,
                Some(&key),
            )
            .await?
        }
        result => result?,
    };
    let result = run_turn(&mut session, prompt, interactive).await;
    let shutdown = session.shutdown().await;
    let answer = result?;
    shutdown.context("Failed to close the Codex session")?;
    writeln!(io::stdout().lock(), "{answer}")?;
    Ok(())
}

async fn run_turn(session: &mut Session, prompt: String, interactive: bool) -> Result<String> {
    let turn_id = session.start_turn(prompt).await?;
    loop {
        let event = session.next_event().await?;
        let Some(update) = session.handle_event(event, Some(&turn_id)).await? else {
            continue;
        };
        match update {
            Update::Finished(result) => return result,
            Update::Prompt(mut prompt) => {
                let response = prompt.read_response(interactive)?;
                session.respond(prompt.id, response).await?;
            }
            _ => {}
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
