# RO-parity-scenarios

The `app::scenarios` replay is kept for selective regression checks (`PARITY_SCENARIO=<step>/<name>`), but its
recorded frames and write logs come from upstream OpenCode's UI before ReallyOpenCode's intentional changes: native
Usage panel on by default, compact footer context usage without the old ring/turns, clickable footer hints, home
**Tools** menu, custom theme menu actions, and Side View/session changes. Several recordings therefore differ in
footer/home/tab frames or extra read requests, and a full replay also waits the recording settle timeout on every
mismatch.

The test is marked `#[ignore]` for the fork. Individual scenarios close to the fork UI (for example `E.1/home`,
`E.1/home-narrow`, `E.1/continue`) can still be run directly with `PARITY_SCENARIO`; Home checkpoints mask the last
three rows for the added Tools footer.
