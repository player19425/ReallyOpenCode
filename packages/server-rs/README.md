# opencode-server-rs — ReallyOpenCode native server

The OpenCode server (HTTP API, session runner, persistence and tools) rewritten in Rust. It is the server-side
counterpart to `packages/cli-rs` (the native CLI/TUI client) and `packages/ai-rs` (the provider SDK). The goal is a
single native binary, `opencode-server`, that speaks the same `/api/*` protocol and SSE event stream as the TypeScript
`@opencode/server`, so the native client and the TypeScript client can both talk to it.

> Status: early but functional. The core session loop, tools, permissions, persistence, events and the main client
> bootstrap endpoints work and are covered by tests. Many advanced endpoints (MCP wiring, plugins, LSP, worktrees,
> PTYs, automation, machine links, forms, voice, videos, etc.) are still pending — see [Status](#status).

## Build and run

```sh
cd packages/server-rs
cargo build
cargo run -- --port 0 --password secret
```

On Windows, Cargo needs the MSVC environment (the `cc` crate builds `ring` and bundled SQLite). Run from a
"x64 Native Tools Command Prompt for VS", or wrap the command:

```powershell
$vcvars = 'C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat'
cmd /c "call `"$vcvars`" >nul && cargo test"
```

### CLI

```
opencode-server [serve] [options]
  --hostname <host>      Interface to bind (default 127.0.0.1)
  --port <port>          Port; 0 picks a free port (default 0)
  --password <password>  Basic-auth password for user "opencode" (or OPENCODE_PASSWORD)
  --directory <path>     Working directory (default current directory)
  --database <path>      SQLite database path (default under the data directory)
  --stdio                Print one ready line ({"url":"http://..."}) and exit when stdin closes
  -h, --help             Help
  -v, --version          Version
```

`--stdio` is the standalone protocol used by `packages/cli-rs/crates/service`: the server binds a port, prints one
JSON line `{"url":"http://127.0.0.1:<port>"}`, keeps the password from `OPENCODE_PASSWORD`, and stops when the parent
closes stdin.

Authentication: when a password is set, every route requires HTTP Basic credentials `opencode:<password>` in the
`authorization` header, or base64 credentials in `?auth_token=` (used by media URLs). Without a password, auth is off.

### Storage footprint

The dev profile sets `debug = false` and `incremental = false` to keep the `target/` directory small (roughly
300–500 MB for the full dependency graph). The SQLite database lives at `$OPENCODE_DATA_DIR/opencode.db`, else
`$XDG_DATA_HOME/opencode/opencode.db` (`%LOCALAPPDATA%\opencode\opencode.db` on Windows), else
`~/.local/share/opencode/opencode.db`.

## Architecture

| Module | Responsibility |
| --- | --- |
| `src/main.rs` | Argument parsing, listener bind, graceful shutdown, `--stdio` lease, TLS provider init |
| `src/state.rs` | `AppState` / `ServerOptions`: one `Arc` handle over every service |
| `src/api/` | Axum router, Basic auth middleware, SSE `/api/event`, handlers (sessions, models, providers, agents, fs, vcs, …) |
| `src/config.rs` | Global + project `opencode.json(c)` loading, JSONC comments/trailing commas, deep merge, `{env:}`/`{file:}` substitution |
| `src/store.rs` | SQLite persistence (`sessions`, `messages`, `inbox`, `session_events`, `kv`) with per-session ordering |
| `src/events.rs` | Fan-out event bus behind `GET /api/event` (`server.connected` + JSON event frames) |
| `src/session.rs` | Session CRUD, inbox admission/delivery, transcript reads, fork, shell stub, active-run registry |
| `src/runner.rs` | The agent loop: builds `opencode_ai::Request`s from durable history, streams text/reasoning/tool input, executes tools, persists messages, emits durable + live events, retries/step limits |
| `src/providers.rs` | Resolves `providerID/modelID` to `opencode_ai::Model` (typed OpenAI/Anthropic/Google handles, generic OpenAI-compatible providers, config overrides) and lists wire `ModelInfo`/`ProviderInfo` |
| `src/permission.rs` | Rule evaluation (`allow`/`ask`/`deny`, wildcards), pending `permission.asked` requests, replies and in-memory "always" approvals |
| `src/tools/` | Built-in tools: `read`, `write`, `edit`, `list`, `grep`, `glob`, `bash`, `webfetch`, `patch`, `todowrite` (+ dynamic MCP tools) |
| `src/compaction.rs` | Context estimation, compaction planning and history flattening for summaries |
| `src/skills.rs` | Discovery of `SKILL.md` skills (project + global) |
| `src/commands.rs` | Slash commands from config and `.opencode/command/*.md`, with `$ARGUMENTS` expansion |
| `src/mcp.rs` | MCP client (stdio + streamable HTTP) that registers remote tools in the tool registry |

Design notes:

- **Wire compatibility over internal compatibility.** The SQLite schema is a new, simple document-plus-index schema
  (JSON columns), not the TypeScript Drizzle schema. It does not read an existing TS database yet.
- **Provider SDK reuse.** LLM calls go through `packages/ai-rs` (`opencode-ai`), which already covers 38 providers and
  streaming/compaction semantics in Rust.
- **Generated wire types.** `opencode-api-types` (generated from `@opencode/protocol` for the Rust client) is used
  directly for `ModelInfo`/`ProviderInfo`/etc. so shapes stay aligned with the client's decoder.
- **Events.** Live events are JSON frames over SSE; durable session events carry `{aggregateID, seq, version}` and are
  appended to `session_events` for replay (`GET /api/experimental/session/:id/log`).

## API coverage

Implemented (or partially implemented):

- Server/location: `GET /api/info`, `GET /api/location`, `POST /api/location/reload`, `GET /api/event` (SSE + `types` filter)
- Agents/models/providers: `GET /api/agent`, `/api/agent/:id`, `/api/model`, `/api/model/default`, `/api/provider`, `/api/provider/:id`
- Sessions: list/create/get/patch/delete, fork, switch agent/model, prompt, synthetic, compact, interrupt, background, view,
  messages + message get, context, diff (empty), inbox list/cancel/update, permission list/get/reply, form stubs,
  experimental log/export/import/stats, wait
- Permissions: request list, saved stubs, `permission.asked`/`permission.replied` flow, reply endpoint
- Filesystem: `GET /api/fs/list`, `/api/fs/find`, `/api/fs/read/*` (confined to the location), `POST /api/experimental/fs/write`
- VCS: `GET /api/vcs`, `/base`, `/status`, `/branch`, `/diff` (empty), `POST /api/vcs/init`
- Config/listings: `/api/config` (empty array), `/api/config/shell`, `/api/command`, `/api/skill`, `/api/plugin`, `/api/integration`,
  `/api/mcp`, `/api/form`, `/api/reference`, `/api/usage`, `/api/websearch/provider`, worktree/shell stubs
- Tools: read, write, edit, list, grep, glob, bash, webfetch, patch, todowrite, MCP remote tools

Not yet implemented (returns stub/error or 404):

- Plugins/SDK runtime, MCP resources/elicitation, LSP diagnostics and formatters
- Server-managed PTYs/shells, persistent PTYs, worktree creation, automation, push, machine links, spaces, blobs, artifacts
- Forms, questions, voice/video/image generation endpoints, experimental browser tunnel
- Provider OAuth/auth flows, models.dev live refresh, saved permissions persistence
- Compaction provider-native replacement windows (summary-only for now), revert file snapshots, subagent `task` tool
- Reading existing TypeScript SQLite databases (new schema only)
- Plugins' JSON-RPC (`/api/rpc`), ACP (the client has it; server side not needed)

## Tests

```sh
cargo test            # 113 unit tests + 8 HTTP integration tests
cargo test --test api
cargo test --test events
```

- `src/**/tests` — store, config, permission, providers, tools (fs, search, shell, web, patch, todo), runner + compaction,
  sessions, MCP, skills, commands, extra session handlers
- `tests/api.rs` — real listener + SQLite: info/agents/models, session lifecycle/prompt, Basic auth, fs list/find/read + traversal guard
- `tests/events.rs` — SSE `server.connected`, event filtering, inbox events, auth on the stream, permission round-trip

## Relationship to the TypeScript server

`packages/server-rs` is a parallel implementation, not yet wired as the default server for the npm CLI. To try it with
the native client, build `opencode-native` from `packages/cli-rs` and point it at the Rust server (`--server http://127.0.0.1:<port>`
or `OPENCODE_TS_BIN=opencode-server` once the standalone invocation matches). Both read the same `opencode.json(c)`
configuration layout (paths, model string, agents, permissions), so a session created against the Rust server uses the
user's real config.
