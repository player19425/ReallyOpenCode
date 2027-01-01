//! Model role customization from `reallyopencode.models`.
//!
//! ```json
//! {
//!   "models": {
//!     "chat": "provider/model",
//!     "subagent": "provider/model",
//!     "subagent_policy": "auto",
//!     "subagent_overrides": { "explore": "provider/fast-model" }
//!   }
//! }
//! ```
//!
//! Policies:
//! - `auto` (default): per-agent override, then explicit tool `model`, then configured subagent model, then the
//!   agent config model, then the parent session model.
//! - `inherit`: per-agent override, otherwise the parent session model.
//! - `fixed`: per-agent override, otherwise the configured subagent model, otherwise the parent session model.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::config::ConfigService;
use crate::providers::Providers;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SubagentPolicy {
    #[default]
    Auto,
    Inherit,
    Fixed,
}

impl SubagentPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Inherit => "inherit",
            Self::Fixed => "fixed",
        }
    }

    fn parse(raw: Option<&str>) -> Self {
        match raw.unwrap_or("auto").trim().to_ascii_lowercase().as_str() {
            "inherit" | "parent" | "same" => Self::Inherit,
            "fixed" | "subagent" => Self::Fixed,
            _ => Self::Auto,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct RawModels {
    chat: Option<Value>,
    subagent: Option<Value>,
    subagent_policy: Option<String>,
    subagent_overrides: HashMap<String, Value>,
}

/// Parsed model preferences. Invalid or empty values are ignored so a typo never breaks chat or subagents.
#[derive(Clone, Debug, Default)]
pub struct ModelPreferences {
    pub chat: Option<Value>,
    pub subagent: Option<Value>,
    pub policy: SubagentPolicy,
    pub overrides: HashMap<String, Value>,
}

impl ModelPreferences {
    pub fn read(config: &ConfigService) -> Self {
        let raw = config
            .get("reallyopencode")
            .and_then(|value| value.get("models").cloned())
            .and_then(|value| serde_json::from_value::<RawModels>(value).ok())
            .unwrap_or_default();
        let overrides = raw
            .subagent_overrides
            .into_iter()
            .filter_map(|(agent, value)| {
                parse_model_value(&value).map(|model| (agent.trim().to_ascii_lowercase(), model))
            })
            .collect();
        Self {
            chat: raw.chat.as_ref().and_then(parse_model_value),
            subagent: raw.subagent.as_ref().and_then(parse_model_value),
            policy: SubagentPolicy::parse(raw.subagent_policy.as_deref()),
            overrides,
        }
    }

    pub fn override_for(&self, agent: &str) -> Option<&Value> {
        self.overrides.get(&agent.trim().to_ascii_lowercase())
    }
}

/// Parse a model reference as `"provider/model[#variant]"` or `{ providerID, id, variant? }`.
pub fn parse_model_value(value: &Value) -> Option<Value> {
    match value {
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                return None;
            }
            let (reference, variant) = match text.split_once('#') {
                Some((reference, variant)) if !variant.is_empty() => (reference, Some(variant)),
                Some((reference, _)) => (reference, None),
                None => (text, None),
            };
            let (provider, id) = reference.split_once('/')?;
            let (provider, id) = (provider.trim(), id.trim());
            if provider.is_empty() || id.is_empty() {
                return None;
            }
            let mut model = json!({ "providerID": provider, "id": id });
            if let Some(variant) = variant {
                if let Some(object) = model.as_object_mut() {
                    object.insert("variant".into(), json!(variant));
                }
            }
            Some(model)
        }
        Value::Object(map) => {
            let provider = ["providerID", "provider"]
                .iter()
                .find_map(|key| map.get(*key).and_then(Value::as_str))
                .map(str::trim)
                .filter(|provider| !provider.is_empty())?;
            let id = ["id", "modelID", "model"]
                .iter()
                .find_map(|key| map.get(*key).and_then(Value::as_str))
                .map(str::trim)
                .filter(|id| !id.is_empty())?;
            let mut model = json!({ "providerID": provider, "id": id });
            if let Some(variant) = map.get("variant").and_then(Value::as_str) {
                if let Some(object) = model.as_object_mut() {
                    object.insert("variant".into(), json!(variant));
                }
            }
            Some(model)
        }
        _ => None,
    }
}

/// Keep the model only when the current provider catalog can resolve it.
pub fn validated_model(providers: &Providers, model: &Value) -> Option<Value> {
    let object = model.as_object()?;
    let provider = object.get("providerID")?.as_str()?;
    let id = object.get("id")?.as_str()?;
    providers.resolve_model(provider, id).ok()?;
    let mut clean = Map::new();
    clean.insert("providerID".into(), json!(provider));
    clean.insert("id".into(), json!(id));
    if let Some(variant) = object.get("variant").and_then(Value::as_str).filter(|variant| !variant.is_empty()) {
        clean.insert("variant".into(), json!(variant));
    }
    Some(Value::Object(clean))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_strings_objects_variants_and_ignores_garbage() {
        assert_eq!(
            parse_model_value(&json!(" anthropic/claude-sonnet-4-6#high ")),
            Some(json!({"providerID":"anthropic","id":"claude-sonnet-4-6","variant":"high"}))
        );
        assert_eq!(
            parse_model_value(&json!("openrouter/anthropic/claude-sonnet-4-6")),
            Some(json!({"providerID":"openrouter","id":"anthropic/claude-sonnet-4-6"}))
        );
        assert_eq!(
            parse_model_value(&json!({"providerID":"p","modelID":"m"})),
            Some(json!({"providerID":"p","id":"m"}))
        );
        for bad in [json!(""), json!(" "), json!("missing-slash"), json!("/model"), json!("provider/"), json!(null), json!(42)] {
            assert_eq!(parse_model_value(&bad), None, "{bad}");
        }
    }

    #[test]
    fn policy_defaults_to_auto_and_accepts_aliases() {
        assert_eq!(SubagentPolicy::parse(None), SubagentPolicy::Auto);
        assert_eq!(SubagentPolicy::parse(Some("parent")), SubagentPolicy::Inherit);
        assert_eq!(SubagentPolicy::parse(Some("fixed")), SubagentPolicy::Fixed);
        assert_eq!(SubagentPolicy::parse(Some("unknown")), SubagentPolicy::Auto);
    }
}
