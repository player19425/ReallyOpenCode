//! Native config loading: JSONC files, deep merge, `{env:VAR}` and `{file:path}` substitution.
//!
//! Sources are loaded in order, later overriding earlier:
//! global `opencode.json` then `opencode.jsonc`, optional explicit `$OPENCODE_CONFIG`,
//! then project `opencode.json`, `opencode.jsonc`, `.opencode/opencode.json`, `.opencode/opencode.jsonc`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// Handle to the loaded configuration. Cheap to clone; reloads swap atomically.
#[derive(Clone)]
pub struct ConfigService {
    inner: Arc<RwLock<State>>,
}

struct State {
    directory: PathBuf,
    value: Value,
}

impl ConfigService {
    /// Loads global + project config for `directory`. Missing files are fine (empty config).
    pub fn load(directory: &Path) -> anyhow::Result<Self> {
        let directory = directory.to_path_buf();
        let value = load_merged(&directory, &resolve_sources(&directory));
        Ok(Self {
            inner: Arc::new(RwLock::new(State { directory, value })),
        })
    }

    /// Project directory this service was loaded for.
    pub fn directory(&self) -> PathBuf {
        match self.inner.read() {
            Ok(state) => state.directory.clone(),
            Err(poisoned) => poisoned.into_inner().directory.clone(),
        }
    }

    /// Current merged config object (never panics; returns {} on failure).
    pub fn config(&self) -> Value {
        self.with_value(|value| value.clone())
    }

    /// Re-read all config files (atomic swap on success).
    pub fn reload(&self) -> anyhow::Result<()> {
        let directory = self.directory();
        let value = load_merged(&directory, &resolve_sources(&directory));
        let mut guard = match self.inner.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.value = value;
        Ok(())
    }

    /// `provider` map of the merged config.
    pub fn providers(&self) -> Map<String, Value> {
        self.with_value(|value| object_at(value, "provider").unwrap_or_default())
    }

    /// Merged `provider.<id>` object if any.
    pub fn provider_config(&self, id: &str) -> Option<Value> {
        self.with_value(|value| {
            value
                .get("provider")
                .and_then(|providers| providers.as_object())
                .and_then(|providers| providers.get(id))
                .cloned()
        })
    }

    /// config.model string (e.g. "anthropic/claude-sonnet-4-5") if set.
    pub fn model_string(&self) -> Option<String> {
        self.with_value(|value| string_at(value, "model"))
    }

    pub fn small_model_string(&self) -> Option<String> {
        self.with_value(|value| string_at(value, "small_model"))
    }

    /// Legacy config.permission (string or object) if set.
    pub fn permission(&self) -> Value {
        self.with_value(|value| {
            value
                .get("permission")
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new()))
        })
    }

    /// Modern config.permissions ruleset array if set.
    pub fn permissions(&self) -> Value {
        self.with_value(|value| {
            value
                .get("permissions")
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new()))
        })
    }

    /// Permission rule sources in evaluation order: legacy `permission` first, then modern
    /// `permissions`. Rule evaluation is last-match-wins, so modern entries override legacy ones.
    pub fn permission_values(&self) -> Vec<Value> {
        self.with_value(|value| {
            let mut values = Vec::new();
            if let Some(legacy) = value.get("permission").filter(|item| !item.is_null()) {
                values.push(legacy.clone());
            }
            if let Some(modern) = value.get("permissions").filter(|item| !item.is_null()) {
                values.push(modern.clone());
            }
            values
        })
    }

    /// config.agent map.
    pub fn agents_config(&self) -> Map<String, Value> {
        self.with_value(|value| object_at(value, "agent").unwrap_or_default())
    }

    /// config.instructions: list of strings (paths/globs) from merged config.
    pub fn instructions(&self) -> Vec<String> {
        self.with_value(|value| match value.get("instructions") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|item| item.as_str().map(String::from))
                .collect(),
            Some(Value::String(single)) => vec![single.clone()],
            _ => Vec::new(),
        })
    }

    /// config.mcp map.
    pub fn mcp_config(&self) -> Map<String, Value> {
        self.with_value(|value| object_at(value, "mcp").unwrap_or_default())
    }

    /// config.keybinds or other raw top-level field.
    pub fn get(&self, key: &str) -> Option<Value> {
        self.with_value(|value| value.get(key).cloned())
    }

    /// Deterministic project id for a directory: "proj_" + first 12 hex chars of sha256(canonical directory) (lowercase).
    pub fn project_id(directory: &Path) -> String {
        let canonical =
            std::fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf());
        let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
        let hex = hex::encode(digest);
        format!("proj_{}", &hex[..12])
    }

    fn with_value<R>(&self, f: impl FnOnce(&Value) -> R) -> R {
        match self.inner.read() {
            Ok(state) => f(&state.value),
            Err(poisoned) => f(&poisoned.into_inner().value),
        }
    }
}

/// Strip JSONC comments and trailing commas, preserving strings. Public for tests.
pub fn strip_jsonc(input: &str) -> String {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out: Vec<u8> = Vec::with_capacity(len);
    let mut i = 0usize;
    let mut in_string = false;
    while i < len {
        let b = bytes[i];
        if in_string {
            out.push(b);
            if b == b'\\' {
                if i + 1 < len {
                    out.push(bytes[i + 1]);
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => {
                in_string = true;
                out.push(b);
                i += 1;
            }
            b'/' if i + 1 < len && bytes[i + 1] == b'/' => {
                i += 2;
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
                if i < len {
                    out.push(b'\n');
                    i += 1;
                }
            }
            b'/' if i + 1 < len && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                if i + 1 < len {
                    i += 2;
                } else {
                    i = len;
                }
            }
            b',' => {
                if matches!(next_significant(bytes, i + 1), Some(b'}') | Some(b']')) {
                    i += 1;
                } else {
                    out.push(b);
                    i += 1;
                }
            }
            _ => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn next_significant(bytes: &[u8], mut i: usize) -> Option<u8> {
    let len = bytes.len();
    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            if i + 1 < len {
                i += 2;
            } else {
                return None;
            }
            continue;
        }
        return Some(b);
    }
    None
}

/// Objects merge recursively; arrays and scalars are replaced by the overlay.
fn deep_merge(base: &mut Value, overlay: &Value) {
    match (base, overlay) {
        (Value::Object(base_map), Value::Object(overlay_map)) => {
            for (key, value) in overlay_map {
                match base_map.get_mut(key) {
                    Some(existing) if existing.is_object() && value.is_object() => {
                        deep_merge(existing, value);
                    }
                    _ => {
                        base_map.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (base, overlay) => *base = overlay.clone(),
    }
}

fn resolve_sources(directory: &Path) -> Vec<PathBuf> {
    let global = global_config_dir();
    let mut sources = Vec::with_capacity(7);
    sources.push(global.join("opencode.json"));
    sources.push(global.join("opencode.jsonc"));
    if let Some(explicit) = env_path("OPENCODE_CONFIG") {
        sources.push(explicit);
    }
    sources.push(directory.join("opencode.json"));
    sources.push(directory.join("opencode.jsonc"));
    sources.push(directory.join(".opencode").join("opencode.json"));
    sources.push(directory.join(".opencode").join("opencode.jsonc"));
    sources
}

fn load_merged(directory: &Path, sources: &[PathBuf]) -> Value {
    let mut merged = Value::Object(Map::new());
    // `OPENCODE_CONFIG_CONTENT`: inline JSON config merged after the files (highest priority), as in the TS CLI.
    let inline = std::env::var("OPENCODE_CONFIG_CONTENT")
        .ok()
        .filter(|text| !text.trim().is_empty());
    for path in sources {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "ignoring unreadable config file");
                continue;
            }
        };
        let stripped = strip_jsonc(&text);
        let mut value: Value = match serde_json::from_str(&stripped) {
            Ok(value) => value,
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "ignoring malformed config file");
                continue;
            }
        };
        if !value.is_object() {
            tracing::warn!(path = %path.display(), "ignoring config file whose root is not an object");
            continue;
        }
        let base = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(directory);
        substitute_value(&mut value, base);
        deep_merge(&mut merged, &value);
    }
    if let Some(text) = inline {
        match serde_json::from_str::<Value>(&text) {
            Ok(mut value) if value.is_object() => {
                substitute_value(&mut value, directory);
                deep_merge(&mut merged, &value);
            }
            Ok(_) => tracing::warn!("ignoring OPENCODE_CONFIG_CONTENT whose root is not an object"),
            Err(err) => tracing::warn!(error = %err, "ignoring malformed OPENCODE_CONFIG_CONTENT"),
        }
    }
    merged
}

fn substitute_value(value: &mut Value, base_dir: &Path) {
    substitute_value_with(value, base_dir, &|name| std::env::var(name).ok());
}

fn substitute_value_with<F: Fn(&str) -> Option<String>>(
    value: &mut Value,
    base_dir: &Path,
    lookup: &F,
) {
    match value {
        Value::String(text) => {
            *text = substitute_string(text, base_dir, lookup);
        }
        Value::Array(items) => {
            for item in items {
                substitute_value_with(item, base_dir, lookup);
            }
        }
        Value::Object(map) => {
            let old = std::mem::take(map);
            let mut next = Map::new();
            for (key, mut item) in old {
                let resolved_key = substitute_string(&key, base_dir, lookup);
                substitute_value_with(&mut item, base_dir, lookup);
                next.insert(resolved_key, item);
            }
            *map = next;
        }
        _ => {}
    }
}

fn substitute_string<F: Fn(&str) -> Option<String>>(
    input: &str,
    base_dir: &Path,
    lookup: &F,
) -> String {
    if !input.contains("{env:") && !input.contains("{file:") {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    loop {
        let env_pos = rest.find("{env:");
        let file_pos = rest.find("{file:");
        let (pos, kind_len) = match (env_pos, file_pos) {
            (Some(env_at), Some(file_at)) => {
                if env_at <= file_at {
                    (env_at, 5)
                } else {
                    (file_at, 6)
                }
            }
            (Some(env_at), None) => (env_at, 5),
            (None, Some(file_at)) => (file_at, 6),
            (None, None) => {
                out.push_str(rest);
                break;
            }
        };
        let after = &rest[pos + kind_len..];
        let Some(end) = after.find('}') else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..pos]);
        let token = &after[..end];
        if kind_len == 5 {
            out.push_str(&lookup(token).unwrap_or_default());
        } else {
            out.push_str(&read_reference_file(token, base_dir));
        }
        rest = &after[end + 1..];
    }
    out
}

fn read_reference_file(reference: &str, base_dir: &Path) -> String {
    let reference = reference.trim();
    let path = if let Some(rest) = reference.strip_prefix("~/") {
        home_dir()
            .map(|home| home.join(rest))
            .unwrap_or_else(|| base_dir.join(reference))
    } else {
        let candidate = PathBuf::from(reference);
        if candidate.is_absolute() {
            candidate
        } else {
            base_dir.join(candidate)
        }
    };
    match std::fs::read_to_string(&path) {
        Ok(content) => content.trim().to_string(),
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "config file reference is missing or unreadable"
            );
            String::new()
        }
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn home_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        env_path("USERPROFILE").or_else(|| env_path("HOME"))
    } else {
        env_path("HOME").or_else(|| env_path("USERPROFILE"))
    }
}

/// The real OpenCode global config directory: `$OPENCODE_CONFIG_DIR`, else `$XDG_CONFIG_HOME/opencode`, else
/// `~/.config/opencode` on every platform (the TypeScript CLI uses the XDG layout on Windows too).
fn global_config_dir() -> PathBuf {
    if let Some(dir) = env_path("OPENCODE_CONFIG_DIR") {
        return dir;
    }
    if let Some(xdg) = env_path("XDG_CONFIG_HOME") {
        return xdg.join("opencode");
    }
    home_dir()
        .unwrap_or_default()
        .join(".config")
        .join("opencode")
}

fn object_at(value: &Value, key: &str) -> Option<Map<String, Value>> {
    value.get(key).and_then(|item| item.as_object()).cloned()
}

fn string_at(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(|item| item.as_str())
        .map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strip_jsonc_handles_comments_trailing_commas_and_strings() {
        let source = r#"{
            // line comment with { braces } and "quotes"
            "url": "https://example.com/a//b",
            "text": "a \" // not a comment /* still string */ ,",
            /* block
               comment */
            "arr": [1, 2, 3,],
            "nested": {
                "a": 1, // trailing note
            },
        }"#;
        let stripped = strip_jsonc(source);
        let parsed: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(parsed["url"], "https://example.com/a//b");
        assert_eq!(parsed["text"], "a \" // not a comment /* still string */ ,");
        assert_eq!(parsed["arr"], json!([1, 2, 3]));
        assert_eq!(parsed["nested"]["a"], 1);
    }

    #[test]
    fn strip_jsonc_removes_bom_and_preserves_plain_json() {
        let source = "\u{feff}{\"a\": [1, 2], \"b\": \"x\"}";
        let stripped = strip_jsonc(source);
        let parsed: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(parsed, json!({"a": [1, 2], "b": "x"}));
    }

    #[test]
    fn deep_merge_merges_objects_and_replaces_arrays_and_scalars() {
        let mut base = json!({
            "a": 1,
            "obj": {"x": 1, "y": 2},
            "arr": [1, 2],
            "keep": true
        });
        let overlay = json!({
            "obj": {"y": 3, "z": 4},
            "arr": [9],
            "a": null,
            "new": "value"
        });
        deep_merge(&mut base, &overlay);
        assert_eq!(
            base,
            json!({
                "a": null,
                "obj": {"x": 1, "y": 3, "z": 4},
                "arr": [9],
                "keep": true,
                "new": "value"
            })
        );
    }

    #[test]
    fn substitutes_env_and_file_references() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("secret.txt"), "  file-secret\n").unwrap();
        let mut value = json!({
            "env": "{env:PRESENT}",
            "missing": "{env:ABSENT}-tail",
            "file": "{file:secret.txt}",
            "missing_file": "{file:nope.txt}",
            "nested": ["{env:PRESENT}", 42]
        });
        substitute_value_with(&mut value, dir.path(), &|name| {
            (name == "PRESENT").then(|| "env-secret".to_string())
        });
        assert_eq!(value["env"], "env-secret");
        assert_eq!(value["missing"], "-tail");
        assert_eq!(value["file"], "file-secret");
        assert_eq!(value["missing_file"], "");
        assert_eq!(value["nested"], json!(["env-secret", 42]));
    }

    #[test]
    fn project_id_is_stable_and_well_formed() {
        let dir = tempfile::tempdir().unwrap();
        let first = ConfigService::project_id(dir.path());
        let second = ConfigService::project_id(dir.path());
        assert_eq!(first, second);
        assert!(first.starts_with("proj_"));
        assert_eq!(first.len(), 5 + 12);
        let suffix = &first[5..];
        assert!(
            suffix
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        let other = tempfile::tempdir().unwrap();
        assert_ne!(first, ConfigService::project_id(other.path()));
    }

    #[test]
    fn loads_sources_in_order_with_per_file_relative_substitution() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join(".opencode");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(
            dir.path().join("opencode.json"),
            r#"{ "model": "a/one", "provider": { "x": { "timeout": 1 } }, "arr": [1, 2] }"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("opencode.jsonc"),
            r#"{
                // override model, keep provider.x.timeout
                "model": "a/two",
                "provider": { "x": { "name": "x-override" } },
                "arr": [3],
                "instructions": ["a.md", "b.md"],
            }"#,
        )
        .unwrap();
        std::fs::write(nested.join("secret.txt"), "nested-secret\n").unwrap();
        std::fs::write(
            nested.join("opencode.jsonc"),
            r#"{ "provider": { "x": { "key": "{file:secret.txt}" } }, "small_model": "a/small" }"#,
        )
        .unwrap();
        let value = load_merged(
            dir.path(),
            &[
                dir.path().join("opencode.json"),
                dir.path().join("opencode.jsonc"),
                nested.join("opencode.jsonc"),
            ],
        );
        let service = ConfigService {
            inner: Arc::new(RwLock::new(State {
                directory: dir.path().to_path_buf(),
                value,
            })),
        };
        assert_eq!(service.model_string().as_deref(), Some("a/two"));
        assert_eq!(service.small_model_string().as_deref(), Some("a/small"));
        assert_eq!(service.instructions(), vec!["a.md", "b.md"]);
        let provider = service.provider_config("x").unwrap();
        assert_eq!(provider["timeout"], 1);
        assert_eq!(provider["name"], "x-override");
        assert_eq!(provider["key"], "nested-secret");
        assert_eq!(service.get("arr"), Some(json!([3])));
        assert_eq!(service.directory(), dir.path().to_path_buf());
    }

    #[test]
    fn permission_values_merges_legacy_then_modern() {
        let dir = tempfile::tempdir().unwrap();
        let value = json!({
            "permission": { "edit": "ask" },
            "permissions": [
                { "action": "edit", "resource": "docs/**", "effect": "allow" }
            ]
        });
        let service = ConfigService {
            inner: Arc::new(RwLock::new(State {
                directory: dir.path().to_path_buf(),
                value,
            })),
        };
        assert_eq!(service.permission(), json!({ "edit": "ask" }));
        assert_eq!(
            service.permissions(),
            json!([{ "action": "edit", "resource": "docs/**", "effect": "allow" }])
        );
        let merged = service.permission_values();
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0], json!({ "edit": "ask" }));
        assert_eq!(
            merged[1],
            json!([{ "action": "edit", "resource": "docs/**", "effect": "allow" }])
        );
    }
}
