# RO-model-roles — Model role assignments in ReallyOpenCode settings

The reference OpenCode config has no separate chat/subagent model-role policy. The fork adds a separate
`reallyopencode.json` section:

```json
{
  "models": {
    "chat": "provider/model",
    "subagent": "provider/model",
    "subagent_policy": "auto",
    "subagent_overrides": { "explore": "provider/model" }
  }
}
```

- `chat` sets the model for new top-level chats when no explicit model is passed (empty = server default).
- Subagent precedence: per-agent `subagent_overrides` always win. Then:
  - `inherit`: the parent session model;
  - `fixed`: the configured `subagent` model, falling back to the parent;
  - `auto` (default): an explicit tool `model`, then the configured `subagent` model, then the agent config model,
    then the parent. Existing behavior when no model setting is configured is unchanged.
- Invalid or unavailable configured models fall back safely.
- The Settings dialog adds a Rust-only **Models** category (`Chat model`, `Subagent model`,
  `Subagent model policy`, `All model roles…`), a clickable model picker panel, and the palette/slash command
  `ro.model_roles` (`/model-roles`). All values live only in `reallyopencode.json`, never in `opencode.jsonc` or
  `cli.json`.
- `tests/all/settings.rs` lists these Rust-only rows in its parity exclusion table and `tests/all/complete.rs`
  records the `/model-roles` slash declaration.
