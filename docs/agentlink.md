# agentlink: how Baton, Santaro and Keegan find each other

Baton, Santaro and Keegan are separate downloads. Each one runs on its own;
when more than one is installed they connect automatically through a small
registry folder in your home directory. Nothing is sent off the machine, and
no tool needs another to be installed or running.

## Where

`~/.agentlink/services/<name>.json` (`%USERPROFILE%\.agentlink\services` on
Windows). Set `AGENTLINK_HOME` to use another folder; every tool honours it.

## Format (version 1)

```json
{
  "version": 1,
  "name": "santaro",
  "pid": 4242,
  "mcp": { "command": "/abs/path/santaro-router", "args": [], "env": {} },
  "http": { "url": "http://127.0.0.1:53211", "token": "…" },
  "launch": { "command": "/abs/path/node", "args": ["/abs/path/index.js", "start"], "env": {} },
  "info": {}
}
```

| Field     | Meaning                                                                                                                      |
| --------- | ---------------------------------------------------------------------------------------------------------------------------- |
| `version` | Format version. Readers ignore entries with any other version.                                                               |
| `name`    | `baton`, `santaro` or `keegan`; equals the file name.                                                                        |
| `pid`     | The process holding the live endpoint, or `null`.                                                                            |
| `mcp`     | How an MCP client starts this tool's stdio server.                                                                           |
| `http`    | A live loopback endpoint and its bearer token, while the tool runs. Readers accept only `127.0.0.1`, `localhost` or `[::1]`. |
| `launch`  | How to start the tool in the background (Baton's daemon).                                                                    |
| `info`    | Tool-specific details, below.                                                                                                |

Writers replace the file atomically and make it owner-only on macOS and Linux,
since it can hold a token. On shutdown a tool clears `pid` and `http` but keeps
`mcp`/`launch`, so the others can still start it.

### `santaro`

Written by the router whenever it owns its state directory.
`info.stateDir`, and `info.routes`: `/v1/events?after=<id>` (the run feed),
`/v1/usage` (quota and token usage) and `/v1/tasks?under=<dir>&limit=<n>`
(recent delegated tasks whose working directory is inside `dir`) and `/v1/claims`
(live file claims of delegated runs and recent claim events). All routes
need `Authorization: Bearer <token>`.

### `keegan`

Written by `keegan setup`, `keegan add`, `keegan rebuild` and every
`keegan serve`. `info.vault` (the Obsidian vault), `info.projects`
(`[{ "name", "root" }]`, the indexed source folders), `info.cli` (how to run
`keegan search <project> "<question>"` from a shell) and `info.tools`.

### `baton`

Written by `baton start`. `http.url` is the local viewer,
`launch` starts the daemon, and `info.mcpAppHtml` is the built MCP App
sidebar (`pnpm build:mcp-app`), when present.

Optional `desktop` (`{command, args}`) opens Baton's desktop window. Santaro runs it
with `--sidebar <url>` appended when a host cannot render the MCP App; without it
Santaro opens `http://127.0.0.1:<port>/?sidebar` with the OS URL opener.

## Who uses what

| Reader  | Reads   | For                                                                                                                                |
| ------- | ------- | ---------------------------------------------------------------------------------------------------------------------------------- |
| Baton   | santaro | Live delegated runs and usage (HTTP feed), and the router binary for **New delegation**.                                           |
| Baton   | keegan  | The vault and project list for orchestrator instructions, and Keegan's MCP server for `search_project`.                            |
| Santaro | baton   | `open_baton`: the sidebar HTML, the daemon port, and how to start the daemon.                                                      |
| Santaro | keegan  | When a delegated task's working directory is inside an indexed project, the worker's prompt says how to query Keegan's code graph. |
| Keegan  | santaro | `santaro_activity`: recent delegated tasks inside a project.                                                                       |

Environment variables still win over the registry: `SANTARO_BINARY` /
`SANTARO_CONFIG` in Baton, and `BATON_PORT`, `BATON_MCP_APP_HTML` and
`BATON_DAEMON_ENTRY` in Santaro.
