# ReallyOpenCode CLI repository

This repository is a CLI-only fork of OpenCode. It contains only:

- `packages/cli-rs` — native Rust CLI/TUI (`opencode-native`) and its Rust workspace crates.
- `packages/server-rs` — native Rust server (`opencode-server`).
- `packages/ai-rs` — Rust AI library used by the native server.
- `dist/` — release binaries and distribution notes.

Do not reintroduce the desktop app, the TypeScript TUI/CLI, web services, SDKs or the rest of the OpenCode monorepo.

## Build

- Client: from `packages/cli-rs`, run `bun run script/opentui-native.ts --quiet`, then
  `cargo build --release --bin opencode-native --no-default-features --features script`.
- Server: from `packages/server-rs`, run `cargo build --release --bin opencode-server`.
- On Windows run Cargo from a shell with `vcvars64.bat` loaded.
- Linux target used for releases: `x86_64-unknown-linux-gnu`.

## Testing and style

- Run package checks/tests from the package directory, never from the repository root.
- Preserve real OpenCode paths/config/chats. The native server keeps its own database under
  `~/.local/share/opencode/native/opencode.db` and never writes `~/.local/share/opencode/opencode.db`.
- Keep `/loop` user-owned and client-side; never expose a model-facing loop tool.
- Prefer in-process async work for subagents; avoid per-subagent OS processes or threads.
- Use semantic theme tokens in TUI code, not raw colors.
- Follow the detailed package guides in `packages/cli-rs/AGENTS.md` and `packages/ai-rs/AGENTS.md`.
