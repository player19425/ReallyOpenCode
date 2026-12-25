# ReallyOpenCode

A CLI-only fork of [OpenCode](https://github.com/anomalyco/opencode) that keeps the terminal coding agent and its native server, rewritten in Rust. No desktop app, no TypeScript TUI, no web services, no Bun/Node runtime required.

> Community fork, not affiliated with or endorsed by the OpenCode team. MIT licensed.

## What's in this repository

| Path | Contents |
| --- | --- |
| `packages/cli-rs` | Native Rust CLI/TUI (`opencode-native`) and its workspace crates |
| `packages/server-rs` | Native Rust server (`opencode-server`) |
| `packages/ai-rs` | Rust AI provider library used by the server |
| `dist/` | Release binaries for Windows x64 and Linux x64 |

## ReallyOpenCode vs. original OpenCode

| Area | Original OpenCode | ReallyOpenCode |
| --- | --- | --- |
| Runtime | TypeScript server/TUI on Bun or Node | Native Rust CLI/TUI and Rust server |
| Scope | Monorepo with desktop app, web app, site, SDKs and more | CLI only; app and other packages removed |
| Startup | JS runtime + background service | Standalone native binaries; no JS runtime needed |
| Server storage | `opencode.db` (TypeScript server) | Isolated `~/.local/share/opencode/native/opencode.db`; real OpenCode DB is never touched |
| Temporary mode | None | `--ephemeral` runs the database in RAM; everything disappears when the process exits |
| Agent self-context | Not exposed as a built-in tool | Built-in `context` tool: session, model limits, token usage, tools and execution route |
| Usage panel | External JS plugin | Native built-in usage panel: cache, context, tools, skills, subagents, speed, model |
| `/loop` | Not built in | User-owned persistent client-side loop engine, per server and session |
| Remote machines | Manual server URL | Saved VPS profiles, SSH tunnels, pairing, `/servers`, config sync |
| Hybrid execution | Not built in | `opencode worker` runs file/shell tools on the PC for a remote server |
| Providers | Config/auth via TS integrations | Native `/providers` manager + credential backend + `auth.json` import |
| Subagent scaling | One job watcher per job, polling every 25 ms | Single event-driven dispatcher; 500-job test passes without per-job polling |
| Promo/upsell | OpenCode Go links and upgrade prompts | Removed |
| Platforms | Multiple, via Bun/Node or desktop bundles | Prebuilt Windows x64 and Linux x64 (glibc) native binaries |

The native client still reads the standard OpenCode config paths and can connect to an installed TypeScript service when present. If no service is running, it starts `opencode-server` automatically.

## Quick start

### Windows x64

```powershell
cd dist\windows-x64
.\opencode.exe
.\opencode.exe C:\path\to\project
.\opencode.exe --standalone --prompt "Hello" --print-logs
```

### Linux x64 (glibc)

```sh
cd dist/linux-x64
chmod +x opencode opencode-server
./opencode
./opencode /path/to/project
./opencode --standalone --prompt "Hello" --print-logs
```

### Ephemeral RAM mode

```powershell
.\opencode.exe --ephemeral        # private server, in-memory SQLite, nothing saved
.\opencode-server.exe --ephemeral # server only
```

```sh
./opencode --ephemeral
./opencode-server --ephemeral
OPENCODE_NATIVE_EPHEMERAL=1 ./opencode --standalone
```

`--ephemeral` requires the native server and cannot be combined with `--server` or `--service`. Project files edited by tools remain real project files; only application state is ephemeral.

## Main features

- Native TUI: streaming transcript, tool calls, diffs, file picker, images/video, clipboard, embedded terminals, subagents and permissions.
- **Side View (`F6` / `/side`)**: several chats in one screen — left/right columns for 2–3 panes, a 2×2 grid for 4, 3 columns for 5–6, and `alt+s` cycles auto / columns / stacked layouts. It lives below OpenCode's top session tab strip (like browser split tabs): clicking a top tab or pressing `ctrl+tab` switches the focused pane's chat while Side View stays open, and the strip follows the focused pane. Each pane can use a different server (main connection, local service, or any saved SSH/URL profile) and has its own prompt, transcript (real Markdown/user bubbles/tool rows) and event stream, plus the same context indicator as the main prompt (ring, percent, tokens, cache hit and cost). `alt+←/→` focus, `alt+↑` chat picker, `alt+↓` server picker, `alt+g` subagent/session picker, `alt+n` new chat, `alt+t` temporary chat, `alt+w` close pane, `alt+shift+←/→` reorder panes, `esc` stop the running turn, inline permission prompts with `y` allow once / `a` always / `n` reject.
- **Subagents from Side View**: click any `subagent`/`task` tool row (or use `alt+g`) to open that child session in the pane. It gets a normal composer, so you can reply to a finished subagent or continue the conversation yourself; the top tab strip keeps the chat's root session highlighted.
- **Timestamps**: timestamps on messages, assistant parts and tool calls in the main chat and in Side View panes, with seconds and 24-hour or 12-hour clocks (`off` / `24h HH:MM:SS` / `12h hh:MM:SS AM/PM`) in Settings → Session → Timestamps; rows older than 24 hours also show the exact date `DD/MM/YYYY`.
- **ReallyOpenCode settings (separate file)**: settings OpenCode doesn't have live in `~/.config/opencode/reallyopencode.json`, never in `opencode.jsonc`/`cli.json`; OpenCode keeps full compatibility. The Settings dialog edits them alongside OpenCode's own settings:
  - **Mega Swarm** (off by default): lets a subagent invoke nested subagents. `Max subagents per agent` limits total children a session may spawn, `Max active subagents` limits concurrent children, and `Max chain depth` limits nesting (e.g. 3 = root → child → grandchild → great-grandchild). The native server reads the same `reallyopencode.json` (global `~/.config/opencode/reallyopencode.json` or project `reallyopencode.json` / `.opencode/reallyopencode.json`).
- **Temporary chats (`/temp` or `alt+t` in Side View)**: a scratch chat that is deleted automatically when its pane closes or when the TUI exits; it is not restored on restart.
- Agents: `build`, `plan`, subagents via `subagent`/`task`, background jobs and persistent execution recovery.
- Built-in tools: `read`, `write`, `edit`, `patch`, `grep`, `glob`, `list`, `bash`, `webfetch`, `websearch`, `todowrite`, `subagent`, `task`, `context`, `generate_image`.
- **Image generation with third-party APIs**: `generate_image` works like OpenCode's tool and supports OpenAI-compatible `/images/generations` hosts (plus built-in OpenAI image models). Configure a provider with `api: "openai-compatible"`, `options.baseURL`, `options.apiKey` and a model with `type: "image"`; the agent then calls `generate_image` and images are saved to the project (or `path`). The stateless HTTP endpoint is `POST /api/experimental/generate/image`.
- Multi-server: `opencode server add|list|use|remove|status|pair|disconnect`, SSH tunnels and `/servers` in the TUI.
- Config sync: `opencode sync config --server <profile> --push|--pull [--dry-run] [--force]`.
- Native pairing: `POST /api/pair`, `GET /auth/connect/{code}`, HMAC-SHA256 session tokens compatible with TypeScript OpenCode.
- Providers and MCP: `/providers`, `/connect`, external stdio/HTTP MCP servers, config reload without restart. Provider detail can **Refresh models from API** (`/v1/models`, plus ApiX `/apix/models/info` with context, limits, modalities, prices and reasoning variants) or **Add model manually**; an ApiX preset targets `https://apixx.playersito.cat/v1` and its reasoning levels map to `reasoning_effort`.
- **Upgrades**: `opencode upgrade [--check] [version]` updates from ReallyOpenCode's GitHub releases (`github.com/player19425/ReallyOpenCode`, tags `vX.Y.Z` or `cli-rs-vX.Y.Z`) and handles both the dist `opencode` + `opencode-server` layout and the legacy native layout.
- **Server indicator**: shown once per screen in the bottom-right corner (home status bar, session sidebar footer, or prompt footer when the sidebar is hidden) and in `/debug` — e.g. `● Rust server 0.2.3` (green) versus `● TS 2.5.1` (amber). By default the fork starts a private standalone native server, so the original TypeScript client/server can run beside it without either side replacing the other; set `OPENCODE_NATIVE_SERVICE=1` for the shared background-service mode. `GET /api/info` reports `"runtime": "rust"` for native servers, and legacy model `variants` maps in config are normalized to the canonical array shape so model catalogs decode correctly.
- **Legacy sessions accept prompts**: catalog endpoints echo the requested `location[directory]`, so sessions stored with another directory spelling (e.g. Windows legacy sessions using `/`) load their agents, models and commands and Enter sends normally.
- Account-only `/usage` command removed. `/stats` works on `opencode-server` directly and has an async client-side fallback when an older TypeScript server returns 500.
- `/loop` syntax:

```text
/loop <prompt>                 every turn
/loop every 2 turns <prompt>   every N turns
/loop 5m <prompt>              timed
/loop once <prompt>            one shot
/loop status | pause | resume | stop | clear | run
```

- Worker:

```sh
opencode worker --server <profile> --root C:\local\project --remote-root /srv/project
```

### Image generation example

```jsonc
{
  "provider": {
    "my-images": {
      "name": "Third-party images",
      "api": "openai-compatible",
      "options": {
        "baseURL": "https://api.example.com/v1",
        "apiKey": "{env:MY_IMAGE_API_KEY}"
      },
      "models": {
        "image-model": { "name": "Image Model", "type": "image" }
      }
    }
  },
  "experimental": {
    "image_generate": { "model": "my-images/image-model" }
  }
}
```

The agent calls `generate_image` with `prompt` and optionally `images` (local paths or URLs for edits/references), `aspect`, `resolution`, `model` and `path`. `generate_image` asks for permission by default (configure `"permission": { "generate_image": "allow" }` to auto-approve).

## Data and paths

ReallyOpenCode keeps OpenCode's XDG layout and never writes the TypeScript database `~/.local/share/opencode/opencode.db`. In standalone mode the native server keeps its own database (`native/opencode.db`) and opens the TypeScript database **read-only** so existing OpenCode chats remain visible; when you send a message to an old chat, that session and its transcript are copied once into the native database so the conversation can continue there. Old transcripts load in cursor pages as you scroll up, deleting an old chat hides it in the native database without touching the TypeScript one, and local standalone clients upload their terminal environment per session for shells and tools. Its own settings are isolated in `<config>/opencode/reallyopencode.json` (defaults: timestamps `time`, context indicator `on`, Mega Swarm `off` with 5 children / 5 active / depth 3); OpenCode configs also support `mcp.servers` and the native server reads them.

| What | Path |
| --- | --- |
| Config | `~/.config/opencode` (`opencode.jsonc`, `cli.json`, `service.json`, `skills`, `command`, `plugins`) |
| Data | `~/.local/share/opencode` (`auth.json`, `log`, `storage`, …) |
| State | `~/.local/state/opencode` (`service.json`, `session.json`, `model.json`, …) |
| Native server DB | `~/.local/share/opencode/native/opencode.db` |
| Ephemeral DB | In-memory SQLite; discarded on exit |

Environment overrides: `OPENCODE_CONFIG_DIR`, `XDG_*_HOME`, `OPENCODE_CONFIG_CONTENT`, `OPENCODE_NATIVE_DB`, `OPENCODE_NATIVE_EPHEMERAL`.

## Build from source

Requirements: Rust (the CLI pins `1.99.1` in `packages/cli-rs/rust-toolchain.toml`), Bun only to download OpenTUI's static library, and on Windows MSVC Build Tools.

### Windows x64

```powershell
# From a shell with vcvars64.bat loaded
cd packages\cli-rs
bun run script/opentui-native.ts --quiet
cargo build --release --bin opencode-native --no-default-features --features script
cd ..\server-rs
cargo build --release --bin opencode-server
```

### Linux x64

```sh
cd packages/cli-rs
bun run script/opentui-native.ts --quiet
cargo build --release --bin opencode-native --no-default-features --features script
cd ../server-rs
cargo build --release --bin opencode-server
```

Cross-compiling from Windows to `x86_64-unknown-linux-gnu` works with Zig `0.14.1` as `cc`, `ar` and linker, using `OPENTUI_LIB_DIR=.opentui/v0.9.18/x86_64-unknown-linux-gnu` after `bun run script/opentui-native.ts --target x86_64-unknown-linux-gnu`.

More details: [`dist/windows-x64/README-WINDOWS.md`](dist/windows-x64/README-WINDOWS.md) and [`dist/linux-x64/README-LINUX.md`](dist/linux-x64/README-LINUX.md).

## License

MIT. Fork of OpenCode; original license and notices are preserved.
