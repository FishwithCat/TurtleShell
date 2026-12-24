# TurtleShell

TurtleShell is a minimal Rust CLI agent built on the `ThreadManager` API from [Codex Core 0.178.0](https://github.com/openai/codex/tree/rust-v0.178.0/codex-rs/core). Each run handles one prompt in a temporary session. The model can call read-only tools multiple times before TurtleShell writes the final answer to standard output.

## Quick start

Build with Rust 1.99.1 and Cargo. The first build downloads dependencies from GitHub and crates.io.

TurtleShell uses your local Codex configuration and credentials. If you haven't signed in, run `codex login` or set the `CODEX_API_KEY` environment variable. TurtleShell runs Codex Core directly and does not launch the Codex CLI.

```sh
cargo run --locked -- --help
cargo run --locked -- "Read Cargo.toml and explain what each dependency does."
printf 'Explain ownership in Rust.\n' | cargo run --locked --quiet
```

After building, you can run `target/debug/turtleshell` directly. Use `-m <MODEL>` to override the default model for one run. If you pass a prompt as an argument, TurtleShell ignores standard input.

## Permissions and session behavior

- Commands run in the current working directory under the Codex read-only sandbox. TurtleShell never requests additional permissions. Run it in a trusted directory because the model provider receives your prompt and relevant tool output, which may include file contents.
- TurtleShell disables MCP servers, plugins, apps, hooks, web search, and subagents. Each session stays in memory and ends after one turn. You cannot resume a previous session.
- If the prompt is blank, the model returns an error, or a tool requires user interaction, TurtleShell writes an error to standard error and exits with a nonzero status.

## Development

The entry point and event loop are in [src/main.rs](src/main.rs). Run `cargo test --locked` to test input handling. When upgrading Codex Core, review the upstream patches in `Cargo.toml` and update `Cargo.lock`.
