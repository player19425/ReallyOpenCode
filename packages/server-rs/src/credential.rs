//! Integration credential store built on the SQLite `credential` table.
//!
//! Matches the TypeScript credential service semantics: active selection per integration,
//! event publication (`credential.updated` / `credential.switched`, both global events with
//! no location), and one-time import of legacy `$DATA/auth.json` entries.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map, Value, json};

use crate::events::EventBus;
use crate::store::{CredentialRow, Store};

#[derive(Clone)]
pub struct CredentialService {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    events: EventBus,
    revision: AtomicU64,
}

#[derive(Debug, Clone)]
pub struct CredentialInfo {
    pub id: String,
    pub integration_id: String,
    pub label: String,
    pub value: Value,
    pub active: bool,
    pub time_created: f64,
    pub time_updated: f64,
}

impl CredentialInfo {
    pub fn entry_json(&self) -> Value {
        json!({
            "id": self.id,
            "integrationID": self.integration_id,
            "label": self.label,
            "active": self.active,
            "value": self.value,
        })
    }

    pub fn connection_method(&self) -> &str {
        self.value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("key")
    }
}

#[derive(Debug)]
pub enum CredentialError {
    Invalid(String),
    Conflict(String),
    Store(anyhow::Error),
}

impl std::fmt::Display for CredentialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) | Self::Conflict(message) => write!(f, "{message}"),
            Self::Store(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for CredentialError {}

impl From<anyhow::Error> for CredentialError {
    fn from(value: anyhow::Error) -> Self {
        Self::Store(value)
    }
}

pub struct CreateCredentialInput {
    pub id: Option<String>,
    pub integration_id: String,
    pub label: Option<String>,
    pub value: Value,
    pub activate: Option<bool>,
}

impl CredentialService {
    pub fn new(store: Store, events: EventBus) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                events,
                revision: AtomicU64::new(1),
            }),
        }
    }

    /// Revision bumped on every credential mutation; provider/model caches key off it.
    pub fn revision(&self) -> u64 {
        self.inner.revision.load(Ordering::SeqCst)
    }

    fn bump(&self) {
        self.inner.revision.fetch_add(1, Ordering::SeqCst);
    }

    fn infos(&self) -> anyhow::Result<Vec<CredentialInfo>> {
        let rows = self.inner.store.list_credentials()?;
        Ok(infos_from_rows(rows))
    }

    pub fn all(&self) -> anyhow::Result<Vec<CredentialInfo>> {
        self.infos()
    }

    /// Wire entries for `GET /api/credential` (`{ data: [...] }` is added by the handler).
    pub fn entries(&self) -> anyhow::Result<Vec<Value>> {
        Ok(self
            .infos()?
            .iter()
            .map(CredentialInfo::entry_json)
            .collect())
    }

    pub fn get(&self, id: &str) -> anyhow::Result<Option<CredentialInfo>> {
        let Some(row) = self.inner.store.get_credential(id)? else {
            return Ok(None);
        };
        Ok(self.infos()?.into_iter().find(|info| info.id == row.id))
    }

    pub fn has_any(&self, integration_id: &str) -> bool {
        self.infos().map_or(false, |infos| {
            infos
                .iter()
                .any(|info| info.integration_id == integration_id)
        })
    }

    pub fn active_for(&self, integration_id: &str) -> Option<CredentialInfo> {
        let infos = self.infos().ok()?;
        infos
            .into_iter()
            .find(|info| info.integration_id == integration_id && info.active)
    }

    /// Resolve the active credential's usable secret for a provider/integration id.
    pub fn active_key(&self, integration_id: &str) -> Option<String> {
        let active = self.active_for(integration_id)?;
        value_secret(&active.value)
    }

    /// Credential connections for an integration, active first then newest first.
    pub fn connections_for(&self, integration_id: &str) -> Vec<Value> {
        let Ok(mut infos) = self.infos() else {
            return Vec::new();
        };
        // Rows are ordered active ASC, time_created ASC, id ASC; reverse to put active/newest first.
        infos.reverse();
        infos
            .into_iter()
            .filter(|info| info.integration_id == integration_id)
            .map(|info| {
                json!({
                    "type": "credential",
                    "id": info.id,
                    "label": info.label,
                    "method": info.connection_method(),
                })
            })
            .collect()
    }

    pub fn create(&self, input: CreateCredentialInput) -> Result<CredentialInfo, CredentialError> {
        if input.integration_id.trim().is_empty() {
            return Err(CredentialError::Invalid(
                "Credential integrationID must not be empty".to_string(),
            ));
        }
        let value = normalize_credential_value(&input.value).map_err(CredentialError::Invalid)?;
        let id = match input.id {
            Some(id) => {
                if id.trim().is_empty() {
                    return Err(CredentialError::Invalid(
                        "Credential ID must not be empty".to_string(),
                    ));
                }
                id
            }
            None => crate::util::new_id("cred"),
        };
        if self.inner.store.get_credential(&id)?.is_some() {
            return Err(CredentialError::Conflict(id));
        }
        let label = input.label.unwrap_or_else(|| "default".to_string());
        let row = self.inner.store.create_credential(
            &id,
            &input.integration_id,
            &label,
            &value,
            input.activate,
        )?;
        self.bump();
        tracing::info!(
            credential = %row.id,
            integration = %row.integration_id,
            kind = %value_kind(&row.value),
            active = row.active,
            "credential created"
        );
        self.inner.events.emit(
            "credential.updated",
            json!({
                "integrationID": row.integration_id,
                "credentialID": row.id,
            }),
        );
        if row.active {
            self.inner.events.emit(
                "credential.switched",
                json!({
                    "integrationID": row.integration_id,
                    "credentialID": row.id,
                }),
            );
        }
        let active = row.active;
        Ok(info_from_row(row, active))
    }

    /// Updates a credential label. Returns true when an event was emitted.
    pub fn update_label(&self, id: &str, label: &str) -> anyhow::Result<bool> {
        let Some(row) = self.inner.store.get_credential(id)? else {
            return Ok(false);
        };
        if row.label == label {
            return Ok(false);
        }
        if !self.inner.store.update_credential_label(id, label)? {
            return Ok(false);
        }
        self.bump();
        self.inner.events.emit(
            "credential.updated",
            json!({
                "integrationID": row.integration_id,
                "credentialID": row.id,
            }),
        );
        Ok(true)
    }

    pub fn activate(&self, id: &str) -> anyhow::Result<bool> {
        let Some((integration_id, changed)) = self.inner.store.activate_credential(id)? else {
            return Ok(false);
        };
        if !changed {
            return Ok(false);
        }
        self.bump();
        self.inner.events.emit(
            "credential.switched",
            json!({
                "integrationID": integration_id,
                "credentialID": id,
            }),
        );
        Ok(true)
    }

    pub fn remove(&self, id: &str) -> anyhow::Result<bool> {
        let Some(removed) = self.inner.store.remove_credential(id)? else {
            return Ok(false);
        };
        self.bump();
        if let Some(integration_id) = &removed.integration_id {
            self.inner.events.emit(
                "credential.updated",
                json!({
                    "integrationID": integration_id,
                    "credentialID": id,
                }),
            );
            if removed.switched {
                self.inner.events.emit(
                    "credential.switched",
                    json!({
                        "integrationID": integration_id,
                        "credentialID": removed.replacement_id,
                    }),
                );
            }
        }
        Ok(true)
    }

    /// One-time import of legacy `$DATA/auth.json` entries when the credential table is empty.
    pub fn migrate_legacy_auth_json(&self) -> usize {
        let path = crate::service::paths_from_env().data.join("auth.json");
        match self.migrate_legacy_auth_file(&path) {
            Ok(count) => count,
            Err(error) => {
                tracing::warn!(error = %error, "failed to import legacy auth.json credentials");
                0
            }
        }
    }

    /// Import legacy auth.json-shaped entries from a specific file. Returns imported count.
    pub fn migrate_legacy_auth_file(&self, path: &Path) -> anyhow::Result<usize> {
        if self.inner.store.credential_count()? > 0 {
            return Ok(0);
        }
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(err.into()),
        };
        let Ok(root) = serde_json::from_str::<Value>(&text) else {
            return Ok(0);
        };
        let Some(map) = root.as_object() else {
            return Ok(0);
        };
        let mut imported = 0usize;
        for (integration_id, raw) in map {
            let Some(value) = legacy_auth_value(raw) else {
                continue;
            };
            let id = crate::util::new_id("cred");
            self.inner.store.create_credential(
                &id,
                integration_id,
                "default",
                &value,
                Some(true),
            )?;
            imported += 1;
        }
        if imported > 0 {
            self.bump();
            tracing::info!(count = imported, "imported legacy auth.json credentials");
        }
        Ok(imported)
    }
}

fn infos_from_rows(rows: Vec<CredentialRow>) -> Vec<CredentialInfo> {
    let mut selected: HashMap<String, String> = HashMap::new();
    for row in &rows {
        selected.insert(row.integration_id.clone(), row.id.clone());
    }
    rows.into_iter()
        .map(|row| {
            let active = selected
                .get(&row.integration_id)
                .is_some_and(|id| id == &row.id);
            info_from_row(row, active)
        })
        .collect()
}

fn info_from_row(row: CredentialRow, active: bool) -> CredentialInfo {
    CredentialInfo {
        id: row.id,
        integration_id: row.integration_id,
        label: row.label,
        value: row.value,
        active,
        time_created: row.time_created,
        time_updated: row.time_updated,
    }
}

fn value_kind(value: &Value) -> &str {
    value.get("type").and_then(Value::as_str).unwrap_or("key")
}

pub fn value_secret(value: &Value) -> Option<String> {
    let kind = value.get("type").and_then(Value::as_str)?;
    let key = match kind {
        "key" => value.get("key").and_then(Value::as_str),
        "oauth" => value.get("access").and_then(Value::as_str),
        _ => None,
    }?;
    let key = key.trim();
    if key.is_empty() {
        None
    } else {
        Some(key.to_string())
    }
}

fn normalize_metadata(value: Option<&Value>) -> Result<Option<Value>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => {
            if map.is_empty() {
                Ok(None)
            } else {
                Ok(Some(Value::Object(map.clone())))
            }
        }
        Some(_) => Err("Credential metadata must be an object".to_string()),
    }
}

/// Validate and normalize a credential value (including the legacy `configuration` key field).
pub fn normalize_credential_value(value: &Value) -> Result<Value, String> {
    let Some(obj) = value.as_object() else {
        return Err("Credential value must be an object".to_string());
    };
    let Some(kind) = obj.get("type").and_then(Value::as_str) else {
        return Err("Credential value type is required".to_string());
    };
    match kind {
        "key" => {
            let Some(key) = obj.get("key").and_then(Value::as_str) else {
                return Err("Key credential requires a string key".to_string());
            };
            let mut metadata: Map<String, Value> = match obj.get("metadata") {
                None | Some(Value::Null) => Map::new(),
                Some(Value::Object(map)) => map.clone(),
                Some(_) => return Err("Credential metadata must be an object".to_string()),
            };
            if let Some(configuration) = obj.get("configuration").and_then(Value::as_object) {
                for (key, value) in configuration {
                    metadata.insert(key.clone(), value.clone());
                }
            }
            let mut out = Map::new();
            out.insert("type".to_string(), json!("key"));
            out.insert("key".to_string(), json!(key));
            if !metadata.is_empty() {
                out.insert("metadata".to_string(), Value::Object(metadata));
            }
            Ok(Value::Object(out))
        }
        "oauth" => {
            let Some(method_id) = obj.get("methodID").and_then(Value::as_str) else {
                return Err("OAuth credential requires methodID".to_string());
            };
            let Some(refresh) = obj.get("refresh").and_then(Value::as_str) else {
                return Err("OAuth credential requires refresh".to_string());
            };
            let Some(access) = obj.get("access").and_then(Value::as_str) else {
                return Err("OAuth credential requires access".to_string());
            };
            let expires = obj
                .get("expires")
                .and_then(|value| value.as_i64().or_else(|| value.as_f64().map(|f| f as i64)))
                .unwrap_or(0);
            if expires < 0 {
                return Err("OAuth credential expires must not be negative".to_string());
            }
            let metadata = normalize_metadata(obj.get("metadata"))?;
            let mut out = Map::new();
            out.insert("type".to_string(), json!("oauth"));
            out.insert("methodID".to_string(), json!(method_id));
            out.insert("refresh".to_string(), json!(refresh));
            out.insert("access".to_string(), json!(access));
            out.insert("expires".to_string(), json!(expires));
            if let Some(metadata) = metadata {
                out.insert("metadata".to_string(), metadata);
            }
            Ok(Value::Object(out))
        }
        "external" => {
            let Some(method_id) = obj.get("methodID").and_then(Value::as_str) else {
                return Err("External credential requires methodID".to_string());
            };
            let metadata = normalize_metadata(obj.get("metadata"))?;
            let mut out = Map::new();
            out.insert("type".to_string(), json!("external"));
            out.insert("methodID".to_string(), json!(method_id));
            if let Some(metadata) = metadata {
                out.insert("metadata".to_string(), metadata);
            }
            Ok(Value::Object(out))
        }
        _ => Err("Unsupported credential value type".to_string()),
    }
}

fn legacy_auth_value(entry: &Value) -> Option<Value> {
    match entry {
        Value::String(text) if !text.trim().is_empty() => {
            Some(json!({ "type": "key", "key": text }))
        }
        Value::Object(map) => {
            let kind = map.get("type").and_then(Value::as_str).unwrap_or("");
            let field = |names: &[&str]| -> Option<String> {
                names.iter().find_map(|name| {
                    map.get(*name)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .map(str::to_string)
                })
            };
            let refresh = field(&["refresh", "refresh_token", "refreshToken"]);
            let access = field(&["access", "access_token", "accessToken"]);
            if kind == "oauth" || (refresh.is_some() && access.is_some()) {
                let method_id =
                    field(&["methodID", "method_id"]).unwrap_or_else(|| "oauth".to_string());
                let expires = map
                    .get("expires")
                    .and_then(|value| value.as_i64().or_else(|| value.as_f64().map(|f| f as i64)))
                    .unwrap_or(0)
                    .max(0);
                let mut out = Map::new();
                out.insert("type".to_string(), json!("oauth"));
                out.insert("methodID".to_string(), json!(method_id));
                out.insert("refresh".to_string(), json!(refresh.unwrap_or_default()));
                out.insert("access".to_string(), json!(access.unwrap_or_default()));
                out.insert("expires".to_string(), json!(expires));
                if let Some(metadata) = map.get("metadata").and_then(Value::as_object) {
                    if !metadata.is_empty() {
                        out.insert("metadata".to_string(), Value::Object(metadata.clone()));
                    }
                }
                return Some(Value::Object(out));
            }
            let key = field(&["key", "apiKey", "api_key"])
                .or_else(|| {
                    if kind == "api" {
                        field(&["token", "secret"])
                    } else {
                        None
                    }
                })
                .or_else(|| field(&["access", "access_token"]));
            let key = key?;
            let mut out = Map::new();
            out.insert("type".to_string(), json!("key"));
            out.insert("key".to_string(), json!(key));
            if let Some(metadata) = map.get("metadata").and_then(Value::as_object) {
                if !metadata.is_empty() {
                    out.insert("metadata".to_string(), Value::Object(metadata.clone()));
                }
            }
            Some(Value::Object(out))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    fn service() -> (CredentialService, EventBus) {
        let store = Store::open_memory().unwrap();
        let events = EventBus::new();
        (CredentialService::new(store, events.clone()), events)
    }

    #[test]
    fn create_activate_update_remove_semantics_and_events() {
        let (service, events) = service();
        let mut rx = events.subscribe();

        let first = service
            .create(CreateCredentialInput {
                id: Some("cred_a".to_string()),
                integration_id: "openai".to_string(),
                label: Some("personal".to_string()),
                value: json!({ "type": "key", "key": "secret-a" }),
                activate: None,
            })
            .unwrap();
        assert!(first.active);
        assert_eq!(first.label, "personal");
        let updated = serde_json::from_str::<Value>(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(updated["type"], "credential.updated");
        assert_eq!(updated["data"]["integrationID"], "openai");
        assert_eq!(updated["data"]["credentialID"], "cred_a");
        assert!(updated.get("location").is_none());
        let switched = serde_json::from_str::<Value>(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(switched["type"], "credential.switched");
        assert_eq!(switched["data"]["credentialID"], "cred_a");

        let duplicate = service.create(CreateCredentialInput {
            id: Some("cred_a".to_string()),
            integration_id: "openai".to_string(),
            label: None,
            value: json!({ "type": "key", "key": "other" }),
            activate: None,
        });
        assert!(matches!(duplicate, Err(CredentialError::Conflict(_))));

        // activate: false keeps the existing active credential.
        let second = service
            .create(CreateCredentialInput {
                id: Some("cred_b".to_string()),
                integration_id: "openai".to_string(),
                label: Some("work".to_string()),
                value: json!({ "type": "key", "key": "secret-b" }),
                activate: Some(false),
            })
            .unwrap();
        assert!(!second.active);
        while rx.try_recv().is_ok() {}
        let entries = service.entries().unwrap();
        let active_id = entries
            .iter()
            .find(|entry| entry["active"] == true)
            .and_then(|entry| entry["id"].as_str())
            .unwrap();
        assert_eq!(active_id, "cred_a");
        assert_eq!(entries.last().unwrap()["id"], "cred_a");

        assert!(service.activate("cred_b").unwrap());
        let switched = serde_json::from_str::<Value>(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(switched["type"], "credential.switched");
        assert_eq!(switched["data"]["credentialID"], "cred_b");
        assert_eq!(service.active_key("openai").as_deref(), Some("secret-b"));
        assert!(!service.activate("cred_b").unwrap());

        assert!(service.update_label("cred_b", "renamed").unwrap());
        let updated = serde_json::from_str::<Value>(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(updated["type"], "credential.updated");
        assert_eq!(service.get("cred_b").unwrap().unwrap().label, "renamed");
        assert!(!service.update_label("cred_b", "renamed").unwrap());

        // Removing the active credential promotes the remaining one and emits switched.
        assert!(service.remove("cred_b").unwrap());
        let updated = serde_json::from_str::<Value>(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(updated["type"], "credential.updated");
        assert_eq!(updated["data"]["credentialID"], "cred_b");
        let switched = serde_json::from_str::<Value>(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(switched["type"], "credential.switched");
        assert_eq!(switched["data"]["credentialID"], "cred_a");
        assert_eq!(service.active_key("openai").as_deref(), Some("secret-a"));

        // Removing the last credential emits switched with null.
        assert!(service.remove("cred_a").unwrap());
        let _updated = serde_json::from_str::<Value>(&rx.try_recv().unwrap()).unwrap();
        let switched = serde_json::from_str::<Value>(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(switched["type"], "credential.switched");
        assert!(switched["data"]["credentialID"].is_null());
        assert!(service.entries().unwrap().is_empty());
    }

    #[test]
    fn create_activates_when_no_current_credential_exists() {
        let (service, _events) = service();
        let created = service
            .create(CreateCredentialInput {
                id: None,
                integration_id: "anthropic".to_string(),
                label: None,
                value: json!({ "type": "key", "key": "k" }),
                activate: Some(false),
            })
            .unwrap();
        assert!(created.active);
        assert!(created.id.starts_with("cred_"));
        assert_eq!(created.label, "default");
    }

    #[test]
    fn migrate_legacy_auth_json_imports_key_and_oauth_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        std::fs::write(
            &path,
            r#"{
                "openai": { "type": "api", "key": "sk-legacy" },
                "opencode": { "type": "oauth", "refresh": "r", "access": "a", "expires": 123 }
            }"#,
        )
        .unwrap();
        let (service, _events) = service();
        assert_eq!(service.migrate_legacy_auth_file(&path).unwrap(), 2);
        // Second call is a no-op because the table is no longer empty.
        assert_eq!(service.migrate_legacy_auth_file(&path).unwrap(), 0);
        assert_eq!(service.active_key("openai").as_deref(), Some("sk-legacy"));
        let opencode = service.active_for("opencode").unwrap();
        assert_eq!(opencode.value["type"], "oauth");
        assert_eq!(opencode.value["access"], "a");
        assert_eq!(opencode.value["refresh"], "r");
        assert_eq!(opencode.value["expires"], 123);
    }

    #[test]
    fn credential_values_validate_and_normalize_legacy_configuration() {
        let value = normalize_credential_value(&json!({
            "type": "key",
            "key": "k",
            "metadata": { "a": "1" },
            "configuration": { "b": "2" }
        }))
        .unwrap();
        assert_eq!(value["metadata"], json!({"a": "1", "b": "2"}));
        assert!(value.get("configuration").is_none());
        assert!(normalize_credential_value(&json!({"type": "key"})).is_err());
        assert!(normalize_credential_value(&json!({"type": "unknown"})).is_err());
    }
}
