# TurtleShell

TurtleShell is a read-only Rust agent built on the `ThreadManager` API from [Codex Core 0.178.0](https://github.com/openai/codex/tree/rust-v0.178.0/codex-rs/core). Chat with the agent in a Ratatui terminal interface or send a single prompt from the command line.

## Quick start

Build with Rust 1.99.1 and Cargo. The first build downloads dependencies from GitHub and crates.io.

TurtleShell uses your local Codex configuration and credentials. If you haven't signed in, run `codex login` or set the `CODEX_API_KEY` environment variable. TurtleShell runs Codex Core directly and does not launch the Codex CLI.

Install `tsh` from the TurtleShell repository. Make sure Cargo’s binary directory (usually `~/.cargo/bin`) is on your `PATH`.

```sh
cargo install --path . --locked
```

Start a chat from the directory you want to work in. Both the agent and the session diff use the directory where you launch `tsh`, even inside a project subdirectory.

```sh
cd /path/to/project
tsh
```

Your messages start with a cyan `❯`. The agent’s replies stream beside a green `●`. You can draft a follow-up while the agent works and send it once the turn ends. The agent keeps the conversation in memory until you exit.

## Session diff

Chat fills the terminal while there are no changes. The footer shows `No changes this session` after the initial scan. Press Tab to inspect the diff at any time.

Save an edit in your editor to open the diff alongside chat without interrupting your draft. On narrower screens the diff sits below chat. On very small screens, press Tab to switch views. Undo the last change to return to full-screen chat.

TurtleShell stays read-only. It checks the current directory about once a second and uses [similar](https://github.com/mitsuhiko/similar) to compare files with their contents at startup. The comparison spans all turns and excludes edits already present at startup.

- **Added** and **Deleted** files use the full diff width. A new empty file shows `Empty file` until you save content.
- **Modified** files show the original lines under **Session start** and the latest lines under **Current**. Green `+` marks additions and red `-` marks removals.

Changed files stack vertically. Each header shows the file status and line counts. The cyan `❯` marks the selected file. Files start expanded (`▾`). Collapsed files (`▸`) keep their headers and still count toward session totals.

| Key | Action |
| --- | --- |
| Tab | Switch focus between chat and the diff |
| `[` / `]` in the diff | Jump to the previous or next file, wrapping around at either end |
| Enter in the diff | Collapse or expand the selected file |
| Enter in chat | Send your message |
| Ctrl+J | Insert a newline |
| Left / Right, Home / End | Move the cursor in chat |
| Ctrl+U | Clear the draft |
| Page Up / Page Down | Scroll the focused view |
| Up / Down, Left / Right | Scroll the diff vertically or horizontally |
| Home / End in the diff | Return to the top left or jump to the bottom |
| Esc | Return to chat from the diff, cancel an active reply in chat, or exit an idle chat |
| Ctrl+C | Exit at any time |

The snapshot stays in memory and includes untracked files. TurtleShell respects `.gitignore` and `.ignore`, skips `.git` and symlinks, and reports unreadable paths as skipped. Binary files, non-UTF-8 files, files over 50,000 lines, and files beyond the 64 MiB text snapshot budget get a summary. For files over 1 MiB, TurtleShell checks only size and modification time, so restoring their original contents can still leave them listed.

## Single prompts

Pass a prompt as an argument or pipe it into standard input to print the final answer and exit.

```sh
tsh "Read Cargo.toml and explain what each dependency does."
printf 'Explain ownership in Rust.\n' | tsh
```

Use `-m <MODEL>` to override the default model for one run. If you pass a prompt as an argument, TurtleShell ignores standard input.

## Permissions and session behavior

- Commands run in the current working directory under the Codex read-only sandbox. TurtleShell never requests additional permissions. Run it in a trusted directory because the model provider receives your prompt and relevant tool output, which may include file contents.
- TurtleShell disables MCP servers, plugins, apps, hooks, web search, and subagents. You cannot resume a previous session.
- Chat ignores blank messages and displays model errors in the conversation. Single-prompt mode reports blank input and model errors on standard error and exits with a nonzero status. Both modes stop if a tool requires user interaction.

## Development

Run `cargo run --locked` from the repository to start a chat without installing. After `cargo build --locked`, you can also run `target/debug/tsh` directly.

The entry point and Codex turn handling are in [src/main.rs](src/main.rs). The chat screen and keyboard controls are in [src/tui.rs](src/tui.rs). [src/diff.rs](src/diff.rs) tracks session changes and [src/tui/diff_view.rs](src/tui/diff_view.rs) renders them. Run `cargo test --locked` to test both modes. When upgrading Codex Core, review the upstream patches in `Cargo.toml` and update `Cargo.lock`.
