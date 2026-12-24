# TurtleShell

TurtleShell is a read-only Rust agent built on the `ThreadManager` API from [Codex Core 0.178.0](https://github.com/openai/codex/tree/rust-v0.178.0/codex-rs/core). Chat with the agent in a Ratatui terminal interface or send a single prompt from the command line.

## Quick start

Build with Rust 1.99.1 and Cargo. The first build downloads dependencies from GitHub and crates.io.

TurtleShell uses your local Codex configuration and credentials. If you haven't signed in, run `codex login` or set the `CODEX_API_KEY` environment variable. TurtleShell runs Codex Core directly and does not launch the Codex CLI.

Run TurtleShell in a terminal to start a chat.

```sh
cargo run --locked
```

Your messages start with a cyan `❯`. The agent’s replies stream beside a green `●`. You can draft a follow-up while the agent works and send it once the turn ends. The agent keeps the conversation in memory until you exit.

| Key | Action |
| --- | --- |
| Enter | Send your message |
| Ctrl+J | Insert a newline |
| Left / Right, Home / End | Move the cursor |
| Ctrl+U | Clear the draft |
| Page Up / Page Down | Scroll through the conversation |
| Esc | Cancel the current reply or exit when idle |
| Ctrl+C | Exit at any time |

## Single prompts

Pass a prompt as an argument or pipe it into standard input to print the final answer and exit.

```sh
cargo run --locked -- "Read Cargo.toml and explain what each dependency does."
printf 'Explain ownership in Rust.\n' | cargo run --locked --quiet
```

After building, you can run `target/debug/turtleshell` directly. Use `-m <MODEL>` to override the default model for one run. If you pass a prompt as an argument, TurtleShell ignores standard input.

## Permissions and session behavior

- Commands run in the current working directory under the Codex read-only sandbox. TurtleShell never requests additional permissions. Run it in a trusted directory because the model provider receives your prompt and relevant tool output, which may include file contents.
- TurtleShell disables MCP servers, plugins, apps, hooks, web search, and subagents. You cannot resume a previous session.
- Chat ignores blank messages and displays model errors in the conversation. Single-prompt mode reports blank input and model errors on standard error and exits with a nonzero status. Both modes stop if a tool requires user interaction.

## Development

The entry point and Codex turn handling are in [src/main.rs](src/main.rs). The chat screen and keyboard controls are in [src/tui.rs](src/tui.rs). Run `cargo test --locked` to test both modes. When upgrading Codex Core, review the upstream patches in `Cargo.toml` and update `Cargo.lock`.
