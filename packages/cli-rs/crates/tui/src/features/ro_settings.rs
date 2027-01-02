//! ReallyOpenCode-only settings, kept apart from OpenCode's `opencode.jsonc`/`cli.json`.
//!
//! Everything here is stored in `<config>/opencode/reallyopencode.json` so OpenCode keeps reading and writing its own
//! files untouched. The native server reads the same file (under the `reallyopencode` namespace) for Mega Swarm.
//!
//! ```json
//! {
//!   "side_view": { "timestamps": "time", "context_indicator": true },
//!   "agent_messaging": false,
//!   "models": {
//!     "chat": "provider/model", "subagent": "provider/model",
//!     "subagent_policy": "auto", "subagent_overrides": { "explore": "provider/model" }
//!   },
//!   "mega_swarm": { "enabled": false, "max_children": 64, "max_active": 64, "max_depth": 3 },
//!   "notifications": {
//!     "mode": "both", "when": "blurred",
//!     "events": { "chat_done": true, "permission": true, "error": true, "background": true },
//!     "sound": true, "volume": 0.4
//!   },
//!   "prefill": { "fake_context_continue": false }
//! }
//! ```

use std::path::PathBuf;

use opencode_local::cli_config::Info;
use opencode_local::storage::write_text_atomic;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};

use crate::prelude::*;

/// Prefix used by settings paths in the Settings dialog. Never written into OpenCode's config.
pub const NAMESPACE: &str = "reallyopencode";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub agent_messaging: bool,
    pub side_view: SideViewSettings,
    pub models: ModelsSettings,
    pub mega_swarm: MegaSwarmSettings,
    pub notifications: NotificationsSettings,
    pub compaction: CompactionSettings,
    pub subagents: SubagentSettings,
    pub mcp: McpSettings,
    pub storage: StorageSettings,
    pub search: SearchSettings,
    pub chat: ChatSettings,
    pub retry: RetrySettings,
    pub model_menu: ModelMenuSettings,
    pub prefill: PrefillSettings,
}

/// Assistant prefill controls (`reallyopencode.prefill`), read by the TUI and Fake Context.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PrefillSettings {
    /// Fake Context: saving an assistant message immediately continues generation from that edited text.
    pub fake_context_continue: bool,
}

/// `/modelmenu`: request overrides under `reallyopencode.model_menu`, read live by the native server.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelMenuSettings {
    pub global: ModelMenuEntry,
    pub models: std::collections::BTreeMap<String, ModelMenuEntry>,
}

impl ModelMenuSettings {
    pub fn entry(&self, model: Option<&str>) -> ModelMenuEntry {
        match model {
            Some(key) => self.models.get(key).cloned().unwrap_or_default(),
            None => self.global.clone(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelMenuEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_position: Option<String>,
}

impl ModelMenuEntry {
    pub fn position(&self) -> &'static str {
        match self.system_position.as_deref().map(|value| value.trim().to_ascii_lowercase()).as_deref() {
            Some("before" | "prepend" | "start" | "top") => "before",
            Some("middle" | "between" | "center" | "centre") => "middle",
            Some("replace" | "override" | "replace-opencode" | "replace_opencode") => "replace",
            _ => "after",
        }
    }

    pub fn has_prompt(&self) -> bool {
        self.system_prompt.as_deref().is_some_and(|text| !text.trim().is_empty())
    }

    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(value) = self.temperature {
            parts.push(format!("temp {}", trim_number(value)));
        }
        if let Some(value) = self.top_p {
            parts.push(format!("top_p {}", trim_number(value)));
        }
        if let Some(value) = self.max_tokens {
            parts.push(format!("max {value}"));
        }
        if self.has_prompt() {
            parts.push(format!("prompt {}", position_label(self.position())));
        }
        if parts.is_empty() {
            "defaults".to_owned()
        } else {
            parts.join(" · ")
        }
    }
}

pub fn position_label(position: &str) -> &'static str {
    match position {
        "before" => "before OpenCode",
        "middle" => "middle",
        "replace" => "replace OpenCode",
        _ => "after OpenCode",
    }
}

fn trim_number(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        let text = format!("{value:.3}");
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

/// Provider retry policy stored under `reallyopencode.retry` and read live by the native server.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct RetrySettings {
    pub enabled: bool,
    pub max_retries: u32,
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
    pub timeout_retries: u32,
}

impl Default for RetrySettings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_retries: 10,
            base_delay_ms: 2_000,
            max_delay_ms: 10_000,
            timeout_retries: 3,
        }
    }
}

/// Compaction preferences, read by both the TUI dialogs and the native server (`reallyopencode.compaction`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct CompactionSettings {
    /// Run automatic compaction before a model step when the context is nearly full.
    pub auto: bool,
    /// Percent of the model context (40–98) that triggers automatic compaction.
    pub threshold: f64,
    /// Recent messages kept beside the summary when planning a compaction.
    pub keep_recent: u32,
    /// Delete messages older than the latest compaction summary right after a compaction succeeds.
    pub trim_after: bool,
}

impl Default for CompactionSettings {
    fn default() -> Self {
        Self { auto: true, threshold: 80.0, keep_recent: 4, trim_after: false }
    }
}

/// Subagent controls (`reallyopencode.subagents`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SubagentSettings {
    /// `/killallsubagents`: `ask`, `session` (this chat) or `all` (every chat).
    pub kill_scope: String,
}

impl Default for SubagentSettings {
    fn default() -> Self {
        Self { kill_scope: "ask".to_owned() }
    }
}

impl SubagentSettings {
    pub fn kill_scope(&self) -> &'static str {
        match self.kill_scope.trim().to_ascii_lowercase().as_str() {
            "session" | "this" | "chat" => "session",
            "all" | "every" | "everywhere" => "all",
            _ => "ask",
        }
    }
}

/// MCP routing for SSH devices (`reallyopencode.mcp`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct McpSettings {
    /// `local` (default): MCP servers run on this PC where they are installed. `remote`: configure/run the same MCP
    /// servers on the SSH device over the persistent SSH session (stdio or outbound HTTP only).
    pub ssh_mode: String,
}

impl Default for McpSettings {
    fn default() -> Self {
        Self { ssh_mode: "local".to_owned() }
    }
}

impl McpSettings {
    pub fn ssh_remote(&self) -> bool {
        self.ssh_mode.trim().eq_ignore_ascii_case("remote")
    }
}

/// Storage dialog defaults (`reallyopencode.storage`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageSettings {
    /// Default inactivity window in days for archive/compress actions (7, 30, 60 or 90).
    pub archive_days: u32,
}

impl Default for StorageSettings {
    fn default() -> Self {
        Self { archive_days: 30 }
    }
}

/// Search preferences (`reallyopencode.search`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchSettings {
    /// Whether `/search` and Find in session match letter case.
    pub case_sensitive: bool,
}

impl Default for SearchSettings {
    fn default() -> Self {
        Self { case_sensitive: false }
    }
}

/// Chat safety preferences (`reallyopencode.chat`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatSettings {
    /// Ask before `/stopserver` stops the server and closes ReallyOpenCode.
    pub confirm_stop_server: bool,
}

impl Default for ChatSettings {
    fn default() -> Self {
        Self { confirm_stop_server: true }
    }
}

/// Model role assignments stored under `reallyopencode.models`. Empty strings mean "use the default".
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelsSettings {
    /// Model for new top-level chats (empty = server default).
    #[serde(default, deserialize_with = "model_string")]
    pub chat: String,
    /// Default subagent model (empty = inherit parent / agent config).
    #[serde(default, deserialize_with = "model_string")]
    pub subagent: String,
    /// `auto` (main agent may choose), `inherit` (same as chat), or `fixed` (always subagent model).
    pub subagent_policy: String,
    /// Per-agent model overrides, keyed by subagent id (e.g. `explore`, `general`). Values may be
    /// `"provider/model[#variant]"` strings or `{providerID,id,variant?}` objects, as on the server.
    pub subagent_overrides: std::collections::BTreeMap<String, Value>,
}

fn model_label_from_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.trim().to_owned(),
        Value::Object(map) => {
            let provider = ["providerID", "provider"]
                .iter()
                .find_map(|key| map.get(*key).and_then(Value::as_str))
                .map(str::trim)
                .unwrap_or("");
            let id = ["id", "modelID", "model"]
                .iter()
                .find_map(|key| map.get(*key).and_then(Value::as_str))
                .map(str::trim)
                .unwrap_or("");
            if provider.is_empty() || id.is_empty() {
                return String::new();
            }
            match map.get("variant").and_then(Value::as_str).filter(|variant| !variant.is_empty()) {
                Some(variant) => format!("{provider}/{id}#{variant}"),
                None => format!("{provider}/{id}"),
            }
        }
        _ => String::new(),
    }
}

fn model_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(model_label_from_value(&Value::deserialize(deserializer)?))
}

impl ModelsSettings {
    pub fn policy(&self) -> &'static str {
        match self.subagent_policy.trim().to_ascii_lowercase().as_str() {
            "inherit" | "parent" | "same" => "inherit",
            "fixed" | "subagent" => "fixed",
            _ => "auto",
        }
    }

    pub fn override_for(&self, agent: &str) -> String {
        self.subagent_overrides.get(agent).map(model_label_from_value).unwrap_or_default()
    }
}

/// Notification controls stored under `reallyopencode.notifications` in `reallyopencode.json`.
///
/// Every field is optional so an older file (or one without this section) keeps OpenCode's
/// `attention.notifications` / `attention.sound` / `attention.volume` behaviour.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationsSettings {
    /// `"off"`, `"toast"`, `"system"` or `"both"`; unset inherits `attention.notifications`.
    pub mode: Option<String>,
    /// `"blurred"` (only without focus) or `"always"`; unset keeps each event's own rule.
    pub when: Option<String>,
    pub events: NotificationEvents,
    /// Unset inherits `attention.sound`.
    pub sound: Option<bool>,
    /// Unset inherits `attention.volume`.
    pub volume: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationEvents {
    /// Chat/execution finished.
    pub chat_done: Option<bool>,
    /// Question, permission request or form.
    pub permission: Option<bool>,
    /// Execution failed.
    pub error: Option<bool>,
    /// Background work / subagent finished.
    pub background: Option<bool>,
}

impl NotificationsSettings {
    /// The effective notification mode, falling back to OpenCode's `attention.notifications` when unset.
    pub fn mode(&self, info: &Info) -> &'static str {
        match self.mode.as_deref() {
            Some("off") => "off",
            Some("toast") => "toast",
            Some("system") => "system",
            Some("both") => "both",
            _ => {
                let legacy = info.attention.as_ref().and_then(|attention| attention.notifications).unwrap_or(false);
                if legacy { "both" } else { "off" }
            }
        }
    }

    /// The configured focus rule, or `None` to keep the requesting event's own rule.
    pub fn when(&self) -> Option<&'static str> {
        match self.when.as_deref() {
            Some("always") => Some("always"),
            Some("blurred") => Some("blurred"),
            _ => None,
        }
    }

    pub fn event_enabled(&self, key: &str) -> bool {
        let flag = match key {
            "chat_done" => self.events.chat_done,
            "permission" => self.events.permission,
            "error" => self.events.error,
            "background" => self.events.background,
            _ => return true,
        };
        flag.unwrap_or(true)
    }

    /// Optional sound, inheriting `attention.sound` when unset.
    pub fn sound_enabled(&self, info: &Info) -> bool {
        self.sound.unwrap_or_else(|| info.attention.as_ref().and_then(|attention| attention.sound).unwrap_or(false))
    }

    /// Sound volume in `0..=1`, inheriting `attention.volume` (default 0.4) when unset.
    pub fn volume(&self, info: &Info) -> f64 {
        let value = self
            .volume
            .or_else(|| info.attention.as_ref().and_then(|attention| attention.volume).map(|volume| volume.0))
            .unwrap_or(0.4);
        if value.is_finite() { value.clamp(0.0, 1.0) } else { 0.0 }
    }

    /// The value shown for a notification setting path relative to `notifications` (`mode`, `when`,
    /// `events.chat_done`, `sound`, `volume`).
    pub fn effective_value(&self, info: &Info, path: &[&str]) -> Option<Value> {
        match path {
            ["mode"] => Some(Value::from(self.mode(info))),
            ["when"] => Some(Value::from(self.when().unwrap_or("blurred"))),
            ["events", "chat_done"] => Some(Value::Bool(self.event_enabled("chat_done"))),
            ["events", "permission"] => Some(Value::Bool(self.event_enabled("permission"))),
            ["events", "error"] => Some(Value::Bool(self.event_enabled("error"))),
            ["events", "background"] => Some(Value::Bool(self.event_enabled("background"))),
            ["sound"] => Some(Value::Bool(self.sound_enabled(info))),
            ["volume"] => Some(Value::from(self.volume(info))),
            ["test"] => Some(Value::from("enter")),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SideViewSettings {
    /// `"off"`, `"time"`/`"24h"` (HH:MM:SS) or `"12h"` (hh:MM:SS AM/PM). Rows older than 24 hours add the exact date.
    pub timestamps: String,
    /// Ring, percent, tokens, cost and cache line below each pane's composer.
    pub context_indicator: bool,
}

impl Default for SideViewSettings {
    fn default() -> Self {
        Self { timestamps: "time".to_owned(), context_indicator: true }
    }
}

impl SideViewSettings {
    pub fn timestamp_mode(&self) -> TimestampMode {
        match self.timestamps.as_str() {
            "off" => TimestampMode::Off,
            "12h" | "12" | "h12" => TimestampMode::Clock12,
            _ => TimestampMode::Clock24,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimestampMode {
    Off,
    /// 24-hour clock with seconds: `23:45:12`.
    Clock24,
    /// 12-hour clock with seconds and AM/PM: `11:45:12 PM`.
    Clock12,
}

/// Over 24 hours old: the exact date is shown too.
const DATE_AFTER_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;

/// Formats a timestamp in the local zone for any transcript row (Side View and main chat).
pub fn timestamp(mode: TimestampMode, ms: f64) -> Option<String> {
    timestamp_at(mode, ms, opencode_util::time::now_ms() as f64)
}

/// [`timestamp`] with an explicit current time (tests and deterministic renders).
pub fn timestamp_at(mode: TimestampMode, ms: f64, now: f64) -> Option<String> {
    if ms <= 0.0 || mode == TimestampMode::Off {
        return None;
    }
    let date = opencode_util::time::Zone::Local.at(ms as i64)?;
    let clock = match mode {
        TimestampMode::Off => return None,
        TimestampMode::Clock24 => {
            format!("{:02}:{:02}:{:02}", date.hour, date.minute, date.second)
        }
        TimestampMode::Clock12 => {
            let hour = (date.hour % 12 + 11) % 12 + 1;
            let meridiem = if date.hour < 12 { "AM" } else { "PM" };
            format!("{:02}:{:02}:{:02} {meridiem}", hour, date.minute, date.second)
        }
    };
    if now - ms > DATE_AFTER_MS {
        Some(format!(
            "{:02}/{:02}/{:04} {clock}",
            date.date.day, date.date.month, date.date.year
        ))
    } else {
        Some(clock)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct MegaSwarmSettings {
    /// When enabled, a subagent can spawn nested subagents up to `max_depth` links below the root.
    pub enabled: bool,
    /// Total child subagents one session may create; 0 = unlimited. Capped at 1024 by the server.
    pub max_children: u32,
    /// Child subagents one session may run at the same time; 0 = unlimited. Capped at 1024.
    pub max_active: u32,
    /// Maximum subagent chain depth: 1 = root → child, 3 = root → child → grandchild → great-grandchild.
    pub max_depth: u32,
}

impl Default for MegaSwarmSettings {
    fn default() -> Self {
        Self { enabled: false, max_children: 64, max_active: 64, max_depth: 3 }
    }
}

type Listener = Rc<dyn Fn(&Tui)>;

/// Live ReallyOpenCode settings plus their own listeners (the Settings dialog watches OpenCode's separately).
pub struct Ro {
    path: Option<PathBuf>,
    raw: RefCell<Value>,
    next: Cell<u64>,
    listeners: Rc<RefCell<Vec<(u64, Listener)>>>,
}

impl Ro {
    pub fn new(path: Option<PathBuf>) -> Self {
        let raw = path
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| {
                if path.is_none() {
                    // Headless test mounts (no real config directory) keep timestamps off unless a test asks for them,
                    // so OpenCode parity fixtures stay unchanged.
                    json!({ "side_view": { "timestamps": "off" } })
                } else {
                    json!({})
                }
            });
        Self { path, raw: RefCell::new(raw), next: Cell::new(1), listeners: Rc::default() }
    }

    pub fn settings(&self) -> Settings {
        serde_json::from_value::<Settings>(self.raw.borrow().clone()).unwrap_or_default()
    }

    /// Value at a path **without** the `reallyopencode` namespace prefix.
    pub fn value(&self, path: &[&str]) -> Option<Value> {
        if path.is_empty() {
            return Some(self.raw.borrow().clone());
        }
        let raw = self.raw.borrow();
        path.iter()
            .try_fold(&*raw, |node, key| node.get(*key))
            .filter(|value| !value.is_null())
            .cloned()
    }

    /// Write a value at `path` (without namespace) to the separate file and refresh readers.
    pub fn set(&self, tui: &Tui, path: &[&str], value: Value) -> Result<(), String> {
        let Some((last, parents)) = path.split_last() else { return Err("empty setting path".into()) };
        {
            let mut raw = self.raw.borrow_mut();
            if !raw.is_object() {
                *raw = Value::Object(Map::new());
            }
            let mut node = &mut *raw;
            for key in parents {
                if !node.is_object() {
                    *node = Value::Object(Map::new());
                }
                let map = node.as_object_mut().expect("an object");
                let child = map.entry((*key).to_owned()).or_insert_with(|| Value::Object(Map::new()));
                if !child.is_object() {
                    *child = Value::Object(Map::new());
                }
                node = child;
            }
            if let Some(map) = node.as_object_mut() {
                map.insert((*last).to_owned(), value);
            }
        }
        if let Some(path) = &self.path {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            let text = serde_json::to_string_pretty(&*self.raw.borrow()).map_err(|error| error.to_string())? + "\n";
            write_text_atomic(path, &text).map_err(|error| error.to_string())?;
        }
        self.notify(tui);
        Ok(())
    }

    pub fn subscribe(&self, listener: impl Fn(&Tui) + 'static) -> Disposer {
        let id = self.next.get();
        self.next.set(id + 1);
        self.listeners.borrow_mut().push((id, Rc::new(listener)));
        let listeners = Rc::downgrade(&self.listeners);
        Disposer::new(bind!(listeners, |listeners| listeners.borrow_mut().retain(|(other, _)| *other != id)))
    }

    fn notify(&self, tui: &Tui) {
        let listeners: Vec<Listener> =
            self.listeners.borrow().iter().map(|(_, listener)| listener.clone()).collect();
        for listener in listeners {
            listener(tui);
        }
    }
}

/// Whether a Settings row belongs to the separate ReallyOpenCode file rather than OpenCode's config.
pub fn is_ro(path: &[&str]) -> bool {
    path.first() == Some(&NAMESPACE)
}

/// Path relative to the ReallyOpenCode file root.
pub fn ro_path<'a>(path: &'a [&'a str]) -> &'a [&'a str] {
    path.strip_prefix(&[NAMESPACE]).unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_use_seconds_12_or_24_hours_and_date_past_a_day() {
        let ms = 1_700_000_000_000.0;
        let date = opencode_util::time::Zone::Local.at(ms as i64).unwrap();
        let clock24 = format!("{:02}:{:02}:{:02}", date.hour, date.minute, date.second);
        let within = timestamp_at(TimestampMode::Clock24, ms, ms + 23.0 * 3600.0 * 1000.0).unwrap();
        assert_eq!(within, clock24);
        assert!(!within.contains('/'));

        let old = timestamp_at(TimestampMode::Clock24, ms, ms + 25.0 * 3600.0 * 1000.0).unwrap();
        assert_eq!(
            old,
            format!(
                "{:02}/{:02}/{:04} {clock24}",
                date.date.day, date.date.month, date.date.year
            )
        );

        let hour12 = (date.hour % 12 + 11) % 12 + 1;
        let meridiem = if date.hour < 12 { "AM" } else { "PM" };
        let clock12 = timestamp_at(TimestampMode::Clock12, ms, ms + 1000.0).unwrap();
        assert_eq!(
            clock12,
            format!(
                "{hour12:02}:{:02}:{:02} {meridiem}",
                date.minute, date.second
            )
        );
        let old12 = timestamp_at(TimestampMode::Clock12, ms, ms + 30.0 * 3600.0 * 1000.0).unwrap();
        assert!(old12.starts_with(&format!("{:02}/{:02}/{:04} ", date.date.day, date.date.month, date.date.year)));

        assert_eq!(timestamp_at(TimestampMode::Off, ms, ms), None);
        assert_eq!(timestamp_at(TimestampMode::Clock24, 0.0, ms), None);
        assert_eq!(
            SideViewSettings { timestamps: "12h".into(), context_indicator: true }.timestamp_mode(),
            TimestampMode::Clock12
        );
        assert_eq!(
            SideViewSettings { timestamps: "time".into(), context_indicator: true }.timestamp_mode(),
            TimestampMode::Clock24
        );
    }
}
