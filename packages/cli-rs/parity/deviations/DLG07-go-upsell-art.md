# DLG07: the Go upsell dialog and promotional steps are removed in the native TUI

## TypeScript

TypeScript shows the `DialogGoUpsell` subscription offer (compact text below 22 rows, with `go_upsell_art` above) on
the first free-limit stop of the day (`packages/tui/src/component/dialog-go-upsell.tsx`, `component/go-upsell-art.ts`,
recorded as P-COMP `E.16/go-upsell`, `E.16/go-upsell-art`, `E.16/go-upsell-art-256`). Its free-limit notice also links
`Upgrade to OpenCode Go → /connect`, and its Go/Console limit and access notices render the action labels and
`opencode.ai/console` links from the refusal metadata (`packages/tui/src/component/usage.tsx`).

## Rust

The native TUI intentionally removes this promotional upsell UI:

- No `DialogGoUpsell` or `go_upsell_art` dialog, and no once-a-day Go offer on `session.step.failed`.
- The free-limit notice keeps its text and `/models` hint but drops the `/connect` upgrade prompt.
- Go/Console limit and access notices keep their status, limit, reset and provider-classification text, but render no
  action labels or Console links.

Functional OpenCode Go support remains: provider ordering, Go usage meters, sign-in/integration auth, CLI auth flows,
server usage endpoints, and prompt restore on limit stops are unchanged.

## Reason

Deliberate product deviation for the native CLI; the generated TypeScript fixtures are left as recorded and are no
longer asserted by Rust tests.
