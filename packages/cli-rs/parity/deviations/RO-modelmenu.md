# RO-modelmenu — `/modelmenu` temperature, sampling and system-prompt overrides

ReallyOpenCode adds a per-model/global request customization panel at `/modelmenu` (`ro.modelmenu`, also in the
Tools menu under Models). It is stored in the separate `reallyopencode.json` file, never in OpenCode's
`opencode.jsonc`/`cli.json`:

```json
{
  "model_menu": {
    "global": {
      "temperature": 0.7,
      "top_p": 0.9,
      "max_tokens": 4096,
      "system_prompt": "Always answer concisely.",
      "system_position": "middle"
    },
    "models": {
      "provider/model": {
        "temperature": 0.2,
        "system_prompt": "You are reviewing legacy code.",
        "system_position": "replace"
      }
    }
  }
}
```

- Fields are optional. A per-model entry overrides the fields it sets; the others inherit the global entry, then the
  model/server defaults.
- `temperature` is clamped to 0–2, `top_p` to 0–1, `max_tokens` is a positive integer (up to 10,000,000). They are
  passed on the `opencode-ai` request (`Request::temperature`, `top_p`, `max_tokens`) for chat requests.
- `system_prompt` can be placed relative to OpenCode's own prompt:
  - `after` (default): appended after OpenCode's prompt and agent instructions;
  - `middle`: inserted between OpenCode's base prompt and the agent instructions;
  - `before`: prepended before OpenCode's prompt and agent instructions;
  - `replace`: replaces OpenCode's prompt and agent instructions for that scope.
  Global and model prompts both apply in that order (global first, then model).
- The TUI panel lists **Global defaults**, every per-model override, **Add model override…** (picks any provider/model
  from the catalog) and reset actions. Each scope edits Temperature, Top P, Max output tokens, a multiline System
  prompt (Ctrl+S saves, Esc goes back, empty clears) and System prompt placement.
- The native server reads `reallyopencode.model_menu` live on each execution (`runner.rs`); the TUI-only panel and the
  `/modelmenu` slash declaration are recorded in `tests/all/complete.rs` and `tests/all/settings.rs`.
