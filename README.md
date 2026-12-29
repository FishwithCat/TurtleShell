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

Chat opens immediately while TurtleShell starts and initializes `codex app-server` in the background. You can edit a draft, inspect the Git diff and choose a model or permissions while it starts. TurtleShell reuses that connection when you first send a message or resume a saved chat. Opening the interface alone creates no chat thread.

TurtleShell reads `$CODEX_HOME/config.toml` (normally `~/.codex/config.toml`) in the background to preview the model and reasoning effort in the footer. The preview includes the active profile. If no model is available, the footer shows `Codex default`. Once the thread opens, the footer shows the model Codex reports, which may differ due to project settings.

Press **Enter** to send your first message. If initialization is still in progress, TurtleShell waits for it to finish. While `connecting…` is visible, **Esc** cancels the connection and keeps your draft. **Ctrl+C** exits.

Press **Enter** to send a message. For a new line, press **Shift+Enter** or **Alt+Enter**. If your terminal sends these as plain Enter, use **Ctrl+J**. The input field grows to fit up to ten lines, depending on terminal height, then scrolls with the cursor. Use **↑ / ↓** to move between lines, including automatically wrapped lines.

Your messages start with `❯` on the terminal’s default background. The input field uses the same background, with a thin line above and below the draft. Each agent message streams beside its own green `●`. Progress updates stay in the conversation when the final answer arrives. Chat highlights Markdown headings, bold text, file paths and inline code in replies. Fenced code blocks have their own background and basic syntax highlighting for common language tags. Codex saves interactive chats locally so you can continue them after exiting TurtleShell.

**Press Enter while the agent works** to ask a follow-up or change direction in the same turn. You can do this more than once. The footer shows `Enter steer` when your draft is ready and space permits. If the turn ends just as you press Enter, TurtleShell automatically sends your message as a new turn. Other errors leave the draft in place.

Drag with the left mouse button over chat history and **release to copy**. Use the wheel while dragging to select across screens. Press **Esc** during a drag to cancel it or after copying to clear the highlight. Clicks and whitespace-only selections leave the clipboard unchanged. Copying keeps line breaks and indentation, omits role icons, call status labels and code block borders, and rejoins lines wrapped by the terminal.

Local macOS sessions use `pbcopy`. SSH sessions and other platforms use OSC 52, which requires a terminal that allows clipboard writes.

Type **`/`** at the start of an empty draft while idle to see local commands. Keep typing to filter, use **↑ / ↓** to select, **Tab** to complete or **Enter** to run the highlighted command. **Esc** closes the list and keeps your draft. Unmatched paths such as `/tmp/log.txt` remain ordinary messages.

In terminals with bracketed paste, chat folds a paste of at least 10 lines into a label such as `[Pasted 128 lines]`. Shorter pastes of at least 2,000 characters use a character count. The arrow keys move across each label in one step. Backspace or Delete removes it as a unit. Sending includes the full text with line endings normalized to LF. The chat history keeps the compact label.

Copy an image or take a screenshot to the clipboard, then press **Ctrl+V** in chat, including on macOS. Each paste inserts an `[Image]` label at the cursor. You can mix several images with text, send an image alone, or remove a label with Backspace or Delete. Press Enter to send. This shortcut requires a local desktop clipboard and a model that accepts images. It is unavailable over SSH. For DeepSeek, use `deepseek-flash` for images. If you're using the text-only `deepseek-v4-pro`, press **Ctrl+P** to switch without losing your draft.

**Click an underlined file path** to locate it in Finder, File Explorer or your Linux file manager. This works for generated images, local files in completed replies, file activity and current filenames in Git diff. Linux may open just the containing folder. Dragging across a chat path still copies text. Over SSH, clicking copies the path via OSC 52.

Relative paths in chat start in the directory where you launched `tsh`. Git diff paths start at the worktree root. Use backticks or Markdown links for paths with spaces. URLs, fenced code blocks and pasted `[Image]` labels stay as text.

Type **`/resume`** while idle, even before sending your first message, to see other saved Codex chats from the current directory, most recently updated first. Use **↑ / ↓** to select a conversation, **Enter** to continue it or **Esc** to cancel. TurtleShell restores the conversation and requests its saved provider, model and reasoning effort when available. Explicit permission choices for this run still apply. If loading fails, your current chat stays open.

Type **`/new`** on its own while idle to start a fresh chat. This clears the conversation and its summary from the screen once the new thread is ready. The previous chat remains available through `/resume`. Your provider, model, reasoning effort, working directory and Git changes stay in place.

While the footer shows `starting new chat…`, you can type your next message. Press **Enter** to queue it for the new chat or **Esc** to return a queued message to editing. If the new chat fails to start, TurtleShell restores the previous conversation and keeps your draft unsent.

The footer shows a spinner and elapsed time while connecting or working. Chat keeps shell commands (`$`) and tool calls (`◆`) in the order they started. Each call updates in place with its status or exit code. Commands in the same shell call appear on separate lines with each pipeline kept together and one exit code for the whole call. If you scroll up during a reply, a count above the draft shows how many new lines arrived. Scroll back to the bottom to resume following the reply.

### Appearance

The default `TSH_THEME=auto` uses the background hint in `COLORFGBG` when available and falls back to the light palette when the hint is missing. Use `TSH_THEME=light tsh` or `TSH_THEME=dark tsh` to select a palette. For a transparent background, use `TSH_THEME=terminal tsh` to keep the terminal’s own palette and background. Low-color terminals use the same fallback. A nonempty `NO_COLOR` disables colors.

## Model and reasoning effort

When chat is idle, press **Ctrl+P** to choose a model and reasoning effort together. Your draft stays in place. You can also type `/model` or `/effort` on its own and press Enter to open the same picker.

The picker opens with the built-in DeepSeek models and any models in the local Codex cache (`$CODEX_HOME/models_cache.json`, normally `~/.codex/models_cache.json`). Cached models and effort levels can be out of date. Press **R** to refresh the list from Codex in the background, especially if you use a custom provider. You can still navigate, select a model or close the picker during a refresh.

- **Up / Down** moves between your default Codex provider's models and the DeepSeek models. A check mark identifies the current model and provider.
- **Left / Right** cycles through the highlighted model’s reasoning levels. The picker keeps your preferred level when supported and otherwise starts at the model’s default.
- **Enter** saves both choices locally. TurtleShell applies them when you send the next message or start a new thread with `/new`. **Esc** dismisses the picker without changes.

To start chat or run a single prompt with specific settings, put `-m` (`--model`) and `-e` (`--effort`) before the prompt. You can use either flag independently.

```sh
tsh -m gpt-5.5 -e high
tsh --effort medium "Explain the latest commit."
```

These settings last until you exit. TurtleShell leaves your Codex configuration unchanged.

### DeepSeek

Open `/model` and select `deepseek-flash` or `deepseek-v4-pro`. Both support `low`, `high` and `max` reasoning effort. You can also start directly with either model.

```sh
tsh -m deepseek-flash
tsh -m deepseek-v4-pro -e high "Review the current diff."
```

TurtleShell uses the [DeepSeek Responses API](https://api-docs.deepseek.com/guides/responses_api/). For the official endpoint, TurtleShell looks up `DEEPSEEK_API_KEY` in the same order as DeepSeek Harness. `DSH_HOME` defaults to `~/.dsh`.

1. The `refs.DEEPSEEK_API_KEY` entry in `$DSH_HOME/.credentials.yaml` (version 1). On Unix the file must be private to the owner.
2. The environment inherited by `tsh`.
3. `.env` in the launch directory.
4. `$DSH_HOME/.env`.

If no key is available, TurtleShell prompts for it when starting the DeepSeek thread. Enter it at the masked terminal prompt or press Esc to cancel and keep your draft. The key is used only for this run. TurtleShell passes it through the Codex child process environment and never saves it to a file or system keychain. Piped and noninteractive prompts fail with setup instructions when a key is missing.

An existing `[model_providers.deepseek]` configuration can supply its own endpoint and authentication. Custom gateways use their configured credentials. TurtleShell only looks up Harness credentials for the official endpoint. Model metadata lives in a temporary file separate from credentials and chat history.

### Switching providers

**Switches share context automatically.** When you send the next message after selecting a different provider, TurtleShell creates a separate saved thread and imports your chat history. The selected provider receives that context with your message. Use `/new` before sending if you want to start without earlier context. If the switch fails, the previous chat stays active and your draft remains unsent.

The portable history includes completed questions, final replies and brief tool results such as exit codes, file paths and MCP tool names. These can contain private code or data. Pasted images appear as `[Image]` labels in portable history. Paste them again if the new provider needs to see them. TurtleShell skips raw tool payloads, approval replies, unfinished turns and internal reasoning.

For long conversations, TurtleShell keeps a readable Codex compaction summary when available, along with recent exchanges. If completed exchanges exceed 256 KiB, the most recent complete exchanges remain intact, always including the latest. At a provider switch, older exchanges can trigger an additional, potentially billable summary request to the **previous provider**. This runs in an isolated ephemeral thread. If a summary is unavailable, TurtleShell keeps bounded local excerpts. Summaries and excerpts may omit details.

## Git diff

TurtleShell checks `git status` about once a second. The list includes staged, unstaged and untracked files, including changes made before startup. Git’s ignore rules apply. Outside a Git worktree or without Git on your `PATH`, the diff and its shortcuts stay hidden.

Each path appears once. TurtleShell uses [similar](https://github.com/mitsuhiko/similar) to compare the last commit (`HEAD`) with the current working file. If staged and unstaged edits cancel each other out, the file stays listed with a note. Before the first commit, files appear as additions.

Chat fills the terminal when the working tree is clean. Committing or reverting the last change closes the diff automatically.

With changes, the diff opens above chat and grows with its contents up to 60% of the space above the input box. Press Tab to focus the diff and raise the limit to 80%. The input box stays visible with a muted prompt and draft until you return to chat with Tab.

At 180 columns or wider, the diff sits to the right of chat. On smaller terminals without room to stack both panes (under 40 columns or 18 rows), Tab switches the pane above the input box between chat and the diff. When chat hides pending changes, the footer shows a shortcut such as `Tab 1 file` if space permits.

- **Added** files (green `A`) wrap long lines to fit the pane. Line numbers appear once per source line. A new empty file shows `Empty file` until you save content.
- **Deleted** files (red `U`) use the full diff width and mark each removed line with a red `-`.
- **Modified** files (yellow `M`) show **HEAD** and **Current** side by side when each side has at least 80 terminal columns available for code. Narrower panes show one unified diff with wrapped lines. Green `+` marks additions and red `-` marks removals.
- **Renamed** files (cyan `R`) show `old path → new path`. A pure rename stays on one line. Enter and Right open a comparison only when the content changed. TurtleShell uses Git’s rename detection and also pairs unstaged deletions with byte-identical untracked files. An unstaged move with edits can appear as a deletion and an addition until Git recognizes the rename.

The diff opens as a list of changed files. Each file starts collapsed and shows its status and line counts. Additions and removals use subtle green and red backgrounds. On paired lines, bold text with a slightly stronger tint identifies the changed words in both unified and side-by-side views. Unpaired or very long lines use a single foreground color.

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
| `/` in an empty idle draft | Show command suggestions |
| Tab | Complete a command when suggestions are open, otherwise switch between chat and the diff |
| Enter in chat | Start a turn or steer the active turn |
| Ctrl+P in idle chat | Choose the model and reasoning effort |
| Shift+Tab in idle chat | Cycle through permission levels without opening the picker |
| `/permissions` in idle chat | Choose Read only, Workspace or Allow All |
| `/resume` in idle chat | Continue a saved conversation in the current directory |
| `/new` in idle chat | Start a fresh conversation with the selected model |
| Shift+Enter, Alt+Enter or Ctrl+J in chat | Insert a newline without sending |
| Ctrl+V in chat | Paste an image from the local clipboard |
| Left / Right or Ctrl+B / Ctrl+F | Move back or forward one character in chat |
| Alt+B / Alt+F, Alt+Left / Alt+Right or Ctrl+Left / Ctrl+Right | Move back to the start of a word or forward to the end of a word |
| Home / End or Ctrl+A / Ctrl+E | Move to the start or end of the current line |
| Ctrl+K | Delete the entire current line, including any automatically wrapped rows |
| Ctrl+U | Clear the entire draft |
| Page Up / Page Down in chat | Scroll chat by one page |
| Up / Down in chat | Move between draft lines or scroll history at the top or bottom of the draft |
| Esc in chat | Clear a selection, cancel an active reply or exit an idle chat |
| Ctrl+C or right-click with a selection | Copy again and clear the selection |
| Ctrl+C without a selection | Exit |

Binary files, non-UTF-8 files, files over 1 MiB or 50,000 lines, submodule changes and unresolved conflicts get a summary. For symlinks, the diff shows the link target path.

## Single prompts

Pass a prompt as an argument or pipe it into standard input to print the final answer and exit.

```sh
tsh "Run cargo test and summarize any failures."
printf 'Explain ownership in Rust.\n' | tsh
```

A prompt argument takes precedence over piped text. With a terminal attached, TurtleShell can still read replies to tool requests.

## Tools and permissions

Press **Shift+Tab** in idle chat to switch immediately from **Read only → Workspace → Allow All → Read only**. Your draft stays in place. If the current policy is unrecognized, the first press selects Read only. With command suggestions open, Shift+Tab moves to the previous suggestion.

Type **`/permissions`** while chat is idle. Use **↑ / ↓** to choose a level, **Enter** to apply it to subsequent messages or **Esc** to cancel. The check mark shows the current level when Codex reports a matching policy. The footer shows the level when space allows.

| Level | Command-line option | Access |
| --- | --- | --- |
| Read only | `--permissions read-only` | Read files. Codex blocks writes and network access for sandboxed commands without requesting escalation. |
| Workspace | `--permissions workspace` | Edit workspace files. Codex can request approval for broader access, including network access. |
| Allow All | `--allow-all` or `--permissions allow-all` | Disable the Codex sandbox and command approval prompts. Commands can access the network and modify files outside the workspace. |

Put the option before the prompt, or omit the prompt to start a chat.

```sh
tsh --permissions read-only "Review the latest changes."
tsh --permissions workspace
tsh --allow-all
```

Without an option, TurtleShell uses the permissions supplied by Codex. A selection lasts for this run, including `/new`, `/resume` and provider switches. It leaves your Codex configuration unchanged. **Use Allow All only for trusted tasks.** Managed policies still apply. TurtleShell never automatically answers questions, forms or identity checks.

TurtleShell uses the tools offered by the local Codex CLI for your model, account, and configuration. These can include shell commands, patches, web search, image tools, skills, plugins, apps, MCP servers, and subagents. Codex applies its project trust, hooks, sandbox, and approval policies. The single-line footer shows the status and working directory on the left and the model and configured reasoning effort on the right. Your home directory appears as `~`. Long paths shorten from the left. The footer reserves space for actions such as `Esc cancel` before the model, path and provider.

**Commands and edits can change files without a prompt when the active policy allows them.** Work in a trusted directory. Your model provider can receive file contents and tool output.

- In chat, review the request with Page Up and Page Down. Type `y` and press Enter to approve once. Press Enter on an empty reply or Esc to decline. Separate permission grants last for the current turn. Your chat draft stays intact.
- For questions, enter an option number or type an answer. For an MCP form with fields, enter a JSON object matching the displayed schema.
- For a single prompt, requests appear on standard error when standard input and standard error are both terminals. Otherwise TurtleShell declines requests that require input and lets Codex continue. Only the final answer goes to standard output.
- Codex stores interactive chats in its local history. Single prompts and temporary summary requests remain ephemeral. Chats from earlier versions that used ephemeral threads cannot be recovered.
- Chat shows model errors in the conversation. Single prompts report blank input and model errors on standard error and exit with a nonzero status.

## Development

Run `cargo run --locked` to start a chat or `cargo build --release --locked` to build `target/release/tsh`. Run `cargo test --locked` for unit tests and, on Unix, offline integration tests that simulate the app server. The diff tests use Git on your `PATH` and run in temporary repositories.

The entry point is [src/main.rs](src/main.rs). [src/rpc.rs](src/rpc.rs) manages the child process and newline-delimited JSON-RPC messages. [src/session.rs](src/session.rs) handles threads, turns and notifications. [src/prompt.rs](src/prompt.rs) presents the [supported server requests](src/prompt/request.rs). The chat screen and input controls are in [src/tui.rs](src/tui.rs). [src/diff.rs](src/diff.rs) tracks uncommitted Git changes and [src/tui/diff_view.rs](src/tui/diff_view.rs) renders them.
