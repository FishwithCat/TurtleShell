# TurtleShell

TurtleShell is a Rust terminal client for Codex. Use it to run commands, edit files, and call your configured tools from a Ratatui chat or a single command-line prompt.

## Quick start

Build with Rust and Cargo. TurtleShell starts a local `codex app-server` process for each session and communicates over standard input and output. It looks for the desktop CLI at `CODEX_APP_RUNTIME_CLI_PATH`, then inside `/Applications/ChatGPT.app` on macOS, then uses `codex` on your `PATH`. Set `TSH_CODEX` to an executable path to override this order. Use `TSH_CODEX=codex tsh` to select the CLI on your `PATH`.

If you don't have the desktop CLI, install the [Codex CLI](https://github.com/openai/codex). Install `tsh` from the TurtleShell repository. Make sure Cargo’s binary directory (usually `~/.cargo/bin`) is on your `PATH`.

```sh
cargo install --path . --locked
```

TurtleShell uses your local Codex configuration and login. Run `codex login` if needed. If you set `CODEX_API_KEY`, TurtleShell asks the CLI to use in-memory credential storage and checks that setting before sending the key through stdin.

Start a chat from the directory you want to work in. The agent works in the directory where you launch `tsh`. Inside a Git worktree, the diff covers the entire repository, even when you start in a subdirectory.

```sh
cd /path/to/project
tsh
```

You can type while the footer shows `connecting…`. Press Enter to queue your message for delivery when Codex is ready. Esc cancels the queued message and returns to editing. Ctrl+C exits immediately during startup.

Your messages start with a cyan `❯`. The agent’s replies stream beside a green `●`. Chat highlights Markdown headings, bold text and inline code in replies. Fenced code blocks have a vertical line along the left edge. You can draft a follow-up while the agent works and send it once the turn ends. The agent keeps the conversation in memory until you exit.

While shell commands run, the footer reads `working`. Chat shows each active command beside a cyan `$`. Commands in the same shell call appear separately, with each pipeline kept together.

## Model and reasoning effort

When chat is idle, press **Ctrl+P** to choose a model and reasoning effort together. Your draft stays in place. You can also type `/model` or `/effort` on its own and press Enter to open the same picker.

- **Up / Down** moves between models available from your current Codex provider. A check mark identifies the current model.
- **Left / Right** cycles through the highlighted model’s reasoning levels. The picker keeps your preferred level when supported and otherwise starts at the model’s default.
- **Enter** applies both settings to subsequent messages in the same chat. **Esc** dismisses the picker without changes.

To start chat or run a single prompt with specific settings, put `-m` (`--model`) and `-e` (`--effort`) before the prompt. You can use either flag independently.

```sh
tsh -m gpt-5.5 -e high
tsh --effort medium "Explain the latest commit."
```

These settings last until you exit. TurtleShell leaves your Codex configuration unchanged.

## Git diff

TurtleShell checks `git status` about once a second. The list includes staged, unstaged and untracked files, including changes made before startup. Git’s ignore rules apply. Outside a Git worktree or without Git on your `PATH`, the diff and its shortcuts stay hidden.

Each path appears once. TurtleShell uses [similar](https://github.com/mitsuhiko/similar) to compare the last commit (`HEAD`) with the current working file. If staged and unstaged edits cancel each other out, the file stays listed with a note. Before the first commit, files appear as additions.

Chat fills the terminal when the working tree is clean. The footer shows `Working tree clean` when space allows. Committing or reverting the last change closes the diff automatically.

With changes, the diff opens above chat and grows with its contents up to 60% of the space above the input box. Press Tab to focus the diff and raise the limit to 80%. The draft stays in place and dims until you return to chat with Tab.

At 180 columns or wider, the diff sits to the right of chat. On smaller terminals without room to stack both panes (under 40 columns or 18 rows), Tab switches between full-screen views. When chat hides pending changes, the footer shows a shortcut such as `Tab 1 file` if space permits.

- **Added** files (green `A`) wrap long lines to fit the pane. Line numbers appear once per source line. A new empty file shows `Empty file` until you save content.
- **Deleted** files (red `U`) use the full diff width and mark each removed line with a red `-`.
- **Modified** files (yellow `M`) show **HEAD** and **Current** side by side when each side has at least 80 terminal columns available for code. Narrower panes show one unified diff with wrapped lines. Green `+` marks additions and red `-` marks removals.
- **Renamed** files (cyan `R`) show `old path → new path`. A pure rename stays on one line. Enter and Right open a comparison only when the content changed. TurtleShell uses Git’s rename detection and also pairs unstaged deletions with byte-identical untracked files. An unstaged move with edits can appear as a deletion and an addition until Git recognizes the rename.

The diff opens as a list of changed files. Each file starts collapsed and shows its status and line counts. Added text appears in green, removed text in red, and unchanged text in the terminal’s default color. All lines keep the terminal’s background.

Press Tab to focus the list. Use Up and Down to move the `❯` to a file, then press Enter to view just that file. Press Enter again or Esc to return to your place in the list. You can also preview files inline with Right and collapse them with Left.

| Key | File list | File contents |
| --- | --- | --- |
| Enter | View the selected file | Return to the list |
| Esc | Return to chat | Return to the list |
| `a` | — | Toggle between three lines of context and the full file when unchanged lines are hidden |
| Up / Down | Select the previous or next file, wrapping at either end | Scroll one line within the selected file |
| Left / Right | Collapse or expand the selected file | Scroll side-by-side comparisons or deleted files horizontally |
| Page Up / Page Down | Scroll the diff by one page | Scroll the selected file by one page |
| Home / End | Jump to the first or last file | Jump to the top left or bottom of the selected file |

Use the mouse wheel or trackpad to scroll the pane under the pointer without changing keyboard focus.

| Key | Action |
| --- | --- |
| Tab | Focus the file list from chat, or return to chat from either diff mode |
| Enter in chat | Send your message |
| Ctrl+P in idle chat | Choose the model and reasoning effort |
| Ctrl+J | Insert a newline |
| Left / Right, Home / End | Move the cursor in chat |
| Ctrl+U | Clear the draft |
| Page Up / Page Down in chat | Scroll chat by one page |
| Up / Down in chat | Scroll chat one line at a time |
| Esc in chat | Cancel an active reply or exit an idle chat |
| Ctrl+C | Exit at any time |

Binary files, non-UTF-8 files, files over 1 MiB or 50,000 lines, submodule changes and unresolved conflicts get a summary. For symlinks, the diff shows the link target path.

## Single prompts

Pass a prompt as an argument or pipe it into standard input to print the final answer and exit.

```sh
tsh "Run cargo test and summarize any failures."
printf 'Explain ownership in Rust.\n' | tsh
```

A prompt argument takes precedence over piped text. With a terminal attached, TurtleShell can still read replies to tool requests.

## Tools and permissions

TurtleShell uses the tools offered by the local Codex CLI for your model, account, and configuration. These can include shell commands, patches, web search, image tools, skills, plugins, apps, MCP servers, and subagents. Codex applies its project trust, hooks, sandbox, and approval policies. The single-line footer shows the status and working directory on the left and the model and configured reasoning effort on the right. Your home directory appears as `~`. Long paths shorten from the left. The footer reserves space for actions such as `Esc cancel` before the model, path and provider.

**Commands and edits can change files without a prompt when the active policy allows them.** Work in a trusted directory. Your model provider can receive file contents and tool output.

- In chat, review the request with Page Up and Page Down. Type `y` and press Enter to approve once. Press Enter on an empty reply or Esc to decline. Separate permission grants last for the current turn. Your chat draft stays intact.
- For questions, enter an option number or type an answer. For an MCP form with fields, enter a JSON object matching the displayed schema.
- For a single prompt, requests appear on standard error when standard input and standard error are both terminals. Otherwise TurtleShell declines requests that require input and lets Codex continue. Only the final answer goes to standard output.
- Sessions are ephemeral. Chat shows model errors in the conversation. Single prompts report blank input and model errors on standard error and exit with a nonzero status.

## Development

Run `cargo run --locked` to start a chat or `cargo build --release --locked` to build `target/release/tsh`. Run `cargo test --locked` for unit tests and, on Unix, offline integration tests that simulate the app server. The diff tests use Git on your `PATH` and run in temporary repositories.

The entry point is [src/main.rs](src/main.rs). [src/rpc.rs](src/rpc.rs) manages the child process and newline-delimited JSON-RPC messages. [src/session.rs](src/session.rs) handles threads, turns and notifications. [src/prompt.rs](src/prompt.rs) presents the [supported server requests](src/prompt/request.rs). The chat screen and input controls are in [src/tui.rs](src/tui.rs). [src/diff.rs](src/diff.rs) tracks uncommitted Git changes and [src/tui/diff_view.rs](src/tui/diff_view.rs) renders them.
