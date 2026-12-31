# Santaro Router

A local-first Rust MCP server for any MCP host that orchestrates: Claude Desktop, Claude Code, Codex, or another MCP client. The orchestrating model, whichever it is, can delegate a task in a chosen directory to Codex, Antigravity, or Claude Code. Classification, quota estimates, and task checkpoints stay on this machine. The CLI backends use their own accounts and provider services.

## Build and configure

On Windows, a release ZIP holds `santaro.exe` and `santaro-router.exe`, which need no Visual C++ runtime. Extract it to a folder you will keep and run `.\santaro.exe install-hosts`. To cut a release, set the new version in `Cargo.toml` and `docs/version.md`, push a matching `v` tag, then publish the draft release that the tag builds.

Santaro runs on macOS, Linux and Windows. Use Rust 1.91 or newer and install and authenticate the backends you want (any of Codex, Antigravity, Claude Code). Build the server with `cargo build --release --locked`, or install it onto your PATH with `cargo install --path . --locked`. Keep the `santaro` launcher and `santaro-router` worker together. Use the launcher for MCP and the worker for `delegate`. Windows builds use the `.exe` extension.

With Ollama running, install the stock models once.

~~~sh
ollama pull qwen3.5:0.8b
ollama pull qwen3.5:4b
~~~

Sign in to the CLI backends you plan to use. No config file, OpenCode installation, custom model or provider setup is needed. Santaro embeds [the example configuration](config.example.toml). The default `binary = "auto"` searches PATH and usual install folders, checks required flags, and skips a Windows `codex.exe` that has none of its helper programs beside it. Codex is looked up again at each launch, so an update that moves it is picked up without a restart. Use `list_models` to see the active configuration, detected executables and model checks.

For overrides copy the example to `~/.config/santaro/config.toml` (`%USERPROFILE%\.config\santaro\config.toml` on Windows) or set `SANTARO_CONFIG` to the file. You can use an absolute executable path instead of `auto`. An explicit `SANTARO_CONFIG` wins. Without it, two different files selected by the current config and `LLM_ROUTER_CONFIG` stop startup. Remove the legacy variable from the host. A missing legacy target is ignored when the current file exists.

### Verify a task

Put your instructions in a UTF-8 file. For example, to delegate an edit to the local model from a PowerShell prompt in a trusted project, run

~~~powershell
santaro-router delegate --dir "$PWD" --prompt-file task.txt --model ollama --files src/main.rs --verify "cargo test"
~~~

Leave out `--model` to use the classifier and automatic routing. Pass `--read-only` for a question or review. The CLI prints a JSON digest and exits nonzero on unsuccessful tasks. MCP keeps the structured result and sets `isError` on failures, including failed tasks returned by polling and waiting. An accepted background job still needs a final status check.

Edit tasks need a content change in the declared files or, without a declaration, the project tree. The tree scan skips common build and cache directories. Specify files on large trees or when other processes are writing. Only a supplied `verify` command checks behavior. The host runs this trusted shell command in the task directory, possibly multiple times during repairs. Use a repeatable test that returns a nonzero exit status on failure. Local file tools reject out-of-project paths and respect declared write and read scopes. CLI workers use their own permission systems.

The sample uses Codex workspace-write and the headless edit modes of Antigravity and Claude Code. Each backend enforces its own permissions. Backends can modify files in the supplied working directory, and retries use that same directory. Use trusted directories and keep concurrently delegated edits in separate worktrees.

Templates use `stdin_prompt = true` for plain prompt text over stdin or substitute `{prompt}` as one argument, including a `--flag={prompt}` form. The runner launches executables directly. Windows command-line length limits apply to argv prompts such as the sample Antigravity template. The classifier uses stock qwen3.5:0.8b. Set `[classifier].model` to use another installed model. That model is not offered as a worker unless `[local].model` also names it. An enabled classifier fails loudly if unavailable. Pass task_hint or disable classification to use keywords.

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

**Local work.** Use `preferred_model: "ollama"` for a native local edit. The worker gets a directory listing, file tools, declared inputs, and feedback from `verify`. It has a bounded step budget and never spills to a cloud CLI. The old `opencode` name selects this route unless an explicit OpenCode backend is configured. Legacy custom Santaro variants are excluded. Use `run_local` for shell commands or supply `files` there for native editing.

| Tool | Inputs and result |
| --- | --- |
| `route_task` | `prompt`, absolute `working_dir`, optional category `task_hint`, optional `preferred_model` (`codex`, `agy`, `claude`, `ollama`, `opencode`), optional verification command `verify`, optional booleans `no_failover`, `force_override`, `async_mode` and `read_only`, and claims: `files` (edits), `reads` and `intents`. Returns final attempt records or an accepted task ID. |
| `list_claims` | Optional `events`. Live write, read and intent leases (and which runs are isolated) plus recent claim events. |
| `integrate_task` | `task_id` of a `conflict` task and `mode`: `retry`, `three_way` (merge leaving conflict markers) or `discard`. |
| `get_task_status` | `task_id`. Returns elapsed seconds, task state, and each attempt's output tails and exit details. |
| `get_usage_report` | Returns independent window percentages, weekly reset times, cooldowns, attempt counts, and the persisted enabled setting. |
| `calibrate_usage` | `model`, optional `five_hour_pct` and `weekly_pct` used, and optional `reset_window` (`five_hour`, `weekly`, or `both`). The percentage is stored as a measurement of that window, beside the backends' own readings, and holds until the window resets or the backend reports a newer figure. A five-hour calibration clears that model's local cooldown. |
| `toggle_router` | `enabled`. Saves the runtime setting in SQLite. |
| `run_local` | `goal`, absolute `working_dir`, optional `commands`, `background_commands`, `max_steps`, `async_mode`. Explicit commands stop at the first failure. For edits supply `files` with optional `reads` and `verify` instead of shell arguments. Edit mode returns the same result as `route_task`. |

## Routing and recovery

- **Local model.** Native editing uses the loopback Ollama HTTP API with thinking off and a 16K context. Local requests check the selected model and report memory pressure on Windows and Linux. The default editor is qwen3.5:4b. Set `[local].trace_dir` to a folder to save the full messages of each native edit there as JSONL. It is off by default, and the files contain prompts and source code.
- **Delegation layers.** `routing.max_depth` (default 3) bounds nesting. The orchestrator routes to any backend (layer 1). A layer-1 run gets Santaro tools limited to the other CLIs and Ollama (layer 2). A layer-2 run may route only to Ollama (layer 3), which gets no tools. Claude gets the tools as an MCP server. Codex (whose `exec` mode cancels MCP tool calls it cannot get approved) and agy (which takes no per-run MCP config) run `santaro-router delegate --dir <dir> --prompt-file <file> [--model …] [--files …] [--reads …] [--intents …] [--read-only]` from its shell. `SANTARO_DEPTH` and `SANTARO_PARENT_BACKEND` carry the layer to each worker's own router, and `SANTARO_WORKER_TASK` names the parent: a subtask neither waits for its parent nor for the parent's file claims. Codex's sandbox cannot write Santaro's state or start the local model's tools, so while a Codex worker runs, its router serves a token-protected loopback relay (`SANTARO_RELAY_URL`, `SANTARO_RELAY_TOKEN`): `delegate` hands the subtask to it, and the router runs it outside the sandbox on the local model in the worker's directory. A `preferred_model` local model is always tried, even right after its own failure or timeout: it has no quota to protect, so a backoff never hands the task to a cloud CLI. When a CLI exits, Santaro gives its output 2 s to drain and then stops whatever it left running (Codex's Windows sandbox can leave a process holding the output open). Set `routing.codex_relay = false` to test missing relay handling. Relayed work always targets Ollama. The parent supplies verification commands.
- **A fixed flow.** `SANTARO_CHAIN` is a JSON list of `{"backend", "model"}` layers, at most eight, that replaces the default fan-out. The orchestrator may route to the first layer and to later local layers, each worker to the layer below it, and a Codex worker only to a local one. A worker that has a layer below it is told so at the top of its prompt. `santaro-router plan` reads `{"task", "orchestrator", "workers"}` on stdin and prints such a flow: the classifier says whether one local edit is enough and what kind of work it is, obviously broad tasks are pushed up, and a lead too small to split work (a Haiku, Luna, mini, nano, lite, spark or tiny model, or a local one under 14B) gets only the local agent. Such a model is never put between a lead and the local agent either. With `SANTARO_RECEIPT` set, the orchestrator's router appends a line to that file for each task it accepts.
- **Failure reports.** A delegation that does not complete carries a `Failure report` with `Tried:`, `Failed:` and `Next steps:` on each attempt and on the task, so the next backend, the parent agent and Baton's records all see it. Workers are told to write it. One that stops without it (including after a timeout, crash or context cap) has its own session reopened, without write access, and is required to write it; the task stays running until it answers or three minutes pass. Santaro fills the lines from the attempt's recorded output only when the quota has run out, the request was cancelled or the worker still gives nothing, and says which in the report's heading.
- **Worker limits.** `routing.worker_context_tokens` (default 250000) caps a cloud worker's context: Claude and Codex compact at that size, and an agy run that passes it is stopped as `incomplete`. Local models keep their 16K context. In a project Keegan has indexed, workers can search it but not rebuild it or add notes.
- **Claims and isolation.** Each task claims files: `files` are exclusive writes (none means the whole `working_dir`), `reads` are shared reads, and `intents` are soft plans that never block, though overlaps are logged. Claims are leases in the shared database (`claim_lease_seconds`, default 90), renewed while the task runs, so they expire after a crash. A writer that overlaps a live writer or reader in a git repository runs at the same time in an isolated worktree under `<state_dir>/workspaces`. The worktree is snapshotted from the files on disk, including uncommitted and untracked ones, but not ignored ones such as `node_modules`. When it finishes, its changes merge back once no shared-tree claim covers the changed files. If the patch no longer applies, the task ends as `conflict`: the patch stays under `<state_dir>/patches` and the worktree is kept for `integrate_task`. Outside git, an overlapping task waits instead. Every grant, overlap, expiry, merge and conflict is recorded and served at `/v1/claims`.

- `src/main.rs` registers the rmcp tools and `delegate_mode`. Stdout carries MCP messages. The server logs to stderr, and it captures both backend streams separately.
- `src/classifier.rs` uses an optional Ollama call with a deadline and uses keywords only when disabled. A supplied `task_hint` skips classification.
- `src/router.rs` prefers the requested backend, then task affinity. Codex handles features, Antigravity handles research and review, and Claude handles hard debugging. For general work, Codex and Antigravity compete by `max(five_hour_pct, weekly_pct)`. Claude is reserved for hard debugging, an explicit preference, or final automatic spillover. The default 20-point Claude penalty also applies when ranking routine spillover suggestions.
- At the configured weekly threshold of 75% by default, a selected backend returns `confirmation_required` with the model, percentage, and available below-threshold spillovers. With the user's approval, pass that model as `preferred_model` and set `force_override: true`, or request an approved spillover. `preferred_model` with `force_override` tries that backend first and waives its threshold, its cooldown and its five-hour limit for that one attempt; later retries go through the gate again. Nothing waives a missing executable. Without `preferred_model`, `force_override` waives the gate for whichever backend is selected. A cooldown or a measured full five-hour window otherwise makes a backend unavailable.
- `src/runner.rs` records bounded CLI output and checkpoints. Exits, timeouts, and quota errors are checked separately. CLI completion requires an explicit `SANTARO_STATUS: COMPLETE` final marker and evidence for edit tasks. Unfinished work and quota limits can trigger failover. A launch failure or timeout stops the task. Set `no_failover: true` or use `--no-failover` with a selected backend to forbid substitution. A pinned agy failure returns to the caller. A native Ollama run stops at its tool budget.
- Backends with `run_commands = false` are told not to run shell commands and to list the commands to verify instead; the orchestrator then runs them with `run_local`. When a CLI's permission mode refuses a command anyway (Claude `permission_denied`, agy headless auto-deny, Codex approval rejection), the attempt ends `incomplete` with a `PERMISSION_DENIED:` reason naming the command, so the orchestrator can rerun it with `run_local`.
- A quota window's percentage is a measurement or it is nothing. The measurements are the CLIs' own readings, Claude's `rate_limit_event` (five-hour and weekly utilization and reset times) from its stream and Codex `rate_limits` from its rollout files under `~/.codex/sessions` (or `CODEX_HOME`), and the percentages a user enters with `calibrate_usage`. A reading is reported as it stands: local estimates are never added on top of it, because the backend's own report already counts the Santaro runs that produced it. A window with no live measurement reports `null` with source `unknown` rather than a percentage of a placeholder capacity; `get_usage_report` and Baton show the source per window. Local estimates still accumulate as `load`, which ranks backends against each other and never makes one unavailable or trips the confirmation gate. Only a measured five-hour window at 100%, or a cooldown, takes a backend out of routing.
- `src/db.rs` stores state in SQLite WAL mode under `~/.local/share/santaro/state.db` by default. Multiple MCP host connections (Claude Desktop, Claude Code, Codex, ...) share one state directory and serialize quota admission. A running attempt reserves estimated usage. Finished attempt charges age out of the five-hour window individually, and each seven-day cycle starts from its first recorded activity or a manual reset. Usage weights cover a turn cost, prompt and stdout bytes, and elapsed time, and the sample capacities are placeholders, so the units mean nothing outside one backend's own history: a single `stream-json` run can charge several times a backend's whole five-hour capacity. That is why they are reported as `load` and never as a percentage. Enter real `/usage` percentages with `calibrate_usage` to give a window an actual figure.
- After all connections close and the router starts again, `get_task_status` exposes the last durable checkpoint and marks interrupted attempts failed. The orchestrator can inspect partial workspace changes and submit a continuation. Automatic failover reuses the workspace, so external CLI side effects can carry forward. Each saved stream is a bounded byte tail, with size and truncation fields returned alongside its decoded text. On Unix, a hard server crash can leave a subprocess running until it exits.

## Verification

**Windows and Defender**

Defender quarantined builds between December 16 and 22, 2026. On December 30 a release build passed a custom scan, and a portable Baton package marked as downloaded ran a local task through the router with no detection (security intelligence 1.469.44.0). The cause of the earlier detections is unknown, the executables are unsigned, and no second physical PC has been tested, so a later definition update or SmartScreen may still warn. If Defender quarantines a build, do not add an exclusion: note the detection name and submit the file to Microsoft as a false positive.

The launcher runs the installed router directly. Startup does not rename binaries, create executable copies in a shared temporary folder or invoke Cargo. Close hosts before replacing locked Windows executables.

For a single ordered worker, Baton passes --standalone and --no-failover together with --model and optionally --model-name. The first flag prevents nested worker delegation and the second keeps provider selection under caller control. A Codex relay child only inherits an outer verification command for an identical, nonempty edit scope with the same read-only inputs.

Run `python tests/verify.py` with Python 3.11 or newer to build, run the release test suite, compare the real database SHA-256 before and after, and run the live local exercises. The included tests/mcp_smoke.py checks the launcher, configuration selection, missing-model errors, asynchronous local editing and an independent check of the generated file. Add `--cloud` to exercise the signed-in providers and the relay. Use `--offline-only` to skip all live models.

For real local edits, run `python tests/live.py` after `cargo build --release --locked`. It creates an isolated home without a Santaro config, removes OpenCode from PATH, runs the inventory, ledger, slugify and randomized exercises twice and reruns checks independently. Python 3 and both stock models should be available. The script prints the temporary results directory. To include the authenticated CLIs, run `python tests/live.py --cloud agy claude codex relay-off relay`. This sends synthetic tasks to the selected providers and uses their quotas. Each integration check gets a private Santaro database.

Run `cargo test --release --locked`. The suite drives the compiled server using JSON-RPC over stdio and runs fixture subprocesses to exercise discovery, gating, progress, timeouts, retries, persistence, and crash recovery. Window expiration and reservation accounting also have direct SQLite coverage.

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
