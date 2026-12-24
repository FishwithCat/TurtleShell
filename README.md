# TurtleShell

TurtleShell is a Rust terminal client for Codex. Use it to run commands, edit files, and call your configured tools from a Ratatui chat or a single command-line prompt.

## Quick start

Build with Rust 1.99.1 and Cargo. The first build downloads dependencies from GitHub and crates.io.

TurtleShell uses your local Codex configuration and credentials. If you haven't signed in, run `codex login` or set the `CODEX_API_KEY` environment variable. TurtleShell embeds the [Codex 0.178.0 app server](https://github.com/openai/codex/tree/rust-v0.178.0/codex-rs/app-server-client) in the `tsh` process.

Install both binaries from the TurtleShell repository. Make sure Cargo’s binary directory (usually `~/.cargo/bin`) is on your `PATH`.

```sh
cargo install --path . --locked
```

Keep `codex-code-mode-host` beside `tsh`. Some models use this helper for every tool call, including reading files. If you installed only `tsh`, rerun the install command above and restart TurtleShell.

Start a chat from the directory you want to work in. Both the agent and the session diff use the directory where you launch `tsh`, even inside a project subdirectory.

```sh
cd /path/to/project
tsh
```

Your messages start with a cyan `❯`. The agent’s replies stream beside a green `●`. You can draft a follow-up while the agent works and send it once the turn ends. The agent keeps the conversation in memory until you exit.

## Session diff

Chat fills the terminal while there are no changes. The footer shows `No changes this session` after the initial scan. Press Tab to inspect the diff at any time.

Edits made by Codex or in your editor open the diff alongside chat without interrupting your draft. On narrower screens the diff sits below chat. On very small screens, press Tab to switch views. Undo the last change to return to full-screen chat.

TurtleShell checks the current directory about once a second and uses [similar](https://github.com/mitsuhiko/similar) to compare files with their contents at startup. The comparison spans all turns and excludes edits already present at startup.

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
tsh "Run cargo test and summarize any failures."
printf 'Explain ownership in Rust.\n' | tsh
```

Use `-m <MODEL>` to override the default model for one run. A prompt argument takes precedence over piped text. With a terminal attached, TurtleShell can still read replies to tool requests.

## Tools and permissions

TurtleShell uses the tools offered by the embedded Codex server for your model, account, and configuration. These can include shell commands, patches, web search, image tools, skills, plugins, apps, MCP servers, and subagents. Codex applies its project trust, hooks, sandbox, and approval policies. The chat header shows the model and permission profile when space allows.

**Commands and edits can change files without a prompt when the active policy allows them.** Work in a trusted directory. Your model provider can receive file contents and tool output.

- In chat, review the request with Page Up and Page Down. Type `y` and press Enter to approve once. Press Enter on an empty reply or Esc to decline. Separate permission grants last for the current turn. Your chat draft stays intact.
- For questions, enter an option number or type an answer. For an MCP form with fields, enter a JSON object matching the displayed schema.
- For a single prompt, requests appear on standard error when standard input and standard error are both terminals. Otherwise TurtleShell declines requests that require input and lets Codex continue. Only the final answer goes to standard output.
- Sessions are ephemeral. Chat shows model errors in the conversation. Single prompts report blank input and model errors on standard error and exit with a nonzero status.

## Development

Run `cargo build --locked --bins` from the repository, then start `target/debug/tsh`. After this first build, `cargo run --locked` also starts a chat. Cargo only builds the selected binary with `cargo run`, so rebuild both binaries after cleaning the target directory or upgrading Codex. The first build downloads the sandbox-enabled V8 archive and bindings from the Codex GitHub release configured in [.cargo/config.toml](.cargo/config.toml).

The entry point is [src/main.rs](src/main.rs). [src/session.rs](src/session.rs) runs the embedded server and [src/prompt.rs](src/prompt.rs) handles tool requests. The chat screen and keyboard controls are in [src/tui.rs](src/tui.rs). [src/diff.rs](src/diff.rs) tracks session changes and [src/tui/diff_view.rs](src/tui/diff_view.rs) renders them. Run `cargo test --locked` to test both modes. When upgrading Codex Core, review the upstream patches in `Cargo.toml` and update `Cargo.lock`.
