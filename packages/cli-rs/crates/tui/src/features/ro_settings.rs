//! ReallyOpenCode-only settings, kept apart from OpenCode's `opencode.jsonc`/`cli.json`.
//!
//! Everything here is stored in `<config>/opencode/reallyopencode.json` so OpenCode keeps reading and writing its own
//! files untouched. The native server reads the same file (under the `reallyopencode` namespace) for Mega Swarm.
//!
//! ```json
//! {
//!   "side_view": { "timestamps": "time", "context_indicator": true },
//!   "mega_swarm": { "enabled": false, "max_children": 5, "max_active": 5, "max_depth": 3 }
//! }
//! ```

use std::path::PathBuf;

use opencode_local::storage::write_text_atomic;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::prelude::*;

/// Prefix used by settings paths in the Settings dialog. Never written into OpenCode's config.
pub const NAMESPACE: &str = "reallyopencode";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub side_view: SideViewSettings,
    pub mega_swarm: MegaSwarmSettings,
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
    /// Total child subagents one session may create.
    pub max_children: u32,
    /// Child subagents one session may run at the same time.
    pub max_active: u32,
    /// Maximum subagent chain depth: 1 = root → child, 3 = root → child → grandchild → great-grandchild.
    pub max_depth: u32,
}

impl Default for MegaSwarmSettings {
    fn default() -> Self {
        Self { enabled: false, max_children: 5, max_active: 5, max_depth: 3 }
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
