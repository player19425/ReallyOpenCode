# RO-swarm-chat — Built-in `swarm` and `chat` primary agents

The reference OpenCode server exposes `build`, `plan` and the `general`/`explore` subagents. ReallyOpenCode adds two
built-in primary agents on the server, so they appear everywhere the client lists primary agents (`Shift+Tab` cycle,
`/agents`, the agent picker, Side View pickers and the usage panel):

- **`swarm`**: same tools and default permissions as `build`, plus built-in instructions appended to the system prompt.
  It tells the agent it is in Swarm mode, that non-trivial work should be delegated through the `subagent`/`task` tool
  (`explore` for read-only research, `general` for multi-step work), that it must ask the user how many subagents to
  use when the user did not specify (offering `auto`), and how to partition work, respect Mega Swarm limits, follow up
  through `sessionID`, and integrate/verify results. `agent.swarm.prompt`/`system` (config) is appended after it.
- **`chat`**: plain conversation. The runner returns an empty system prompt (no base OpenCode prompt) and an empty
  tool list, and refuses any stray tool call with "Tools are disabled in chat mode". Its default permissions deny every
  tool action as a second line of defense. An explicit config `agent.chat.prompt` is used as the whole prompt.

The built-in agent catalog in `packages/server-rs/src/api/handlers.rs` returns both as `mode: "primary"`, `hidden: false`.
`packages/server-rs/src/agents.rs` holds the ids and Swarm instructions. No client-side TypeScript counterpart exists;
the TUI needs no special cases because it renders the server's agent catalog.

Also Rust-only: `/storage` lists legacy OpenCode chats with indexed message counts only and loads a legacy chat's
message/part byte footprint on demand (`GET /api/experimental/storage/legacy/{sessionID}`) instead of scanning the
whole legacy database on every open. The legacy database is still only read.
