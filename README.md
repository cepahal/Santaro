# Santaro Router

A local-first Rust MCP server for any MCP host that orchestrates: Claude Desktop, Claude Code, Codex, or another MCP client. The orchestrating model, whichever it is, can delegate a task in a chosen directory to Codex, Antigravity, or Claude Code. Classification, quota estimates, and task checkpoints stay on this machine. The CLI backends use their own accounts and provider services.

## Build and configure

Santaro runs on macOS, Linux and Windows. Use Rust 1.91 or newer and install and authenticate the backends you want (any of Codex, Antigravity, Claude Code). Build the server with `cargo build --release --locked`, or install it onto your PATH with `cargo install --path . --locked`. The executable is `santaro-router` (`santaro-router.exe` on Windows).

Copy `config.example.toml` to `~/.config/santaro/config.toml` (`%USERPROFILE%\.config\santaro\config.toml` on Windows), or set `SANTARO_CONFIG` to an absolute path. Set each `binary` to an absolute executable path. Use native `.exe` files on Windows. When a configured path no longer exists, because a Store package or an npm global moved on update, Santaro looks for that CLI on the child `PATH` (trying Windows' `.exe`, `.cmd`, `.bat` and `.com`), then in its usual install directories: `$CODEX_HOME` or `~/.codex` (`.sandbox-bin`, `plugins/.plugin-appserver`), `~/.local/bin`, `~/bin`, and the `npm -g` prefix. A candidate must accept the subcommand and long flags the config launches it with, so a same-named stub is rejected and named rather than launched. Resolution happens once at startup, so install a CLI before starting Santaro. A backend with no executable is reported as unavailable, with the reason and the config key to fix; it never takes a task. Build the child `PATH` by putting the absolute `extra_path` directories before the inherited GUI `PATH`. The pre-rename settings (`LLM_ROUTER_CONFIG`, then `~/.config/llm-router-mcp/config.toml`) apply only while no `~/.config/santaro/config.toml` exists; otherwise Santaro logs that it ignored them. A worker's own router gets its parent's chosen file as `SANTARO_CONFIG`. An existing default state database is imported on the first launch after the old router processes exit.

The sample uses Codex workspace-write and the headless edit modes of Antigravity and Claude Code. Each backend enforces its own permissions. Backends can modify files in the supplied working directory, and retries use that same directory. Use trusted directories and keep concurrently delegated edits in separate worktrees.

Templates use `stdin_prompt = true` for plain prompt text over stdin or substitute `{prompt}` as one argument, including a `--flag={prompt}` form. The runner launches executables directly. Windows command-line length limits apply to argv prompts such as the sample Antigravity template. To use local LLM classification, start Ollama and run `ollama pull qwen2.5-coder:3b`. A disabled, failed, or slow Ollama request falls back to local keywords. The configurable Ollama URL accepts loopback addresses.

## Host setup

The orchestrator is whichever MCP host drives Santaro: Claude Desktop, Claude Code, Codex, Cursor, or another MCP client. `santaro install-hosts` (below) registers it with every detected host. To add it by hand to Claude Desktop, for example: from Claude Desktop, open **Settings → Developer → Edit Config**. The config file lives at `~/Library/Application Support/Claude/claude_desktop_config.json` on macOS and `%APPDATA%\Claude\claude_desktop_config.json` on Windows. Merge the `santaro-router` entry into the existing `mcpServers` object, then quit and reopen Claude Desktop. [MCP local server setup](https://modelcontextprotocol.io/docs/develop/connect-local-servers)

### Windows

```json
{
  "mcpServers": {
    "santaro-router": {
      "command": "C:\\path\\to\\Santaro\\target\\release\\santaro-router.exe"
    }
  }
}
```

### macOS and Linux

Replace the checkout location with yours. On Linux, use your MCP client's config file.

```json
{
  "mcpServers": {
    "santaro-router": {
      "command": "/path/to/Santaro/target/release/santaro-router"
    }
  }
}
```

In a conversation, enable the router in the **+ → Connectors** menu if your client shows a per-chat connector switch. In the **+** menu, open **Add from Santaro Router** and select `delegate_mode`. If your client exposes the tools without the prompt menu, ask the orchestrating model to use `route_task` for this conversation and give it the absolute working directory.

`toggle_router(enabled: false)` persists a server-wide pause on new routing and failover. Running attempts can finish. Call it with `true` to resume. The server spawns a backend only when handling an accepted `route_task` call.

## Baton and Keegan

Santaro works on its own. [Baton](https://github.com/cepahal/baton) (a live
viewer for agent sessions) and [Keegan](https://github.com/cepahal/keegan) (an
Obsidian second brain with code graphs) are separate downloads that connect
automatically through the [agentlink registry](docs/agentlink.md) in
`~/.agentlink/services/`:

- While it runs, Santaro registers its authenticated loopback feed. Baton shows
  live delegated runs and usage from it, and Keegan's `santaro_activity` tool
  lists recent tasks per project (`GET /v1/tasks?under=<dir>`).
- `open_baton` opens Baton's sidebar using the entry `baton start` registers,
  and starts the Baton daemon if it is absent.
- When a delegated task's working directory is inside a project Keegan indexes,
  the worker's prompt tells it how to query Keegan's code graph first.

SQLite keeps task transitions and raw output chunks in WAL mode; other tools
read them only through the HTTP feed.

## Tools

**`route_task` or `run_local`?** `route_task` is for code changes. It starts the `preferred_model` backend, and on a quota limit or unfinished work it fails over to the other CLIs, so it does not keep work on the local model. To keep a change on the local model, pass `preferred_model: "opencode"`. Santaro pins both opencode's main and `small_model` to the configured `-m` model (through `OPENCODE_CONFIG_CONTENT`), so title and summary requests never go to another provider in opencode.json. A task pinned this way never fails over to a cloud CLI: an unfinished local run gets up to three tries, each told what the last left undone, then stops as `incomplete`. An opencode run whose last step ends without text counts as unfinished; Santaro stops with an error if opencode is not configured rather than picking another CLI. When agy does not finish, Santaro returns the task to the orchestrator to re-split between `opencode` and `claude`. `run_local` is only for shell commands (tests, builds, git status) and never edits code.

| Tool | Inputs and result |
| --- | --- |
| `route_task` | `prompt`, absolute `working_dir`, optional category `task_hint`, optional `preferred_model` (`codex`, `agy`, `claude`, `opencode`), optional booleans `force_override`, `async_mode` and `read_only`, and claims: `files` (edits), `reads` and `intents`. Returns final attempt records or an accepted task ID. |
| `list_claims` | Optional `events`. Live write, read and intent leases (and which runs are isolated) plus recent claim events. |
| `integrate_task` | `task_id` of a `conflict` task and `mode`: `retry`, `three_way` (merge leaving conflict markers) or `discard`. |
| `get_task_status` | `task_id`. Returns elapsed seconds, task state, and each attempt's output tails and exit details. |
| `get_usage_report` | Returns independent window percentages, weekly reset times, cooldowns, attempt counts, and the persisted enabled setting. |
| `calibrate_usage` | `model`, optional `five_hour_pct` and `weekly_pct` used, and optional `reset_window` (`five_hour`, `weekly`, or `both`). The percentage is stored as a measurement of that window, beside the backends' own readings, and holds until the window resets or the backend reports a newer figure. A five-hour calibration clears that model's local cooldown. |
| `toggle_router` | `enabled`. Saves the runtime setting in SQLite. |
| `run_local` | `goal`, absolute `working_dir`, optional `commands`, `background_commands`, `max_steps`, `async_mode`. Runs shell commands through the local Ollama model (`[local]` in the config) so the orchestrator never runs commands itself. Explicit commands run in order and stop at the first failure; destructive commands (force pushes, recursive deletes, Docker prunes, piping to a shell, system paths) are refused. Every command and its output is recorded as a `local` attempt that Baton shows. The model is loaded before the first step with its own 10-minute timeout. Replies are capped at 2048 tokens; a reply that loops, runs past the cap or is not valid JSON is retried with a repeat penalty and then a little temperature, and after three tries the run stops with the reasons. |

## Routing and recovery

- **Local model.** `[backends.opencode]` runs opencode with a local model, such as qwen3.5:4b served by Ollama (thinking off, 32k context). It costs no quota, so routing picks it only when asked (`preferred_model = "opencode"`) or when every cloud CLI is unavailable. Santaro passes it `--dir` and names the working directory in the prompt.
- **Delegation layers.** `routing.max_depth` (default 3) bounds nesting. The orchestrator routes to any backend (layer 1). A layer-1 run gets Santaro tools limited to the other CLIs and opencode (layer 2). A layer-2 run may route only to opencode (layer 3), which gets no tools. Claude gets the tools as an MCP server. Codex (whose `exec` mode cancels MCP tool calls it cannot get approved) and agy (which takes no per-run MCP config) run `santaro-router delegate --dir <dir> --prompt-file <file> [--model …] [--files …] [--reads …] [--intents …] [--read-only]` from its shell. `SANTARO_DEPTH` and `SANTARO_PARENT_BACKEND` carry the layer to each worker's own router, and `SANTARO_WORKER_TASK` names the parent: a subtask neither waits for its parent nor for the parent's file claims. Codex's sandbox cannot write Santaro's state or start the local model's tools, so while a Codex worker runs, its router serves a token-protected loopback relay (`SANTARO_RELAY_URL`, `SANTARO_RELAY_TOKEN`): `delegate` hands the subtask to it, and the router runs it outside the sandbox on the local model in the worker's directory. A `preferred_model` local model is always tried, even right after its own failure or timeout: it has no quota to protect, so a backoff never hands the task to a cloud CLI. When a CLI exits, Santaro gives its output 2 s to drain and then stops whatever it left running (Codex's Windows sandbox can leave a process holding the output open).
- **Claims and isolation.** Each task claims files: `files` are exclusive writes (none means the whole `working_dir`), `reads` are shared reads, and `intents` are soft plans that never block, though overlaps are logged. Claims are leases in the shared database (`claim_lease_seconds`, default 90), renewed while the task runs, so they expire after a crash. A writer that overlaps a live writer or reader in a git repository runs at the same time in an isolated worktree under `<state_dir>/workspaces`. The worktree is snapshotted from the files on disk, including uncommitted and untracked ones, but not ignored ones such as `node_modules`. When it finishes, its changes merge back once no shared-tree claim covers the changed files. If the patch no longer applies, the task ends as `conflict`: the patch stays under `<state_dir>/patches` and the worktree is kept for `integrate_task`. Outside git, an overlapping task waits instead. Every grant, overlap, expiry, merge and conflict is recorded and served at `/v1/claims`.

- `src/main.rs` registers the rmcp tools and `delegate_mode`. Stdout carries MCP messages. The server logs to stderr, and it captures both backend streams separately.
- `src/classifier.rs` uses an optional Ollama call with a deadline and a regex fallback. A supplied `task_hint` skips classification.
- `src/router.rs` prefers the requested backend, then task affinity. Codex handles features, Antigravity handles research and review, and Claude handles hard debugging. For general work, Codex and Antigravity compete by `max(five_hour_pct, weekly_pct)`. Claude is reserved for hard debugging, an explicit preference, or final automatic spillover. The default 20-point Claude penalty also applies when ranking routine spillover suggestions.
- At the configured weekly threshold of 75% by default, a selected backend returns `confirmation_required` with the model, percentage, and available below-threshold spillovers. With the user's approval, pass that model as `preferred_model` and set `force_override: true`, or request an approved spillover. `preferred_model` with `force_override` tries that backend first and waives its threshold, its cooldown and its five-hour limit for that one attempt; later retries go through the gate again. Nothing waives a missing executable. Without `preferred_model`, `force_override` waives the gate for whichever backend is selected. A cooldown or a measured full five-hour window otherwise makes a backend unavailable.
- `src/runner.rs` uses Tokio to read both pipes while the CLI runs. It saves configurable output tails every two seconds by default. Synchronous calls with an MCP progress token receive progress notifications. Background calls return an ID and use polling for subsequent progress. Any buffered output depends on the CLI output format. Quota limits are detected only from stderr and structured CLI error or rate-limit events (never from tool results or assistant text). Delegated prompts request a `SANTARO_STATUS: COMPLETE` or `SANTARO_STATUS: INCOMPLETE` marker in the final answer; the last marker line counts. Incomplete attempts (or empty answers / denied actions without `COMPLETE`) fail over without a cooldown, passing remaining work and a partial-changes warning, and end with task status `incomplete` if no backend completes the work, even when a later attempt fails outright. Completion is read from the backends' JSON output, so a backend configured for plain-text output always reports an empty answer. A quota diagnostic, failure, or timeout sets a backend cooldown and moves to the next eligible CLI. The retry receives the latest stdout tail as diagnostic context.
- Backends with `run_commands = false` are told not to run shell commands and to list the commands to verify instead; the orchestrator then runs them with `run_local`. When a CLI's permission mode refuses a command anyway (Claude `permission_denied`, agy headless auto-deny, Codex approval rejection), the attempt ends `incomplete` with a `PERMISSION_DENIED:` reason naming the command, so the orchestrator can rerun it with `run_local`.
- A quota window's percentage is a measurement or it is nothing. The measurements are the CLIs' own readings, Claude's `rate_limit_event` (five-hour and weekly utilization and reset times) from its stream and Codex `rate_limits` from its rollout files under `~/.codex/sessions` (or `CODEX_HOME`), and the percentages a user enters with `calibrate_usage`. A reading is reported as it stands: local estimates are never added on top of it, because the backend's own report already counts the Santaro runs that produced it. A window with no live measurement reports `null` with source `unknown` rather than a percentage of a placeholder capacity; `get_usage_report` and Baton show the source per window. Local estimates still accumulate as `load`, which ranks backends against each other and never makes one unavailable or trips the confirmation gate. Only a measured five-hour window at 100%, or a cooldown, takes a backend out of routing.
- `src/db.rs` stores state in SQLite WAL mode under `~/.local/share/santaro/state.db` by default. Multiple MCP host connections (Claude Desktop, Claude Code, Codex, ...) share one state directory and serialize quota admission. A running attempt reserves estimated usage. Finished attempt charges age out of the five-hour window individually, and each seven-day cycle starts from its first recorded activity or a manual reset. Usage weights cover a turn cost, prompt and stdout bytes, and elapsed time, and the sample capacities are placeholders, so the units mean nothing outside one backend's own history: a single `stream-json` run can charge several times a backend's whole five-hour capacity. That is why they are reported as `load` and never as a percentage. Enter real `/usage` percentages with `calibrate_usage` to give a window an actual figure.
- After all connections close and the router starts again, `get_task_status` exposes the last durable checkpoint and marks interrupted attempts failed. The orchestrator can inspect partial workspace changes and submit a continuation. Automatic failover reuses the workspace, so external CLI side effects can carry forward. Each saved stream is a bounded byte tail, with size and truncation fields returned alongside its decoded text. On Unix, a hard server crash can leave a subprocess running until it exits.

## Verification

Run `cargo test --locked`. The suite drives the compiled server using JSON-RPC over stdio and runs fixture subprocesses to exercise discovery, gating, progress, timeouts, retries, persistence, and crash recovery. Window expiration and reservation accounting also have direct SQLite coverage.

Backend references [Codex CLI](https://developers.openai.com/codex/cli/reference), [Antigravity headless mode](https://antigravity.google/docs/cli/headless/), [Claude Code CLI](https://code.claude.com/docs/en/cli-reference), and [Ollama generation](https://docs.ollama.com/api/generate).

## Baton MCP App

Install Baton and run `baton start` once so it registers. Restart your MCP host (Claude Desktop, Claude Code, Codex, ...) and invoke the `open_baton` prompt from the chat menu. The launcher starts the Baton daemon if it is absent and reuses a running one.

Overrides, set in the Santaro MCP server environment: `BATON_MCP_APP_HTML` (the sidebar HTML), `BATON_PORT`, `BATON_DAEMON_ENTRY` plus `BATON_NODE` (a daemon Baton did not register), and `BATON_AUTOSTART=0` to manage the daemon yourself. For automatic team connection, pass the usual `--server` and `--name` arguments in `BATON_AUTOSTART_ARGS` as a JSON array and set `BATON_TOKEN` in the Santaro server environment.

### Hosts without MCP App support (Codex, Cursor, ...)

`open_baton` reads the client's `initialize` capabilities. If the host advertises
the MCP Apps extension (`io.modelcontextprotocol/ui`, under `extensions` or
`experimental`), it returns the app as before. Otherwise Santaro starts the Baton
daemon if needed and opens `http://127.0.0.1:<port>/?sidebar`: through the
`desktop` launcher in Baton's registry entry (run with `--sidebar <url>`) when
present, else the OS opener (`cmd /c start`, `open`, `xdg-open`). The tool's reply
says which surface opened and the URL, or the error.

To make "build with Baton" work in each host, run once:

```
santaro install-hosts --dry-run   # preview
santaro install-hosts
```

For each detected host it writes the instructions (Claude Code skill
`~/.claude/skills/build-with-baton/SKILL.md`, Codex skill `~/.codex/skills/build-with-baton/SKILL.md`
plus a marked block in `~/.codex/AGENTS.md`, Cursor rule `~/.cursor/rules/build-with-baton.mdc`)
and adds the `santaro` MCP server to `~/.claude.json`, the Claude Desktop config,
`~/.codex/config.toml` and `~/.cursor/mcp.json` only if no `santaro` entry exists.
Changed files are backed up as `<file>.santaro-bak-<unix time>`; reruns change
nothing. Close the host first, since Claude Code rewrites `~/.claude.json`. The skill tells the agent to call `open_baton`, then delegate with
`route_task` / `run_local` and label runs with the `baton` field.
