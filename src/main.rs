use std::io::{self, IsTerminal, Read, Write};

use anyhow::{Context, Result, ensure};
use clap::Parser;
use codex_core_api::{Arg0DispatchPaths, arg0_dispatch_or_else};

mod diff;
mod prompt;
mod session;
mod tui;

use session::{Session, Update};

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
        Some(read_prompt(&args.prompt, stdin.lock())?)
    };

    let interactive = prompt.is_none() || (stdin.is_terminal() && io::stderr().is_terminal());
    let mut session = Session::start(paths, cwd, args.model, interactive).await?;
    let result = match prompt {
        Some(prompt) => run_turn(&mut session, prompt, interactive).await.map(Some),
        None => tui::run(&mut session).await.map(|()| None),
    };
    let shutdown = session.shutdown().await;
    let answer = result?;
    shutdown.context("Failed to close the Codex session")?;
    if let Some(answer) = answer {
        writeln!(io::stdout().lock(), "{answer}")?;
    }
    Ok(())
}

async fn run_turn(session: &mut Session, prompt: String, interactive: bool) -> Result<String> {
    if let Some(warning) = session::code_mode_warning() {
        eprintln!("Warning: {warning}");
    }
    let turn_id = session.start_turn(prompt).await?;
    loop {
        match session.next_update(Some(&turn_id)).await? {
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
