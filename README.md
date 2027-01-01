# ReallyCode

A CLI-only fork of [OpenCode](https://github.com/anomalyco/opencode) that keeps the terminal coding agent and its native server, rewritten in Rust. No desktop app, no TypeScript TUI, no web services, no Bun/Node runtime required.

> Community fork, not affiliated with or endorsed by the OpenCode team. MIT licensed.

## What's in this repository

| Path | Contents |
| --- | --- |
| `packages/cli-rs` | Native Rust CLI/TUI (`opencode-native`) and its workspace crates |
| `packages/server-rs` | Native Rust server (`opencode-server`) |
| `packages/ai-rs` | Rust AI provider library used by the server |
| `dist/` | Release binaries for Windows x64 and Linux x64 |

## ReallyCode Mobile

The Android app for ReallyCode lives in its own private repository,
`player19425/ReallyCode-Mobile` (not linked to any upstream repository). It keeps the normal
OpenCode mobile client look and flows, works against both a ReallyCode server and an OpenCode
TypeScript server, and adds **Settings → ReallyCode**:

- **Resilient Network** (on by default): patient retries and timeouts, waiting for the network,
  and longer handling of `Retry-After` for unstable links.
- **Prefetch Recent Chats** (off by default): background transcript warming for the newest chats.
- **Show Thinking** on by default (switch also under Settings → Sessions).
- Home session list no longer fails when `/api/project` or `/api/session/active` is unavailable,
  and long replies parse Markdown off the main thread.
- The native server compresses JSON responses (gzip/brotli) for slow links.

## ReallyCode vs. original OpenCode

| Area | Original OpenCode | ReallyCode |
| --- | --- | --- |
| Runtime | TypeScript server/TUI on Bun or Node | Native Rust CLI/TUI and Rust server |
| Scope | Monorepo with desktop app, web app, site, SDKs and more | CLI, native server and the separate ReallyCode Mobile Android app |
| Startup | JS runtime + background service | Standalone native binaries; no JS runtime needed |
| Server storage | `opencode.db` (TypeScript server) | Isolated `~/.local/share/opencode/native/opencode.db`; real OpenCode DB is never touched |
| Temporary mode | None | `--ephemeral` runs the database in RAM; everything disappears when the process exits |
| Agent self-context | Not exposed as a built-in tool | Built-in `context` tool: session, model limits, token usage, tools and execution route |
| Usage panel | External JS plugin | Native built-in usage panel: cache, context, tools, skills, subagents, speed, model |
| `/loop` | Not built in | User-owned persistent client-side loop engine, per server and session |
| Multi-device | Original OpenCode server only | `/devices` hub to switch between this PC and VPS devices; SSH-tunnel servers, URL/pairing profiles, Side View per-pane devices, and **native SSH devices** that need nothing installed on the remote host |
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
- **Side View (`F6` / `/side`)**: several chats in one screen — left/right columns for 2–3 panes, a 2×2 grid for 4, 3 columns for 5–6, and `alt+s` cycles auto / columns / stacked layouts. Each pane is framed as its own OpenCode-style window: a quiet 1-cell rule separates columns/rows, the focused pane has an accent marker (`▌ N Title`) and raised header, the header shows only the compact `● ready/working` status plus icon controls, timestamps appear once per message, and the pane footer uses OpenCode's compact `tokens (percent%) · cost · agents` format. It lives below OpenCode's top session tab strip (like browser split tabs): clicking a top tab or pressing `ctrl+tab` switches the focused pane's chat while Side View stays open, and the strip follows the focused pane. Each pane can use a different device (main connection, local service, SSH-tunnel server, SSH device or URL profile; `alt+↓` or pane menu → **Choose server**) and has its own prompt, transcript (real Markdown/user bubbles/tool rows, expandable reasoning) and event stream, plus scoped sidebar/plugin slots, queued prompts, loop dock, forms, permissions, inline find highlighting, shell mode, drafts, paste (text/image), file mentions and a context indicator in OpenCode's `tokens (percent%)` format. `alt+←/→` focus, `alt+↑` chat picker, `alt+↓` server picker, `alt+g` subagent/session picker, `alt+n` new chat, `alt+t` temporary chat, `alt+w` close pane, `alt+shift+←/→` reorder panes, `esc` stop the running turn, inline permission prompts with `y` allow once / `a` always / `n` reject; a permission prompt leaves the composer mounted (press `alt+p` to focus its choices).
- **Home Tools menu**: click **Tools** in the home footer (or run `ro.tools` from the palette) for Settings, Side View, Fake Context, Mega Swarm, **Devices & servers**, **Workers & PCs**, Models & subagents, Dubias, Storage, Export to OpenCode, Notifications, themes and Settings without typing a slash command.
- **Subagents from Side View**: click any `subagent`/`task` tool row (or use `alt+g`) to open that child session in the pane. It gets a normal composer, so you can reply to a finished subagent or continue the conversation yourself; the top tab strip keeps the chat's root session highlighted.
- **Mega Swarm tree (`/swarm`)**: the subagent popup shows the real tree with branch connectors, agent names, click-to-fold branches, right-click actions, clickable footer controls, mouse wheel and an `n/total` counter. Per-subagent controls: **✉ Message** (or `alt+m`) sends an individual real prompt to the selected subagent and wakes it if idle; **Pause/Resume** (or `alt+p`) stops that subagent, marks it `paused` in session metadata and keeps it visible in the Active tree, then resumes it with a continuation prompt; **Stop** (`ctrl+d` / context menu) cancels the branch's jobs and interrupts its sessions deepest-first. All options are clickable in the row context menu and footer, with keys as shortcuts. `/swarm` (or Settings → Mega Swarm) is a clickable panel with presets and limits. The server supports deep nesting, hundreds of children (0 = unlimited up to 1024/1024/64), job pruning, ordered cancellation, restart recovery (`max_restart_resumes`) and `join`.
- **Fake Context (`/fakecontext`)**: visual, click-driven context editor. Toggle visual mode and click messages/parts to edit text, thinking or tool calls, create/delete/insert messages, create fake subagents, and undo or reset all changes. Edits are persisted transactionally; the model receives them as genuine tokenized context (with no "edited by user" wrapper), and reasoning is forwarded through provider-native fields.
- **Dubias (`/dubias`)**: full model-fingerprint tester using the configured OpenCode/OpenCode-compatible providers. A clear 3-step clickable flow (1 choose models → 2 test settings → 3 progress and results) with **live streaming numbers**: while samples stream, the progress screen refreshes about 4 times per second showing overall percent/bar, current model/round, each live sample's `count/expected` and the numbers arriving in real time (last numbers per sample), plus cancel-at-any-time, ranked results with confidence/evidence, raw response/prompt/analysis/tokenizer viewers, JSON/CSV export, history and reference download/refresh. Server engine and API live under `packages/server-rs/src/dubias` and `/api/experimental/dubias`; `progress.liveSamples` carries the streaming numbers to any client.
- **Export to OpenCode (`/convertback`)**: creates an independent transfer JSON copy with fresh IDs (never writes the original OpenCode database), so divergent native chats can be imported into OpenCode without touching either database.
- **Storage (`/storage`)**: English, detailed storage hub. **Storage details** shows both database paths, file sizes, stored conversation bytes, chat counts and message totals. Native chats have **Browse native chats**, **Largest native chats**, **Archive inactive chats…** (7/30/60/90 days with bulk archive), **Compress old chats…** (keeps each old chat's newest completed compaction summary and later messages, removes only the older messages it replaced; chats without a compaction are untouched), and **Archived chats** (restore); every action confirms and explains that archiving hides chats without deleting messages, freeing disk space or touching OpenCode. Legacy OpenCode storage is read-only with fast indexed counts; selecting an OpenCode chat shows its details and computes its exact message/part footprint on demand, with **Replace from OpenCode…** to import the current OpenCode transcript.
- **Compact and history trimming**: `/compact` opens a dialog with **Compact (keep full history)**, **Compact and delete older history** (summarize, then delete the messages the new summary replaces), and **Delete history before last compaction** (remove messages older than the newest completed compaction now). The summary and all messages after it stay; OpenCode's database is never touched. The Fork dialog (`/fork`) adds **Full session · keep only from last compaction** when a completed compaction exists. Compaction and trim endpoints are authenticated like the rest of the API.
- **Search in chat (`/search`, alias `/find`)**: the in-session search bar (same find engine as Side View) is available by default with `<leader>f` / `super+f`, `/find` and `/search`; it searches prompts, assistant text and compaction summaries, highlights and jumps to matches, and follows the **Case-sensitive search** setting.
- **Process controls**: `/stopserver` asks for confirmation (configurable), then stops the whole connected server — active runs, subagents, MCP/LSP children and the server process itself — and closes ReallyCode; it never touches the original OpenCode app or its database. `/killallsubagents` lets you choose **This chat's active subagents** or **All active subagents in every chat** (or a default scope in Settings), cancels running jobs and stops nested subagents deepest-first while top-level chats stay open.
- **Session titles and retries**: the first prompt in an untitled chat generates a short, natural session title with OpenCode's title prompt (using the `title` agent model or legacy `small_model`, falling back to the chat model) and renames it without hijacking a manual rename; clearing the title with `/rename` regenerates one. Provider calls retry automatically with exponential backoff (`2s → 10s`, 10 retries by default) and honour `Retry-After`; the retry line appears in the transcript and settings are under Settings → Retry.
- **Notifications**: `/notifications`, Settings rows, and the clickable in-app toast. Mode `off` / `toast` / `system` / `both`, focus rule (`blurred` / `always`), per-event toggles (chat done, permission/question, error, background), optional sound with volume, and a **Test** button. Uses Windows Toast (WinRT via hidden PowerShell), Linux `notify-send`, and OSC fallback. Stored in `reallyopencode.json`.
- **Timestamps**: timestamps on messages, assistant parts and tool calls in the main chat and in Side View panes, with seconds and 24-hour or 12-hour clocks (`off` / `24h HH:MM:SS` / `12h hh:MM:SS AM/PM`) in Settings → Session → Timestamps; rows older than 24 hours also show the exact date `DD/MM/YYYY`.
- **Usage panel**: native sidebar Usage panel shows Context (tokens, percent, cache, cost), Turns (counted inside Usage → Context), tools/skills/agents/subagents, speed and model. Settings → Usage panel (or `usage.enabled` in `reallyopencode.json`, default `true`) hides it completely. The prompt footer always shows compact context usage (`176.6K (17%) · $3.11`) when available.
- **Theme editor (`/themes`)**: the theme picker adds **Create custom theme**, **Manage custom themes** and **Import theme**. The clickable wizard edits name, base theme, mode, semantic token categories, colors (hex/palette/swatches) with live preview, and saves OpenCode-compatible `themes/<slug>.json`; manage edit/duplicate/export/import/delete; Escape restores the opening theme.
- **ReallyCode settings (separate file)**: settings OpenCode doesn't have live in `~/.config/opencode/reallyopencode.json`, never in `opencode.jsonc`/`cli.json`; OpenCode keeps full compatibility. The Settings dialog edits them alongside OpenCode's own settings:
  - **Mega Swarm** (off by default): lets a subagent invoke nested subagents. `Max subagents per session` limits total non-archived children a session may spawn, `Max active subagents` limits concurrent children, and `Max chain depth` limits nesting (e.g. 3 = root → child → grandchild → great-grandchild). Limits allow dozens by default (64 children / 64 active / depth 3; 0 = unlimited, capped at 1024/64) and enabling Mega Swarm never lowers configured limits. The native server reads the same `reallyopencode.json` (global `~/.config/opencode/reallyopencode.json` or project `reallyopencode.json` / `.opencode/reallyopencode.json`).
  - **Agent messaging** (`agent_messaging`, off by default): optional sibling-to-sibling message delivery between agents; when enabled, the subagent popup exposes **Send message** and the optional `agent_message` tool, with sibling validation and loop protection. Delivery is passive on the recipient's next step (never auto-wakes or auto-runs tools).
  - **Model roles** (`models`): customize which model each role uses without touching OpenCode config: `chat` (model for new top-level chats), `subagent` (default subagent model), `subagent_policy` (`auto` = main agent may choose per subagent call, fallback to `subagent`/agent/parent; `inherit` = same model as the chat/parent; `fixed` = always the configured `subagent` model) and `subagent_overrides` (per-agent models, e.g. `{"explore":"provider/fast-model"}`). Edit from **Settings → Models**, the clickable **All model roles…** panel or `/model-roles`; values are `"provider/model"` (optional `#variant`).
  - **Jailbreaks prompt library (`/jailbreaks`)**: fetches the prompt list from `github.com/togg53192-cmd/jailbreaks` once and caches it under `<cache>/opencode/jailbreaks/` until **Update list from GitHub** is chosen. The selector lists every prompt grouped by provider; selecting one downloads (or reuses its cached) prompt text and puts it into the active input box **without submitting** — review it and press Enter yourself. Cached prompt files are cleared on update.
  - **Model menu (`/modelmenu`)**: per-model or **Global defaults (all models)** request overrides saved under `reallyopencode.model_menu`: `temperature` (0–2), `top_p` (0–1), `max_tokens`, and a custom `system_prompt` with `system_position` = `after` (append after OpenCode's prompt), `middle` (between OpenCode's base prompt and agent instructions), `before` (prepend before OpenCode's prompt), or `replace` (replace OpenCode's prompt entirely for that scope). Model entries inherit any unset field from global defaults; the native server applies them live to chat requests. The multiline editor saves with Ctrl+S, Esc goes back, and an empty value clears the override.
  - **Compaction**: `Auto-compact` (on/off), `Auto-compact threshold` (40–95% of model context), `Messages kept beside summary`, and `Delete history after compact` (automatically trim replaced messages after every successful compaction, manual or automatic).
  - **Subagents**: `Kill-all subagents scope` (`ask`, this chat only, or every chat) for `/killallsubagents`.
  - **MCP**: `SSH device MCP mode` — **This PC (local)** keeps MCP servers on your computer where they are installed (default), or **SSH device (remote)** runs the configured stdio MCP servers and outbound HTTP MCP clients on the SSH device over the persistent SSH session (no listening ports or public exposure; remote HTTP is outbound-only with http/https validation and redirect refusal).
  - **Storage**: default archive/compress inactivity window (7/30/60/90 days).
  - **Search**: case-sensitive `/search` and Find in session.
  - **Retry**: automatic retries for rate limits, transient provider/network failures, dropped streams and timeouts (`enabled`, `max_retries`, `base_delay_ms`, `max_delay_ms`, `timeout_retries`; exponential backoff, `Retry-After` respected up to 15 minutes, and a separate timeout-retry limit). Retry attempts show as scheduled retries in the transcript.
  - **System**: confirmation for `/stopserver`.
  - **Usage panel** (`usage.enabled`, on by default), **Side View timestamps/context indicator**, and **Notifications** (`mode`, `when`, `events`, `sound`, `volume`).
- **Temporary chats (`/temp` or `alt+t` in Side View)**: a scratch chat that is deleted automatically when its pane closes or when the TUI exits; it is not restored on restart.
- **Agents**: `build`, `plan`, `swarm` and `chat` (switch with `Shift+Tab`, `/agents` or the agent picker). `swarm` is build with orchestration instructions: it knows it is in Swarm mode, plans and delegates non-trivial work to subagents (`explore`, `general`), asks how many subagents to use when the user did not specify, follows the configured Mega Swarm limits and integrates/verifies results. `chat` is plain conversation: no tools and no OpenCode system prompt (an explicit `agents.chat.prompt` override is still honored). Subagents run via `subagent`/`task`, background jobs and persistent execution recovery.
- Built-in tools: `read`, `write`, `edit`, `patch`, `grep`, `glob`, `list`, `shell` (alias `bash`, with PowerShell support and background/timeout metadata), `webfetch`, `websearch`, `todowrite`, `subagent`, `task`, `agent_message` (optional), `context`, `generate_image`.
- **Image generation with third-party APIs**: `generate_image` works like OpenCode's tool and supports OpenAI-compatible `/images/generations` hosts (plus built-in OpenAI image models). Configure a provider with `api: "openai-compatible"`, `options.baseURL`, `options.apiKey` and a model with `type: "image"`; the agent then calls `generate_image` and images are saved to the project (or `path`). The stateless HTTP endpoint is `POST /api/experimental/generate/image`.
- **Devices hub (`/devices`, alias `/servers`, `/device`, `/remote`)**: one place to see and switch devices. **This PC (local)** and every saved VPS/server profile appear together with live online/offline status, latency and version (SSH-device status shows reachable/failed). Enter switches the TUI to that device (it relaunches cleanly and reopens the requested chat when available), `a` adds a device, `p` pairs, `e` edits, `t` tests, `s` syncs config, `x` stops an SSH tunnel and `d` removes. Connection types are clearly labelled: **SSH device (nothing to install)**, **SSH tunnel (OpenCode server on the host)**, **URL + password/token**, and **pairing link/code**. Side View pane picker (`alt+↓`) can put each pane on a different device, including SSH devices.
- **Native SSH devices (no ReallyCode on the VPS)**: an SSH-device profile keeps **one long-lived SSH session open** and sends newline-delimited JSON requests through it, so tool calls reuse the same connection instead of opening a new SSH session each time (it reconnects lazily if the link drops). The remote host only needs `ssh`, `python3` and standard Unix tools — no OpenCode server, worker or binary is installed there. The local native server/DB/providers stay on this PC; `read`, `write`, `edit`, `list`, `glob`, `grep`, `shell`/`bash`, inline shell commands, the file browser (`/api/fs/list|find|read|write`) and the default workspace directory all run on the remote host over that persistent session. Add one from the **Devices** wizard or CLI:

```sh
opencode server add vps --ssh ubuntu@3.94.149.102 --ssh-device --directory /home/ubuntu/project
opencode server status vps
opencode server use vps
```

- **Continue a chat on another device**: switch devices while a chat is open (`/devices`, Enter) — the same chat reopens on the new device. Its working directory adapts to the active device when you continue it (remote root on the VPS, local workspace on the PC), so `read/write/edit/grep/shell` run where you chose; `/sessions` with `ctrl+a` (all projects) finds chats from other devices, and Side View panes can keep one chat on the PC and another on the VPS simultaneously. The original OpenCode app still uses its own server, database and UI untouched.
- **MCP on SSH devices (secure by default)**: Settings → MCP → **SSH device MCP mode** has two choices. **This PC (local)** (default) keeps MCP servers on this computer, so calls run where the servers are installed and nothing MCP-related is sent to the device. **SSH device (remote)** runs the same configured stdio MCP servers and outbound HTTP MCP clients on the SSH device: requests travel only over the existing persistent SSH stdin/stdout pipe, stdio processes are spawned without a shell, remote HTTP MCP calls are outbound-only with http/https validation and redirect refusal, and **no port, listener or public endpoint is opened on the device**. If a remote command is not installed, `/mcps` reports a clear error telling you to install it on the device or switch back to This PC. The mode is stored in `reallyopencode.json` (`mcp.ssh_mode`) and switching it reloads MCP connections without restarting the server.
- **Workers & PCs (`/machines`, aliases `/workers`, `/fleet`)**: a live dashboard refreshed every 2 seconds showing every PC worker running `opencode worker` (`ready` / `working` / `offline`), its roots, tools, `busy/concurrency` load, available long-poll slots, platform/version, call/failure counts, last duration and last error. Click a worker to copy its ID or disconnect it; copy a ready worker command for any saved server profile. Workers are for running tools on PCs for a remote server; devices (including native SSH devices) live in `/devices`. `opencode server add|list|use|remove|status|pair|disconnect|worker` manage profiles and connections; config sync: `opencode sync config --server <profile> --push|--pull [--dry-run] [--force]`.
- **Native pairing and OpenTunnel**: `POST /api/pair`, `GET /auth/connect/{code}`, HMAC-SHA256 session tokens compatible with TypeScript OpenCode. `opencode pair` works locally; `opencode pair --remote` (and `opencode service set remote true`) attaches the **native** background service to the device's OpenTunnel route with the shared `~/.local/share/opentunnel/default` identity and prints the HTTPS pairing link/QR. TLS terminates locally, the tunnel is outbound-only (no inbound port), and it never starts the TypeScript OpenCode app. When `OPENCODE_CHANNEL` is unset the native service uses its own `reallyopencode` channel (`service-reallyopencode.json` registration/config) so it coexists with an already-running TypeScript OpenCode service on `service.json` and never reuses or stops it; the browser page is OpenCode's web client, but it is connected to the native server (check `/api/info` → `"runtime": "rust"`).
- Providers and MCP: `/providers`, `/connect`, external stdio/HTTP MCP servers, config reload without restart. Provider detail can **Refresh models from API** (`/v1/models`, plus ApiX `/apix/models/info` with context, limits, modalities, prices and reasoning variants) or **Add model manually**; an ApiX preset targets `https://apixx.playersito.cat/v1` and its reasoning levels map to `reasoning_effort`.
- **Upgrades**: `opencode upgrade [--check] [version]` updates from ReallyCode's GitHub releases (`github.com/player19425/ReallyCode`, tags `vX.Y.Z` or `cli-rs-vX.Y.Z`) and handles both the dist `opencode` + `opencode-server` layout and the legacy native layout.
- **Server runtime and `/debug`**: the TUI and one-shot commands always use their own private standalone native server (`opencode-server serve --stdio`), so the original TypeScript client/service is never stopped, restarted or replaced (even on a version mismatch); set `OPENCODE_NATIVE_SERVICE=1` to opt into the shared background-service mode. The old footer/sidebar server badge text was intentionally removed for OpenCode UI parity; `/debug` still reports the runtime/version (e.g. `Rust server 0.3.12` vs `TS 2.5.1`) and `GET /api/info` reports `"runtime": "rust"`. Legacy model `variants` maps in config are normalized to the canonical array shape so model catalogs decode correctly.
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

- **Hybrid execution worker** (`opencode worker`): an outbound PC worker that long-polls a server and runs file/shell tools for sessions under its `--remote-root`. It runs up to `--concurrency` calls at once (default 2, max 16), advertises its version/platform, derives a stable per-machine/mapping ID (hostname + server + paths) so relaunches replace the old registration, and reconnects with backoff. The server routes each call to the longest matching root, prefers the least-loaded ready worker, supports multiple concurrent long-poll slots per worker, reports health/load/last error in `GET /api/experimental/worker`, and can disconnect a worker with `DELETE /api/experimental/worker/{id}`:

```sh
opencode worker --server <profile> --root C:\local\project --remote-root /srv/project --concurrency 2
```

### Reliability and language
- **English UI**: all ReallyCode-only dialogs and messages are in English (Devices, Workers & PCs, Dubias, Storage, Fake Context, Models & roles, Notifications, Import/Export, the theme wizard and machine notifications).
- **No hidden stalls on large OpenCode databases**: `/storage` lists legacy chats with indexed counts and loads per-chat byte sizes on demand; legacy sync uses a cheap per-session stamp so unrelated writes in the shared OpenCode database no longer re-read and hash a huge transcript; legacy transcript parts are fetched in batches instead of one query per message; chat reads stay responsive after the first sync.
- **Lean history and queries**: compaction trimming and old-chat compression use SQLite JSON lookups and a single transactional delete, clear stale fake-context undo rows, run `PRAGMA optimize`, and the compact/trim dialogs refresh the transcript from a single message reload instead of re-reading every session. The SSH helper source is streamed inside the SSH stdin stream rather than passed on a command line (no argv exposure and no Windows command-line length limit).
- **Security**: every new endpoint (`/api/experimental/server/stop`, `/api/experimental/killallsubagents`, `/api/experimental/storage/compress`, `/api/session/{id}/trim`) lives behind the existing auth middleware and the server's default loopback bind; remote MCP uses only the outbound SSH session and outbound HTTP from the device, never inbound listeners.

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

ReallyCode keeps OpenCode's XDG layout and never writes the TypeScript database `~/.local/share/opencode/opencode.db`. In standalone mode the native server keeps its own database (`native/opencode.db`) and opens the TypeScript database **read-only** so existing OpenCode chats remain visible. Legacy chats are pulled into the native copy automatically only when the native copy is still identical to the last import (read-only pull sync; divergence is preserved and never overwritten); `/storage` shows OpenCode data read-only. `/convertback` exports a native chat as an independent transfer JSON with fresh IDs (never a write to the legacy DB). Old transcripts load in cursor pages as you scroll up, `/storage` archives/restores native chats reversibly without deleting messages or touching OpenCode's DB, and local standalone clients upload their terminal environment per session for shells and tools. Its own settings are isolated in `<config>/opencode/reallyopencode.json` (defaults: usage panel `on`, Side View timestamps `time` and context indicator `on`, agent messaging `off`, Mega Swarm `off` with 64 children / 64 active / depth 3, notifications `mode` inheriting `attention.notifications`); OpenCode configs also support `mcp.servers` and the native server reads them.

| What | Path |
| --- | --- |
| Config | `~/.config/opencode` (`opencode.jsonc`, `reallyopencode.json`, `cli.json`, `service.json`, `themes/`, `skills`, `command`, `plugins`) |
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
