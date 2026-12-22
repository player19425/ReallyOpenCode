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
  --service              Run as the registered background service (spawned by opencode-native)
  --cors <origin...>     Accepted for CLI compatibility
  -h, --help             Help
  -v, --version          Version
```

`--stdio` is the standalone protocol used by `packages/cli-rs/crates/service`: the server binds a port, prints one
JSON line `{"url":"http://127.0.0.1:<port>"}`, keeps the password from `OPENCODE_PASSWORD`, and stops when the parent
closes stdin.

`--service` is the shared background-service protocol: it reads the per-channel service config
(`<config>/service.json`, or `service-<channel>.json`, where `<config>` is `~/.config/opencode`), applies its `env`
map, picks `--port` > config `port` > the channel default port (`49374` for the shared channels, remapped on Windows),
uses/persists the service password, binds, and writes the registration file `<state>/service.json`
(`{id, version, url, pid, password}`, mode 0600, `<state>` = `~/.local/state/opencode`). A watcher re-reads the registration every 5 s and shuts down gracefully if another instance replaced it; on a
clean exit it removes the registration only if it is still its own. Existing CLI-only flags such as `--print-logs`,
`--log-level` and `--reload` are accepted and ignored.

### Minimal TypeScript footprint

The native stack is Rust end to end: `opencode-native` (client/TUI, `packages/cli-rs`) + `opencode-server` (this
crate) + `opencode-ai` (provider SDK, `packages/ai-rs`) + `opencode-local`/`opencode-api` and the Rune desktop
(`packages/desktop`). No Bun, Node or TypeScript runtime is needed for the default flow.

The client (`opencode-native`) resolves its server in this order:

1. `OPENCODE_SERVER_BIN` (path to `opencode-server`),
2. an `opencode-server` binary beside the client executable,
3. `opencode-server` on `PATH`,
4. fallback: the TypeScript server (`OPENCODE_TS_BIN`, bundled `opencode`, `opencode` on `PATH`).

Its `serve` and `acp` commands use the same native-server resolution, and the default build ships script plugins only
(`default = ["script"]`): TypeScript/Bun TUI plugins are opt-in (`--features ts`). The remaining TypeScript touchpoints
are intentional and external:

- **MCP servers**: OpenCode is the MCP *client*; the servers configured under `mcp.*` are separate programs you choose
  (frequently `npx`/Node packages). That external JS/TS is expected and unavoidable.
- **TS-only delegated commands** if you invoke them (`plugin add`, `uninstall`, `upgrade`, remote-access pairing) fall
  back to the TypeScript `opencode` binary when installed; core TUI, sessions, tools, skills, commands and `serve` do
  not.

To run fully native, build both binaries and keep them in the same directory:

```sh
cargo build --manifest-path packages/server-rs/Cargo.toml --bin opencode-server
# build opencode-native in packages/cli-rs (needs OpenTUI's native library, see packages/cli-rs/README.md)
```

Authentication: when a password is set, every route requires HTTP Basic credentials `opencode:<password>` in the
`authorization` header, or base64 credentials in `?auth_token=` (used by media URLs). Without a password, auth is off.

### Paths and storage

The server uses the real OpenCode directories on every platform (the same XDG layout the TypeScript CLI uses, including
on Windows):

| What | Path |
| --- | --- |
| Config | `$OPENCODE_CONFIG_DIR`, else `$XDG_CONFIG_HOME/opencode`, else `~/.config/opencode` (`opencode.json(c)`) |
| Data | `$XDG_DATA_HOME/opencode`, else `~/.local/share/opencode` (`auth.json`, `log/`, `storage/`, …) |
| State | `$XDG_STATE_HOME/opencode`, else `~/.local/state/opencode` (`service.json`, `cli.json` TUI state, …) |
| Native DB | `<data>/native/opencode.db` (override with `OPENCODE_NATIVE_DB`; `:memory:` supported) |
| Service config/registration | `<config>/service.json` and `<state>/service.json` (shared channels) |

The native server deliberately keeps its document-schema SQLite database under `<data>/native/opencode.db` and
**ignores `OPENCODE_DB`**: it never opens or writes the TypeScript database (`<data>/opencode.db`), so existing chats
and sessions from the TypeScript CLI are left untouched. Provider API keys are read from config, environment variables,
and the real `auth.json` (`~/.local/share/opencode/auth.json`) as a fallback. `OPENCODE_CONFIG_CONTENT` inline JSON is
merged after the config files.

The dev profile sets `debug = false` and `incremental = false` to keep the `target/` directory small (roughly
300–500 MB for the full dependency graph).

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
cargo test            # 118 unit tests + 9 integration tests
cargo test --test api
cargo test --test events
cargo test --test service
```

- `src/**/tests` — store, config, permission, providers, tools (fs, search, shell, web, patch, todo), runner + compaction,
  sessions, MCP, skills, commands, extra session handlers, service registration/config
- `tests/api.rs` — real listener + SQLite: info/agents/models, session lifecycle/prompt, Basic auth, fs list/find/read + traversal guard
- `tests/events.rs` — SSE `server.connected`, event filtering, inbox events, auth on the stream, permission round-trip
- `tests/service.rs` — spawns `opencode-server serve --service`: registration file, authenticated `/api/info` (pid/version),
  persisted password, and graceful shutdown when the registration is replaced

## Relationship to the TypeScript server

`packages/server-rs` is the preferred server for the native Rust client (`packages/cli-rs`): `opencode-native` looks
for `opencode-server` first (env `OPENCODE_SERVER_BIN`, beside the executable, or on `PATH`) for both the background
service (`serve --service`) and standalone (`serve --stdio --port 0`) modes, and falls back to the TypeScript `opencode`
binary only when no native server is found. Both implementations read the same `opencode.json(c)` layout (paths, model
string, agents, permissions) and share the same registration/service-config files, so a session created against the Rust
server uses the user's real config. The TypeScript npm CLI and packages remain in the repository for upstream parity
and optional TS-only commands, but the default native runtime does not need them.
