# RO-jailbreaks — `/jailbreaks` prompt library

ReallyOpenCode adds a Rust-only `/jailbreaks` command (and **Tools → Models → Jailbreaks prompt library**) that fetches
the community prompt list from `https://github.com/togg53192-cmd/jailbreaks`:

- On first use it downloads the repository README, parses the markdown tables (provider heading, model, file link,
  description), deduplicates paths, and caches the index at `<cache>/opencode/jailbreaks/index.json`.
- The list is reused from cache on later opens until **Update list from GitHub** is selected in the selector. That
  action re-downloads the README and clears cached prompt files.
- Selecting a prompt downloads its raw file on demand (cached under `jailbreaks/prompts/<hash>.md`) and puts the text
  into the mounted prompt with the cursor at the end, preserving attachments. It does **not** submit or send it; the
  user still reviews and presses Enter. If the input is not mounted, a toast explains that.
- Network access uses the existing `opencode_api::transport` HTTP client (outbound HTTPS only, same platform trust
  store); no credentials or user data are sent. The feature is a convenience wrapper around copying external prompt
  text and does not alter OpenCode's config/database or evaluate/execute prompt content.
- `/modelmenu` and `/jailbreaks` are separate Rust-only slash commands (listed in `tests/all/complete.rs`); the UI text
  is English. Tests: `crates/tui/src/dialogs/jailbreaks.rs` parser/URL unit tests and
  `crates/tui/tests/all/jailbreaks.rs` cached-prompt-into-composer integration test.
