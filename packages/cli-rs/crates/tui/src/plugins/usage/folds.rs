//! Persistent fold state for the native usage panel, stored under the plugin's `folds` storage key (the same
//! `plugin.nomaed.opencode-tui-usage.tui.folds.json` file the TypeScript plugin writes).

use serde_json::Value;

pub const STORAGE_KEY: &str = "folds";

/// Defaults from `widget.tsx`: panel, cache, context, usage and agents open; model, tools, skills and speed
/// collapsed.
pub const KEYS: [&str; 9] = ["panel", "cache", "context", "usage", "model", "tools", "skills", "speed", "agents"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Folds {
    pub panel: bool,
    pub cache: bool,
    pub context: bool,
    pub usage: bool,
    pub model: bool,
    pub tools: bool,
    pub skills: bool,
    pub speed: bool,
    pub agents: bool,
}

impl Default for Folds {
    fn default() -> Self {
        Self {
            panel: true,
            cache: true,
            context: true,
            usage: true,
            model: false,
            tools: false,
            skills: false,
            speed: false,
            agents: true,
        }
    }
}

impl Folds {
    /// Reads the stored object; a missing or non-boolean field keeps its default.
    pub fn from_storage(stored: Option<&Value>) -> Self {
        let mut folds = Self::default();
        let Some(object) = stored.and_then(Value::as_object) else { return folds };
        let read = |key: &str, default: bool| object.get(key).and_then(Value::as_bool).unwrap_or(default);
        folds.panel = read("panel", folds.panel);
        folds.cache = read("cache", folds.cache);
        folds.context = read("context", folds.context);
        folds.usage = read("usage", folds.usage);
        folds.model = read("model", folds.model);
        folds.tools = read("tools", folds.tools);
        folds.skills = read("skills", folds.skills);
        folds.speed = read("speed", folds.speed);
        folds.agents = read("agents", folds.agents);
        folds
    }

    pub fn get(&self, key: &str) -> bool {
        match key {
            "panel" => self.panel,
            "cache" => self.cache,
            "context" => self.context,
            "usage" => self.usage,
            "model" => self.model,
            "tools" => self.tools,
            "skills" => self.skills,
            "speed" => self.speed,
            "agents" => self.agents,
            _ => false,
        }
    }

    pub fn toggled(&self, key: &str) -> Option<bool> {
        match key {
            "panel" | "cache" | "context" | "usage" | "model" | "tools" | "skills" | "speed" | "agents" => {
                Some(!self.get(key))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_match_the_plugin_and_stored_values_override() {
        let folds = Folds::default();
        assert!(folds.panel && folds.cache && folds.context && folds.usage && folds.agents);
        assert!(!folds.model && !folds.tools && !folds.skills && !folds.speed);
        let stored = json!({ "panel": false, "model": true, "unknown": 3 });
        let folds = Folds::from_storage(Some(&stored));
        assert!(!folds.panel);
        assert!(folds.model);
        assert!(folds.cache);
        assert_eq!(folds.toggled("model"), Some(false));
        assert_eq!(folds.toggled("nope"), None);
    }
}
