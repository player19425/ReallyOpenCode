# RO-devices-ssh — Unified devices hub and native SSH devices

The reference OpenCode client only connects to one OpenCode server per client. ReallyOpenCode adds a unified device
hub and a native SSH device mode; both are Rust-only, so no client-side TypeScript counterpart exists.

- `/devices` (command `server.manage`, aliases `/servers`, `/device`, `/remote`): one list for **This PC (local)** and
  every saved device profile, with live status, latency and version. Enter switches the TUI (persisted active profile
  + `tui-server-switch.json` relaunch), `a` adds, `p` pairs, `e` edits, `t` tests, `s` syncs config, `x` stops a
  tunnel and `d` removes. The add wizard offers **SSH device (nothing to install)**, **SSH tunnel**, **URL** and
  **pairing**.
- `ProfileKind::SshDevice` (`"ssh-device"` in `servers.json`): the local native server is started privately with
  `OPENCODE_SSH_TARGET` / `_ROOT` / `_KEY` / `_PORT` / `_NAME` and routes file, search, shell, inline-shell and
  `/api/fs/*` operations over one persistent SSH session to a small `python3` JSON-lines helper. The remote host needs
  only `ssh`, `python3` and standard Unix tools — no OpenCode server/worker is installed there.
- The local server keeps its real local working directory for spawning local MCP servers/git/config discovery while
  sessions, catalogs and tools use the remote root.
- Profile probing for SSH devices opens `ssh ... true`; while the dialog is open it is not re-polled every 8 seconds
  to avoid opening a fresh SSH session per refresh. Side View pane picker supports SSH devices too (each pane gets
  its own private local server + persistent SSH session).
- CLI: `opencode server add <name> --ssh user@host --ssh-device [--ssh-key ...] [--directory ...]`,
  `server status` reports SSH reachability and `python3`, `server list` shows `ssh-device`.
- `/machines` is titled **Workers & PCs** (same aliases) and focuses on `opencode worker` PCs for a remote server.

Tests: `tui/tests/all/server_dialog.rs` (discoverability, hub, switching, wizard) and `server-rs` unit tests for SSH
tool routing/default root; `tests/all/complete.rs` records the `/servers` alias declaration.
