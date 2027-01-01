# X07: native `/loop` cadence command

**TypeScript.** The TypeScript TUI has no `/loop` slash command, loop dialog, or session loop dock.

**Rust.** The native TUI adds a user-only `/loop` command (group Session, command palette, slash
autocomplete with arguments) and a loop dock above the session prompt. Loops are client-side and
persisted per server in TUI storage under the per-server `loops` key. They repeatedly inject a
prompt with client-minted `SessionMessageID`s on one of four cadences: every turn end (default),
every N turns, once, or a wall-clock interval. Pause, resume, run now, and stop/clear are available
from user commands and a native dialog. No model-facing tool or server API exists, and the agent or
server can only end a turn; only user controls modify a loop, with a user interrupt pausing it and
an execution failure keeping it active with backoff.

**Reason.** The feature must work against both the TypeScript service and the native Rust server
without adding a server-side tool or API, so it lives entirely in the TUI client. The dock is
hidden when a session has no loop, so it does not change existing screens.
