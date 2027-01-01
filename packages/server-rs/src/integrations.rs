//! Integration discovery catalog: known providers plus configured custom providers.
//!
//! Only authentication methods this server implements are advertised (`key` and `env`).
//! Connections are derived from stored credentials and environment variables.

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::config::ConfigService;
use crate::credential::CredentialService;
use crate::providers::known_providers;

/// Wire `Integration.Info` JSON objects for `GET /api/integration`.
pub fn list(config: &ConfigService, credentials: &CredentialService) -> Vec<Value> {
    let configured = config.providers();
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<Value> = Vec::new();
    for (id, cfg) in &configured {
        if !seen.insert(id.clone()) {
            continue;
        }
        let name = config_string(cfg, "name").unwrap_or_else(|| {
            known_providers()
                .iter()
                .find(|known| known.id == id)
                .map(|known| known.name.to_string())
                .unwrap_or_else(|| pretty_name(id))
        });
        let env = configured_env_names(cfg);
        out.push(integration_value(id, &name, &env, true, credentials));
    }
    for known in known_providers() {
        if !seen.insert(known.id.to_string()) {
            continue;
        }
        let name = configured
            .get(known.id)
            .and_then(|cfg| config_string(cfg, "name"))
            .unwrap_or_else(|| known.name.to_string());
        let env = known
            .env
            .iter()
            .map(|name| name.to_string())
            .collect::<Vec<_>>();
        out.push(integration_value(
            known.id,
            &name,
            &env,
            configured.contains_key(known.id),
            credentials,
        ));
    }
    out.sort_by(|left, right| {
        let a = left.get("name").and_then(Value::as_str).unwrap_or("");
        let b = right.get("name").and_then(Value::as_str).unwrap_or("");
        a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| {
            left.get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .cmp(right.get("id").and_then(Value::as_str).unwrap_or(""))
        })
    });
    out
}

pub fn get(config: &ConfigService, credentials: &CredentialService, id: &str) -> Option<Value> {
    list(config, credentials)
        .into_iter()
        .find(|item| item.get("id").and_then(Value::as_str) == Some(id))
}

/// Generate a unique label for a new key credential, matching the TypeScript integration
/// service (integration name, then "Name 2", "Name 3", ...).
pub fn unique_credential_label(name: &str, existing: impl IntoIterator<Item = String>) -> String {
    let labels: HashSet<String> = existing.into_iter().collect();
    let mut candidate = name.to_string();
    if !labels.contains(&candidate) {
        return candidate;
    }
    let mut index = 2usize;
    loop {
        candidate = format!("{name} {index}");
        if !labels.contains(&candidate) {
            return candidate;
        }
        index += 1;
    }
}

pub fn has_key_method(integration: &Value) -> bool {
    integration
        .get("methods")
        .and_then(Value::as_array)
        .is_some_and(|methods| {
            methods
                .iter()
                .any(|method| method.get("type").and_then(Value::as_str) == Some("key"))
        })
}

fn integration_value(
    id: &str,
    name: &str,
    env_names: &[String],
    configured: bool,
    credentials: &CredentialService,
) -> Value {
    let mut methods = Vec::new();
    let key_label = if id == "opencode" {
        Some("API key (service account)")
    } else if configured {
        Some("Manually enter API Key")
    } else {
        None
    };
    let mut key_method = json!({ "type": "key" });
    if let Some(label) = key_label {
        key_method["label"] = json!(label);
    }
    methods.push(key_method);
    let env_names: Vec<String> = env_names
        .iter()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect();
    if !env_names.is_empty() {
        methods.push(json!({ "type": "env", "names": env_names }));
    }
    let mut connections = credentials.connections_for(id);
    for env_name in &env_names {
        if std::env::var(env_name)
            .ok()
            .is_some_and(|value| !value.trim().is_empty())
        {
            connections.push(json!({ "type": "env", "name": env_name }));
        }
    }
    json!({
        "id": id,
        "name": name,
        "methods": methods,
        "connections": connections,
    })
}

fn configured_env_names(cfg: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for container in [cfg.get("settings"), cfg.get("options"), Some(cfg)]
        .into_iter()
        .flatten()
    {
        let Some(env) = container.get("env") else {
            continue;
        };
        let values: Vec<&str> = match env {
            Value::String(name) => vec![name.as_str()],
            Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        for value in values {
            let trimmed = value.trim();
            if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
                out.push(trimmed.to_string());
            }
        }
    }
    out
}

fn config_string(cfg: &Value, key: &str) -> Option<String> {
    for container in [cfg.get("settings"), cfg.get("options"), Some(cfg)]
        .into_iter()
        .flatten()
    {
        if let Some(text) = container.get(key).and_then(Value::as_str) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn pretty_name(id: &str) -> String {
    id.split(|character| character == '-' || character == '_')
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => format!(
                    "{}{}",
                    first.to_uppercase().collect::<String>(),
                    chars.as_str()
                ),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}
