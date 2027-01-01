# X05 — Native machines & workers fleet

The reference TUI has no dashboard for the native hybrid-execution workers and saved remote server profiles. The
native client adds `/machines` (`machines.open`, aliases `/workers` and `/fleet`) and a Tools → **Machines & workers**
entry.

Reason: the Rust fork's multi-machine system combines outbound PC workers (`opencode worker`, whose calls the server
routes by directory root) with client-side saved server profiles/SSH tunnels. `/servers` manages profiles but did not
show the live worker fleet, concurrency, load or failures.

What the dialog does:

- Summarises connected workers (online count, running calls, active profile) and refreshes every two seconds while
  open.
- Lists each worker with state (`ready`, `working`, `offline`), roots, tools, `busy/concurrency` load, available
  long-poll slots, platform/version, call/failure counts, last duration and last error.
- Clicking a worker opens actions: copy ID or disconnect it from the registry.
- Lists saved remote server profiles and lets the user open the existing `/servers` manager or copy a ready
  `opencode worker` command for a profile.
- Adds no TypeScript parity expectations: this is a native-only surface, and the Rust-only slash list in
  `tests/all/complete.rs` records its exact declaration.

The server worker bridge also accepts up to 32 concurrent long-poll slots per worker (`--concurrency`, default 2),
routes to the least-loaded ready worker with the longest matching root, reports load/health/last error in
`GET /api/experimental/worker`, supports `DELETE /api/experimental/worker/{id}`, and derives a stable per-machine/mapping
worker ID (hostname + server + paths) so relaunches replace the old entry instead of accumulating offline rows.
