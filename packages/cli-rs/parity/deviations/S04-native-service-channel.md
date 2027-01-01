# S04: native service uses its own channel beside TypeScript OpenCode

TypeScript OpenCode registers its background service in `~/.local/state/opencode/service.json` and stores its
config in `~/.config/opencode/service.json` (channel `latest`).

Rust: when the selected server is the native `opencode-server` and `OPENCODE_CHANNEL` is unset, `Local` (the
`opencode service`/`pair` commands) uses channel `reallyopencode`: registration
`service-reallyopencode.json`, config `service-reallyopencode.json`, default port derived from that channel. This
keeps the native background service from colliding with a live TypeScript OpenCode service: `pair --remote` and
`service set remote true` configure/start the native service, never discover/reuse/stop the TypeScript one, and the
native `ensure` path refuses to adopt a non-`rust` service found under another channel. `OPENCODE_CHANNEL` still
overrides the channel explicitly; non-native servers keep the original shared channel semantics.

Reason: `opencode pair --remote` in the native client previously reused the TypeScript service when it was already
running, so the pairing link opened the other app's chats instead of the native server. `pair --remote` carries over
`remoteAccepted` from the shared channel on first use, writes the route into the native channel's service config,
starts the native service, and attaches the OpenTunnel route there (see `C41-pair-remote-channel.md`).
