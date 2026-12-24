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
    /// `"off"`, `"time"` (HH:MM) or `"full"` (YYYY-MM-DD HH:MM).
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
            "full" => TimestampMode::Full,
            _ => TimestampMode::Time,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimestampMode {
    Off,
    Time,
    Full,
}

/// Formats a timestamp in the local zone for any transcript row (Side View and main chat).
pub fn timestamp(mode: TimestampMode, ms: f64) -> Option<String> {
    if ms <= 0.0 || mode == TimestampMode::Off {
        return None;
    }
    let date = opencode_util::time::Zone::Local.at(ms as i64)?;
    match mode {
        TimestampMode::Off => None,
        TimestampMode::Time => Some(format!("{:02}:{:02}", date.hour, date.minute)),
        TimestampMode::Full => Some(format!("{} {:02}:{:02}", date.date, date.hour, date.minute)),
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
