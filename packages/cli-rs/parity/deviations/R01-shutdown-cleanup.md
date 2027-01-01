# R01: shutdown interruption settles cleanup and transcript

TypeScript's store returns early from `on_execution_ended` when a session is interrupted with
`reason: "shutdown"`, leaving running subagent jobs and live tools unsettled until a later read.
Rust deliberately treats shutdown interruption like a normal terminal settlement: it ends subagent
jobs, appends a local `idle` row with `outcome: "interrupted"` and `metadata.reason: "shutdown"`,
invalidates live transcripts and revalidates session info (fixes stale "Working" state after a
service restart/crash).

Recorded differences in the F.7 fold oracle:
- `session.execution.interrupted#shutdown@empty` `messages.ses_a`
- `session.execution.interrupted#shutdown@loaded` `messages.ses_a`
- `session.execution.interrupted#shutdown@loaded` `requests`
