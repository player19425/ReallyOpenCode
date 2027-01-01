# RO-process-controls — Search slash, process controls, history trimming, MCP over SSH and extra settings

ReallyOpenCode-only additions; the reference TypeScript client has no counterpart for these commands, endpoints or
settings rows. They are kept outside OpenCode's config/database.

## TUI commands and dialogs

- `/search` is a slash alias of the existing in-session Find command (`session.find`, `/find`, `<leader>f`, `super+f`).
  Find is no longer gated behind the `session-find` experiment flag (the experiment row remains for dialog parity, but
  Find is always available). `Case-sensitive search` (`reallyopencode.search.case_sensitive`) switches the matcher from
  case-insensitive to exact-case.
- `/stopserver` (`ro.stopserver`, aliases `/stop-server`, `/killserver`): confirms (unless
  `reallyopencode.chat.confirm_stop_server` is off), posts `POST /api/experimental/server/stop` and quits the TUI after
  the server acknowledges. The native server (`main.rs`) gains a shutdown watch channel so the endpoint triggers its
  normal graceful shutdown: active runs settle, `sessions().shutdown_all()`, `mcp().shutdown()` (MCP/LSP children) and
  process exit with service/stdio cleanup.
- `/killallsubagents` (`ro.killallsubagents`, aliases `/killsubagents`, `/stopagents`): dialog offers **This chat's
  active subagents** and **All active subagents in every chat**, or uses `reallyopencode.subagents.kill_scope`
  (`ask`/`session`/`all`). `POST /api/experimental/killallsubagents` collects descendant sessions and running subagent
  jobs, cancels jobs (non-quiet) and stops active child sessions deepest-first; top-level chats are never stopped.
- `/compact` opens a dialog instead of compacting immediately: **Compact (keep full history)**, **Compact and delete
  older history** (`POST /api/session/{id}/compact {"trim":true}`), and **Delete history before last compaction**
  (`POST /api/session/{id}/trim`). `SessionService::compact_with` puts `trim` in the compaction inbox payload; the
  runner trims before the new completed compaction when requested or when `reallyopencode.compaction.trim_after` is on.
  Trimming uses `Store::last_completed_compaction` (SQLite JSON lookup) and `Store::delete_messages_before` in a
  transaction; the summary and later messages stay and the transcript reloads on `session.compaction.ended`.
- Fork dialog adds **Full session · keep only from last compaction** only when the open session has a completed
  compaction, preserving the TypeScript dialog layout in chats without one; it forks the full session and then calls
  `/trim` on the fork.
- Storage adds **Compress old chats…** (`POST /api/experimental/storage/compress {"days":N}`): trims messages before
  each inactive chat's newest completed compaction summary, never deletes chats or summaries, skips chats without a
  compaction, and runs `PRAGMA optimize`.
- Settings adds ReallyOpenCode-only rows (all under `reallyopencode` in `reallyopencode.json`):
  `compaction.auto`, `compaction.threshold`, `compaction.keep_recent`, `compaction.trim_after`,
  `subagents.kill_scope`, `mcp.ssh_mode`, `storage.archive_days`, `search.case_sensitive`,
  `chat.confirm_stop_server`.

## MCP over SSH devices

- `reallyopencode.mcp.ssh_mode` defaults to `local`: MCP servers stay on the PC where they are installed; calls run
  locally while file/shell tools run on the SSH device.
- `remote`: `McpManager` opens the same configured stdio MCP servers and remote HTTP MCP clients through the active
  `SshExecutor` on the persistent SSH session. The remote Python helper (`ssh_device.py`) gains internal ops
  `_mcp_start`, `_mcp_send`, `_mcp_poll`, `_mcp_close`, `_mcp_http`:
  - stdio: `subprocess.Popen(command, shell=False)` in the SSH user's session, explicit env only, stdout/stderr reader
    threads, non-blocking queue polled by Rust; cleanup kills process groups on close/EOF/signal;
  - HTTP: outbound `urllib` from the SSH device only, http/https URLs only, redirects refused, size caps and timeouts,
    explicit configured headers only;
  - no listener or port is opened on the device and no inbound exposure is added. The mode can be overridden with
    `OPENCODE_SSH_MCP_MODE=local|remote`.
- The helper source is sent as the first stdin line over SSH instead of a command-line argument, avoiding argv exposure
  and Windows command-line length limits.

## Security notes

All new API routes are added to the protected router (same Basic-auth middleware as existing endpoints) and the native
server still binds `127.0.0.1` by default; standalone servers keep their per-launch random password. No changes are made
to `~/.local/share/opencode/opencode.db`, `opencode.jsonc` or `cli.json`.
