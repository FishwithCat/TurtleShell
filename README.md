# TurtleShell

TurtleShell is a Rust terminal client for Codex. Use it to run commands, edit files, and call your configured tools from a Ratatui chat or a single command-line prompt.

## Quick start

Build with Rust and Cargo. To run TurtleShell, install the [Codex CLI](https://github.com/openai/codex) and make sure `codex` is on your `PATH`. TurtleShell starts a local `codex app-server` process for each session and communicates over standard input and output. The CLI provides the tools and their runtime helpers. Tested with Codex CLI 0.178.0.

Check the CLI and install `tsh` from the TurtleShell repository. Make sure Cargo’s binary directory (usually `~/.cargo/bin`) is on your `PATH`.

```sh
codex --version
cargo install --path . --locked
```

TurtleShell uses your local Codex configuration and login. Run `codex login` if needed. If you set `CODEX_API_KEY`, TurtleShell asks the CLI to use in-memory credential storage and checks that setting before sending the key through stdin.

Start a chat from the directory you want to work in. Both the agent and the session diff use the directory where you launch `tsh`, even inside a project subdirectory.

```sh
cd /path/to/project
tsh
```

Your messages start with a cyan `❯`. The agent’s replies stream beside a green `●`. You can draft a follow-up while the agent works and send it once the turn ends. The agent keeps the conversation in memory until you exit.

While shell commands run, the footer reads `working`. Chat shows each active command beside a gray `●`. Commands in the same shell call appear separately, with each pipeline kept together.

## Session diff

Chat fills the terminal while there are no changes. After the initial scan, the footer shows `No changes this session` when space allows. Press Tab to inspect the diff at any time.

Edits made by Codex or in your editor open the diff above chat. The diff takes 60% of the space above the input box and grows to 80% when you press Tab to focus it. Press Tab again to return to chat. The input box stays at the bottom. Undo the last change to return to full-screen chat.

At 180 columns or wider, the diff sits to the right of chat. On smaller terminals without room to stack both panes (under 40 columns or 18 rows), Tab switches between full-screen views.

TurtleShell checks the current directory about once a second and uses [similar](https://github.com/mitsuhiko/similar) to compare files with their contents at startup. The comparison spans all turns and excludes edits already present at startup.

- **Added** files (green `A`) use the terminal’s default colors and wrap long lines to fit the pane. Line numbers appear once per source line. A new empty file shows `Empty file` until you save content.
- **Deleted** files (red `U`) use the full diff width and mark each removed line with a red `-`.
- **Modified** files (yellow `M`) show the original lines under **Session start** and the latest lines under **Current**. Green `+` marks additions and red `-` marks removals.

The diff opens as a list of changed files. Each file starts collapsed (`▸`) and shows its status and line counts. Source text uses the terminal’s foreground and background colors.

Press Tab to focus the list. Use Up and Down to move the `❯` to a file, then press Enter to view just that file. Press Enter again or Esc to return to your place in the list. You can also preview files inline with Right (`▾`) and collapse them with Left.

| Key | File list | File contents |
| --- | --- | --- |
| Enter | View the selected file | Return to the list |
| Esc | Return to chat | Return to the list |
| `a` | — | Toggle between three lines of context and the full side-by-side file when unchanged lines are hidden |
| Up / Down | Select the previous or next file, wrapping at either end | Scroll one line within the selected file |
| Left / Right | Collapse or expand the selected file | Scroll wide modified or deleted files horizontally |
| Page Up / Page Down | Scroll the diff by one page | Scroll the selected file by one page |
| Home / End | Jump to the first or last file | Jump to the top left or bottom of the selected file |

Use the mouse wheel or trackpad to scroll the pane under the pointer without changing keyboard focus.

| Key | Action |
| --- | --- |
| Tab | Focus the file list from chat, or return to chat from either diff mode |
| Enter in chat | Send your message |
| Ctrl+J | Insert a newline |
| Left / Right, Home / End | Move the cursor in chat |
| Ctrl+U | Clear the draft |
| Page Up / Page Down in chat | Scroll chat by one page |
| Up / Down in chat | Scroll chat one line at a time |
| Esc in chat | Cancel an active reply or exit an idle chat |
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

TurtleShell uses the tools offered by the local Codex CLI for your model, account, and configuration. These can include shell commands, patches, web search, image tools, skills, plugins, apps, MCP servers, and subagents. Codex applies its project trust, hooks, sandbox, and approval policies. The single-line footer shows the status and working directory on the left and the model name on the right. Your home directory appears as `~`. Long paths shorten from the left, and the provider appears when space allows.

**Commands and edits can change files without a prompt when the active policy allows them.** Work in a trusted directory. Your model provider can receive file contents and tool output.

- In chat, review the request with Page Up and Page Down. Type `y` and press Enter to approve once. Press Enter on an empty reply or Esc to decline. Separate permission grants last for the current turn. Your chat draft stays intact.
- For questions, enter an option number or type an answer. For an MCP form with fields, enter a JSON object matching the displayed schema.
- For a single prompt, requests appear on standard error when standard input and standard error are both terminals. Otherwise TurtleShell declines requests that require input and lets Codex continue. Only the final answer goes to standard output.
- Sessions are ephemeral. Chat shows model errors in the conversation. Single prompts report blank input and model errors on standard error and exit with a nonzero status.

## Development

Run `cargo run --locked` to start a chat or `cargo build --release --locked` to build `target/release/tsh`. Run `cargo test --locked` for unit tests and, on Unix, offline integration tests that simulate the app server. Building and testing require only the Rust dependencies from crates.io.

The entry point is [src/main.rs](src/main.rs). [src/rpc.rs](src/rpc.rs) manages the child process and newline-delimited JSON-RPC messages. [src/session.rs](src/session.rs) handles threads, turns and notifications. [src/prompt.rs](src/prompt.rs) presents the [supported server requests](src/prompt/request.rs). The chat screen and input controls are in [src/tui.rs](src/tui.rs). [src/diff.rs](src/diff.rs) tracks session changes and [src/tui/diff_view.rs](src/tui/diff_view.rs) renders them.
