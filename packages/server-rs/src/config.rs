//! Native config loading: JSONC files, deep merge, `{env:VAR}` and `{file:path}` substitution.
//!
//! Sources are loaded in order, later overriding earlier:
//! global `opencode.json` then `opencode.jsonc`, optional explicit `$OPENCODE_CONFIG`,
//! then project ancestor `opencode.json`/`opencode.jsonc` and `.opencode/opencode.json(c)`.
//!
//! Legacy `provider.<id>` entries (with `options`) are normalized in memory to canonical
//! `providers.<id>` entries (with `settings`) so the rest of the server only sees one shape.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::UNIX_EPOCH;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// Handle to the loaded configuration. Cheap to clone; reloads swap atomically.
#[derive(Clone)]
pub struct ConfigService {
    inner: Arc<RwLock<State>>,
    revision: Arc<AtomicU64>,
}

struct State {
    directory: PathBuf,
    global_dir: PathBuf,
    value: Value,
    entries: Vec<Value>,
    fingerprint: Fingerprint,
}

#[derive(Clone, PartialEq, Eq)]
struct Fingerprint {
    files: Vec<(PathBuf, Option<(u64, u128)>)>,
    dirs: Vec<(PathBuf, bool)>,
    explicit: Option<PathBuf>,
    inline: Option<String>,
}

struct LoadedState {
    value: Value,
    entries: Vec<Value>,
    fingerprint: Fingerprint,
}

impl ConfigService {
    /// Loads global + project config for `directory`. Missing files are fine (empty config).
    pub fn load(directory: &Path) -> anyhow::Result<Self> {
        Self::load_with_global(directory, &global_config_dir())
    }

    /// Loads config with an explicit global config directory (used by tests to stay isolated from the user's config).
    pub fn load_with_global(directory: &Path, global_dir: &Path) -> anyhow::Result<Self> {
        let directory = directory.to_path_buf();
        let global_dir = global_dir.to_path_buf();
        let loaded = load_state(&directory, &global_dir);
        Ok(Self {
            inner: Arc::new(RwLock::new(State {
                directory,
                global_dir,
                value: loaded.value,
                entries: loaded.entries,
                fingerprint: loaded.fingerprint,
            })),
            revision: Arc::new(AtomicU64::new(1)),
        })
    }

    /// Project directory this service was loaded for.
    pub fn directory(&self) -> PathBuf {
        match self.inner.read() {
            Ok(state) => state.directory.clone(),
            Err(poisoned) => poisoned.into_inner().directory.clone(),
        }
    }

    /// Global config directory used by this service.
    pub fn global_dir(&self) -> PathBuf {
        match self.inner.read() {
            Ok(state) => state.global_dir.clone(),
            Err(poisoned) => poisoned.into_inner().global_dir.clone(),
        }
    }

    /// Revision of the loaded snapshot. Increases whenever the config content changes.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }

    /// Current merged config object (never panics; returns {} on failure).
    pub fn config(&self) -> Value {
        self.with_value(|value| value.clone())
    }

    /// Re-read all config files (atomic swap on success).
    pub fn reload(&self) -> anyhow::Result<()> {
        let (directory, global_dir, old_value, old_entries) = {
            let state = match self.inner.read() {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
            (
                state.directory.clone(),
                state.global_dir.clone(),
                state.value.clone(),
                state.entries.clone(),
            )
        };
        let loaded = load_state(&directory, &global_dir);
        let changed = loaded.value != old_value || loaded.entries != old_entries;
        let mut guard = match self.inner.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.value = loaded.value;
        guard.entries = loaded.entries;
        guard.fingerprint = loaded.fingerprint;
        drop(guard);
        if changed {
            self.revision.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }

    /// Reload only when a source file's mtime/size (or the inline config) changed.
    /// Returns true when the effective config or entries actually changed.
    pub fn reload_if_changed(&self) -> bool {
        let (directory, global_dir, previous) = {
            let state = match self.inner.read() {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
            (
                state.directory.clone(),
                state.global_dir.clone(),
                state.fingerprint.clone(),
            )
        };
        let current = fingerprint_for(&directory, &global_dir);
        if current == previous {
            return false;
        }
        let loaded = load_state(&directory, &global_dir);
        let mut guard = match self.inner.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let changed = guard.value != loaded.value || guard.entries != loaded.entries;
        guard.value = loaded.value;
        guard.entries = loaded.entries;
        guard.fingerprint = loaded.fingerprint;
        drop(guard);
        if changed {
            self.revision.fetch_add(1, Ordering::SeqCst);
        }
        changed
    }

    /// Config documents and discovery sources, lowest to highest priority (`GET /api/config`).
    pub fn entries(&self) -> Vec<Value> {
        match self.inner.read() {
            Ok(state) => state.entries.clone(),
            Err(poisoned) => poisoned.into_inner().entries.clone(),
        }
    }

    /// Canonical `providers` map of the merged config (legacy `provider` normalized).
    pub fn providers(&self) -> Map<String, Value> {
        self.with_value(|value| {
            canonical_providers(value)
                .and_then(|item| item.as_object().cloned())
                .unwrap_or_default()
        })
    }

    /// Merged canonical `providers.<id>` object if any.
    pub fn provider_config(&self, id: &str) -> Option<Value> {
        self.with_value(|value| {
            canonical_providers(value).and_then(|providers| providers.get(id).cloned())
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

    /// config.agents map (canonical `agents`, legacy `agent` merged underneath).
    pub fn agents_config(&self) -> Map<String, Value> {
        self.with_value(|value| canonical_agents(value))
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
        self.with_value(|value| {
            let raw = object_at(value, "mcp").unwrap_or_default();
            let mut out = Map::new();
            // Current OpenCode configs nest servers under `mcp.servers`; older ones list them directly under `mcp`.
            if let Some(servers) = raw.get("servers").and_then(Value::as_object) {
                for (name, cfg) in servers {
                    out.insert(name.clone(), cfg.clone());
                }
            }
            for (name, cfg) in raw {
                if name != "servers" {
                    out.insert(name, cfg);
                }
            }
            out
        })
    }

    /// config.keybinds or other raw top-level field.
    pub fn get(&self, key: &str) -> Option<Value> {
        self.with_value(|value| value.get(key).cloned())
    }

    /// Message explaining that managed policy denies `experimental.server.pair` (`*`), if it does.
    ///
    /// Mirrors the TypeScript `RemoteAccess.make` policy lookup over merged config: top-level `policies` wins over the
    /// deprecated `experimental.policies`, and within a list the last matching statement wins.
    pub fn remote_access_denied(&self) -> Option<String> {
        self.with_value(|value| {
            policy_decision(value, "experimental.server.pair", "*")
                .is_some_and(|effect| effect == "deny")
                .then(|| "Blocked by configuration policy: remote access is turned off".to_string())
        })
    }

    /// Message explaining that managed policy denies `integration.connect` for `integration_id`, if it does.
    pub fn integration_connect_denied(&self, integration_id: &str) -> Option<String> {
        self.with_value(|value| {
            let denied = policy_decision(value, "integration.connect", integration_id)
                .is_some_and(|effect| effect == "deny");
            denied.then(|| {
                format!(
                    "Blocked by configuration policy: connecting {integration_id} is not allowed"
                )
            })
        })
    }

    /// Deterministic project id for a directory: "proj_" + first 12 hex chars of sha256(canonical directory) (lowercase).
    pub fn project_id(directory: &Path) -> String {
        let canonical =
            std::fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf());
        let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
        let hex = hex::encode(digest);
        format!("proj_{}", &hex[..12])
    }

    /// Applies a validated `Config.Patch` to the highest-precedence global config document,
    /// preserving JSONC comments, then reloads config.
    pub fn update_global(&self, patch: &Value) -> Result<(), ConfigUpdateError> {
        validate_patch(patch).map_err(ConfigUpdateError::Invalid)?;
        let global_dir = self.global_dir();
        let target = pick_global_update_path(&global_dir);
        let text = match std::fs::read_to_string(&target) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => "{}\n".to_string(),
            Err(err) => return Err(ConfigUpdateError::Io(err.to_string())),
        };
        let updated = apply_config_patch(&text, patch).map_err(ConfigUpdateError::Invalid)?;
        let updated = if updated.ends_with('\n') {
            updated
        } else {
            format!("{updated}\n")
        };
        write_atomic(&target, &updated).map_err(|err| ConfigUpdateError::Io(err.to_string()))?;
        let _ = self.reload();
        Ok(())
    }

    /// Merge a patch into the global ReallyCode-only settings (`reallyopencode.json`) and reload.
    pub fn update_really_global(&self, patch: &Value) -> Result<(), ConfigUpdateError> {
        let path = self.global_dir().join("reallyopencode.json");
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => "{}\n".to_string(),
            Err(err) => return Err(ConfigUpdateError::Io(err.to_string())),
        };
        let mut current: Value = serde_json::from_str(&text).map_err(|err| ConfigUpdateError::Invalid(err.to_string()))?;
        if !current.is_object() {
            current = serde_json::json!({});
        }
        deep_merge(&mut current, patch);
        let updated = serde_json::to_string_pretty(&current).map_err(|err| ConfigUpdateError::Invalid(err.to_string()))? + "\n";
        write_atomic(&path, &updated).map_err(|err| ConfigUpdateError::Io(err.to_string()))?;
        let _ = self.reload();
        Ok(())
    }

    fn with_value<R>(&self, f: impl FnOnce(&Value) -> R) -> R {
        match self.inner.read() {
            Ok(state) => f(&state.value),
            Err(poisoned) => f(&poisoned.into_inner().value),
        }
    }
}

#[derive(Debug)]
pub enum ConfigUpdateError {
    Invalid(String),
    Io(String),
}

impl std::fmt::Display for ConfigUpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) | Self::Io(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for ConfigUpdateError {}

// ---------------------------------------------------------------------------------------------------------------
// Source discovery and loading

fn project_directories(directory: &Path, global_dir: &Path) -> Vec<PathBuf> {
    let directory_abs = absolute_clean(directory);
    let global_abs = absolute_clean(global_dir);
    if same_path(&directory_abs, &global_abs) {
        return Vec::new();
    }
    let mut dirs = Vec::new();
    let mut cursor = Some(directory_abs.clone());
    while let Some(dir) = cursor {
        if !same_path(&dir, &global_abs) {
            dirs.push(dir.clone());
        }
        cursor = dir.parent().map(|parent| parent.to_path_buf());
    }
    dirs.reverse();
    dirs
}

fn same_path(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    } else {
        a == b
    }
}

fn absolute_clean(path: &Path) -> PathBuf {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    crate::util::clean_path(std::fs::canonicalize(&path).unwrap_or_else(|_| lexically_clean(&path)))
}

fn lexically_clean(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn explicit_config_path() -> Option<PathBuf> {
    env_path("OPENCODE_CONFIG")
}

fn inline_config_content() -> Option<String> {
    std::env::var("OPENCODE_CONFIG_CONTENT")
        .ok()
        .filter(|text| !text.trim().is_empty())
}

/// ReallyOpenCode-only settings files (`reallyopencode.json`), kept apart from OpenCode's config files.
fn really_candidates(directory: &Path, global_dir: &Path) -> Vec<PathBuf> {
    let mut files = vec![global_dir.join("reallyopencode.json")];
    for dir in project_directories(directory, global_dir) {
        files.push(dir.join("reallyopencode.json"));
        files.push(dir.join(".opencode").join("reallyopencode.json"));
    }
    files
}

fn source_candidates(directory: &Path, global_dir: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut files = Vec::new();
    files.push(global_dir.join("opencode.json"));
    files.push(global_dir.join("opencode.jsonc"));
    if let Some(explicit) = explicit_config_path() {
        files.push(explicit);
    }
    let mut dirs = Vec::new();
    dirs.push(global_dir.to_path_buf());
    for dir in project_directories(directory, global_dir) {
        files.push(dir.join("opencode.json"));
        files.push(dir.join("opencode.jsonc"));
        let nested = dir.join(".opencode");
        files.push(nested.join("opencode.json"));
        files.push(nested.join("opencode.jsonc"));
        dirs.push(nested);
    }
    files.extend(really_candidates(directory, global_dir));
    (files, dirs)
}

fn file_stamp(path: &Path) -> Option<(u64, u128)> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    Some((metadata.len(), modified))
}

fn fingerprint_for(directory: &Path, global_dir: &Path) -> Fingerprint {
    let (files, dirs) = source_candidates(directory, global_dir);
    let inline = inline_config_content().map(|text| {
        let digest = Sha256::digest(text.as_bytes());
        hex::encode(digest)
    });
    Fingerprint {
        files: files
            .into_iter()
            .map(|path| {
                let stamp = file_stamp(&path);
                (path, stamp)
            })
            .collect(),
        dirs: dirs
            .into_iter()
            .map(|path| {
                let present = path.is_dir();
                (path, present)
            })
            .collect(),
        explicit: explicit_config_path(),
        inline,
    }
}

fn load_state(directory: &Path, global_dir: &Path) -> LoadedState {
    let fingerprint = fingerprint_for(directory, global_dir);
    let mut merged = Value::Object(Map::new());
    let merge_file = |path: &Path, merged: &mut Value| {
        if let Some(info) = load_config_file(path, directory) {
            deep_merge(merged, &info);
        }
    };
    for name in ["opencode.json", "opencode.jsonc"] {
        merge_file(&global_dir.join(name), &mut merged);
    }
    if let Some(explicit) = explicit_config_path() {
        merge_file(&explicit, &mut merged);
    }
    for dir in project_directories(directory, global_dir) {
        for name in ["opencode.json", "opencode.jsonc"] {
            merge_file(&dir.join(name), &mut merged);
        }
        let nested = dir.join(".opencode");
        for name in ["opencode.json", "opencode.jsonc"] {
            merge_file(&nested.join(name), &mut merged);
        }
    }
    if let Some(text) = inline_config_content() {
        if let Some(mut info) = parse_config_text(&text, directory) {
            normalize_document(&mut info);
            substitute_value(&mut info, directory);
            deep_merge(&mut merged, &info);
        }
    }

    let mut entries = Vec::new();
    // Rebuild entries in the same get-order TS exposes: global docs + directory, explicit,
    // project direct docs and .opencode docs/directories, then inline content.
    for name in ["opencode.json", "opencode.jsonc"] {
        add_file_entry(&mut entries, &global_dir.join(name), directory);
    }
    entries.push(json!({
        "type": "directory",
        "path": absolute_clean(global_dir).to_string_lossy(),
    }));
    if let Some(explicit) = explicit_config_path() {
        add_file_entry(&mut entries, &explicit, directory);
    }
    for dir in project_directories(directory, global_dir) {
        for name in ["opencode.json", "opencode.jsonc"] {
            add_file_entry(&mut entries, &dir.join(name), directory);
        }
        let nested = dir.join(".opencode");
        for name in ["opencode.json", "opencode.jsonc"] {
            add_file_entry(&mut entries, &nested.join(name), directory);
        }
        if nested.is_dir() {
            entries.push(json!({
                "type": "directory",
                "path": absolute_clean(&nested).to_string_lossy(),
            }));
        }
    }
    if let Some(text) = inline_config_content() {
        if let Some(mut info) = parse_config_text(&text, directory) {
            normalize_document(&mut info);
            substitute_value(&mut info, directory);
            entries.push(json!({
                "type": "document",
                "info": info,
            }));
        }
    }

    // ReallyOpenCode-only settings live in their own files and are exposed under `reallyopencode`, never merged into
    // OpenCode's top-level config. Existing OpenCode files and `/api/config` entries stay untouched.
    let mut really = Value::Object(Map::new());
    // Only the user's fork settings may opt in; a checkout cannot enable peer messages.
    let mut messaging = false;
    for path in really_candidates(directory, global_dir) {
        if let Some(info) = load_config_file(&path, directory) {
            if path == global_dir.join("reallyopencode.json") {
                messaging = info["agent_messaging"] == true;
            }
            deep_merge(&mut really, &info);
        }
    }
    if let Some(map) = merged.get_mut("reallyopencode").and_then(Value::as_object_mut) {
        map.remove("agent_messaging");
    }
    if let Some(map) = really.as_object_mut().filter(|map| messaging || map.contains_key("agent_messaging")) {
        map.insert("agent_messaging".into(), Value::Bool(messaging));
    }
    if really.as_object().is_some_and(|map| !map.is_empty()) {
        merged["reallyopencode"] = really;
    }

    LoadedState {
        value: merged,
        entries,
        fingerprint,
    }
}

fn add_file_entry(entries: &mut Vec<Value>, path: &Path, directory: &Path) {
    if let Some(info) = load_config_file(path, directory) {
        entries.push(json!({
            "type": "document",
            "path": absolute_clean(path).to_string_lossy(),
            "info": info,
        }));
    }
}

fn load_config_file(path: &Path, directory: &Path) -> Option<Value> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "ignoring unreadable config file");
            return None;
        }
    };
    let mut value = parse_config_text(&text, path.parent().unwrap_or(directory))?;
    normalize_document(&mut value);
    let base = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(directory);
    substitute_value(&mut value, base);
    Some(value)
}

fn parse_config_text(text: &str, _base: &Path) -> Option<Value> {
    let stripped = strip_jsonc(text);
    let value: Value = match serde_json::from_str(&stripped) {
        Ok(value) => value,
        Err(err) => {
            tracing::warn!(error = %err, "ignoring malformed config");
            return None;
        }
    };
    if !value.is_object() {
        tracing::warn!("ignoring config whose root is not an object");
        return None;
    }
    Some(value)
}

fn canonical_providers(value: &Value) -> Option<Value> {
    let native = value.get("providers").and_then(Value::as_object).cloned();
    let legacy = value.get("provider").and_then(Value::as_object);
    if native.is_some() || legacy.is_some() {
        let mut merged = Map::new();
        if let Some(legacy) = legacy {
            for (id, raw) in legacy {
                merged.insert(migrate_provider_id(id), migrate_provider_entry(raw));
            }
        }
        if let Some(native) = native {
            for (id, raw) in native {
                merged.insert(id.clone(), migrate_provider_entry(&raw));
            }
        }
        return Some(Value::Object(merged));
    }
    None
}

fn canonical_agents(value: &Value) -> Map<String, Value> {
    let mut merged = Map::new();
    if let Some(legacy) = value.get("agent").and_then(Value::as_object) {
        for (id, raw) in legacy {
            merged.insert(id.clone(), raw.clone());
        }
    }
    if let Some(native) = value.get("agents").and_then(Value::as_object) {
        for (id, raw) in native {
            merged.insert(id.clone(), raw.clone());
        }
    }
    merged
}

/// Normalize a per-file document for config listings and merging: legacy `provider`/`agent`
/// maps are folded into canonical `providers`/`agents`, with canonical entries winning ties.
pub fn normalize_document(value: &mut Value) {
    let Value::Object(map) = value else {
        return;
    };
    let legacy_providers = map.remove("provider").and_then(|v| match v {
        Value::Object(map) => Some(map),
        _ => None,
    });
    let had_providers = map.contains_key("providers");
    if legacy_providers.is_some() || had_providers {
        let providers = map
            .remove("providers")
            .and_then(|v| match v {
                Value::Object(map) => Some(map),
                _ => None,
            })
            .unwrap_or_default();
        let mut merged = Map::new();
        if let Some(legacy) = legacy_providers {
            for (id, raw) in legacy {
                merged.insert(migrate_provider_id(&id), migrate_provider_entry(&raw));
            }
        }
        if had_providers {
            // Native entries replace same-id legacy entries in place (preserving order).
            for (id, raw) in providers {
                merged.insert(id, migrate_provider_entry(&raw));
            }
        }
        map.insert("providers".to_string(), Value::Object(merged));
    }
    let legacy_agents = map.remove("agent").and_then(|v| match v {
        Value::Object(map) => Some(map),
        _ => None,
    });
    if let Some(legacy) = legacy_agents {
        let agents = map
            .remove("agents")
            .and_then(|v| match v {
                Value::Object(map) => Some(map),
                _ => None,
            })
            .unwrap_or_default();
        let mut merged = Map::new();
        for (id, raw) in legacy {
            merged.insert(id, raw);
        }
        for (id, raw) in agents {
            merged.insert(id, raw);
        }
        map.insert("agents".to_string(), Value::Object(merged));
    }
}

fn migrate_provider_id(id: &str) -> String {
    match id {
        "azure-cognitive-services" => "azure".to_string(),
        "google-vertex-anthropic" => "google-vertex".to_string(),
        other => other.to_string(),
    }
}

fn migrate_provider_entry(raw: &Value) -> Value {
    let Some(obj) = raw.as_object() else {
        return raw.clone();
    };
    let mut out = Map::new();
    let mut settings = Map::new();
    if let Some(options) = obj.get("options").and_then(Value::as_object) {
        for (key, value) in options {
            settings.insert(key.clone(), value.clone());
        }
    }
    if let Some(native) = obj.get("settings").and_then(Value::as_object) {
        for (key, value) in native {
            settings.insert(key.clone(), value.clone());
        }
    }
    if let Some(api) = obj.get("api").and_then(Value::as_str) {
        if !api.is_empty() && !settings.contains_key("baseURL") {
            settings.insert("baseURL".to_string(), Value::String(api.to_string()));
        }
    }
    for (key, value) in obj {
        if matches!(key.as_str(), "options" | "settings") {
            continue;
        }
        if key == "npm" {
            if let Some(text) = value.as_str() {
                if !obj.contains_key("package") {
                    out.insert("package".to_string(), Value::String(package_name(text)));
                }
            }
            continue;
        }
        if key == "api" {
            if let Some(text) = value.as_str() {
                if text.contains("://") || text.starts_with('/') {
                    continue;
                }
            }
        }
        out.insert(key.clone(), value.clone());
    }
    if let Some(Value::Object(models)) = out.get_mut("models") {
        for model in models.values_mut() {
            migrate_model_entry(model);
        }
    }
    if !settings.is_empty() {
        out.insert("settings".to_string(), Value::Object(settings));
    }
    Value::Object(out)
}

fn package_name(raw: &str) -> String {
    match raw {
        "@ai-sdk/openai" => "openai".to_string(),
        "@ai-sdk/anthropic" => "anthropic".to_string(),
        "@ai-sdk/google" => "google".to_string(),
        "@ai-sdk/openai-compatible" => "openai-compatible".to_string(),
        other if other.starts_with("@opencode/ai/providers/") => other
            .trim_start_matches("@opencode/ai/providers/")
            .to_string(),
        other => other.to_string(),
    }
}

fn migrate_model_entry(model: &mut Value) {
    let Some(obj) = model.as_object_mut() else {
        return;
    };
    if let Some(release_date) = obj.remove("release_date") {
        obj.entry("releaseDate".to_string()).or_insert(release_date);
    }
    if let Some(limit) = obj.get("limit").cloned() {
        obj.entry("limit".to_string()).or_insert(limit);
    }
    if let Some(Value::Object(cost)) = obj.get("cost").cloned() {
        let mut cost = cost;
        if let Some(read) = cost.remove("cache_read") {
            let mut cache = match cost.remove("cache") {
                Some(Value::Object(map)) => map,
                _ => Map::new(),
            };
            cache.entry("read".to_string()).or_insert(read);
            cost.insert("cache".to_string(), Value::Object(cache));
        }
        if let Some(write) = cost.remove("cache_write") {
            let mut cache = match cost.remove("cache") {
                Some(Value::Object(map)) => map,
                _ => Map::new(),
            };
            cache.entry("write".to_string()).or_insert(write);
            cost.insert("cache".to_string(), Value::Object(cache));
        }
        obj.insert("cost".to_string(), Value::Array(vec![Value::Object(cost)]));
    }
    // Canonical config lists variants as `[{ "id": ..., "settings": ... }]`; OpenCode configs also
    // write them as a map keyed by id. Normalize the map so `/api/config` matches the canonical
    // schema the TUI/API clients decode (while provider resolution accepts either).
    if let Some(Value::Object(variants)) = obj.get("variants").cloned() {
        let items: Vec<Value> = variants
            .into_iter()
            .map(|(id, value)| {
                let mut item = Map::new();
                item.insert("id".to_string(), Value::String(id));
                match value {
                    Value::Object(mut settings) => {
                        if let Some(nested) = settings.remove("settings") {
                            item.insert("settings".to_string(), nested);
                        } else {
                            item.insert("settings".to_string(), Value::Object(settings));
                        }
                    }
                    other => {
                        item.insert("settings".to_string(), other);
                    }
                }
                Value::Object(item)
            })
            .collect();
        obj.insert("variants".to_string(), Value::Array(items));
    }
}

/// Policy lookup over merged config: top-level `policies` wins over deprecated
/// `experimental.policies`; within the combined list the last matching statement wins.
fn policy_decision(value: &Value, action: &str, resource: &str) -> Option<&'static str> {
    let mut statements: Vec<&Value> = Vec::new();
    if let Some(list) = value
        .pointer("/experimental/policies")
        .and_then(Value::as_array)
    {
        statements.extend(list.iter());
    }
    if let Some(list) = value.get("policies").and_then(Value::as_array) {
        statements.extend(list.iter());
    }
    let mut decision: Option<&'static str> = None;
    for statement in statements {
        if statement.get("action").and_then(Value::as_str) != Some(action) {
            continue;
        }
        let Some(pattern) = statement.get("resource").and_then(Value::as_str) else {
            continue;
        };
        if !policy_wildcard_match(resource, pattern) {
            continue;
        }
        match statement.get("effect").and_then(Value::as_str) {
            Some("deny") => decision = Some("deny"),
            Some("allow") => decision = Some("allow"),
            _ => {}
        }
    }
    decision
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

#[cfg(test)]
fn load_merged(directory: &Path, sources: &[PathBuf]) -> Value {
    let mut merged = Value::Object(Map::new());
    for path in sources {
        if let Some(info) = load_config_file(path, directory) {
            deep_merge(&mut merged, &info);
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
pub(crate) fn global_config_dir() -> PathBuf {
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

/// Minimal wildcard matcher (`*`, `?`) matching the managed-policy resource semantics.
fn policy_wildcard_match(input: &str, pattern: &str) -> bool {
    let input: Vec<char> = input.replace('\\', "/").chars().collect();
    let pattern: Vec<char> = pattern.replace('\\', "/").chars().collect();
    let (mut i, mut p) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut matched = 0usize;
    while i < input.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == input[i]) {
            i += 1;
            p += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            matched = i;
            p += 1;
        } else if let Some(star_at) = star {
            p = star_at + 1;
            matched += 1;
            i = matched;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

// ---------------------------------------------------------------------------------------------------------------
// Config.Patch validation and comment-preserving JSONC editing

fn validate_patch(patch: &Value) -> Result<(), String> {
    let Some(obj) = patch.as_object() else {
        return Err("Config patch must be an object".to_string());
    };
    for key in obj.keys() {
        if !matches!(key.as_str(), "shell" | "agents" | "experimental") {
            return Err(format!("Unsupported config patch field: {key}"));
        }
    }
    if let Some(shell) = obj.get("shell") {
        if !(shell.is_null() || shell.is_string()) {
            return Err("shell must be a string or null".to_string());
        }
    }
    if let Some(agents) = obj.get("agents") {
        let Some(agents) = agents.as_object() else {
            return Err("agents must be an object".to_string());
        };
        for (id, agent) in agents {
            if id.is_empty() {
                return Err("agent id must not be empty".to_string());
            }
            let Some(agent) = agent.as_object() else {
                return Err(format!("agents.{id} must be an object"));
            };
            for key in agent.keys() {
                if key != "model" {
                    return Err(format!("Unsupported agent patch field: agents.{id}.{key}"));
                }
            }
            if let Some(model) = agent.get("model") {
                if !(model.is_null() || model.is_string()) {
                    return Err(format!("agents.{id}.model must be a string or null"));
                }
                if let Some(text) = model.as_str() {
                    let (provider, rest) = text
                        .split_once('/')
                        .ok_or_else(|| format!("Invalid model reference: {text}"))?;
                    if provider.is_empty() || rest.is_empty() || provider.contains('#') {
                        return Err(format!("Invalid model reference: {text}"));
                    }
                }
            }
        }
    }
    if let Some(experimental) = obj.get("experimental") {
        let Some(experimental) = experimental.as_object() else {
            return Err("experimental must be an object".to_string());
        };
        for key in experimental.keys() {
            if key != "mcp_apps" {
                return Err(format!(
                    "Unsupported experimental config patch field: {key}"
                ));
            }
        }
        if let Some(value) = experimental.get("mcp_apps") {
            if !(value.is_null() || value.is_boolean()) {
                return Err("experimental.mcp_apps must be a boolean or null".to_string());
            }
        }
    }
    Ok(())
}

fn pick_global_update_path(global_dir: &Path) -> PathBuf {
    let json = global_dir.join("opencode.json");
    let jsonc = global_dir.join("opencode.jsonc");
    if jsonc.is_file() {
        jsonc
    } else if json.is_file() {
        json
    } else {
        jsonc
    }
}

fn write_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let temp = path.with_file_name(format!(
        ".{}.tmp-{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("config"),
        crate::util::random_token(12)
    ));
    {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600));
    }
    match std::fs::rename(&temp, path) {
        Ok(()) => {}
        Err(first) => {
            // Windows can refuse replacing a file that exists; retry after removing it.
            let _ = std::fs::remove_file(path);
            std::fs::rename(&temp, path).map_err(|_| first)?;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn apply_config_patch(text: &str, patch: &Value) -> Result<String, String> {
    let mut current = text.to_string();
    if let Some(shell) = patch.get("shell") {
        current = edit_jsonc(
            &current,
            &["shell".to_string()],
            if shell.is_null() { None } else { Some(shell) },
        )?;
    }
    if let Some(agents) = patch.get("agents").and_then(Value::as_object) {
        for (id, agent) in agents {
            let Some(model) = agent.get("model") else {
                continue;
            };
            current = apply_agent_model_patch(&current, id, model)?;
        }
    }
    if let Some(experimental) = patch.get("experimental").and_then(Value::as_object) {
        if let Some(value) = experimental.get("mcp_apps") {
            current = edit_jsonc(
                &current,
                &["experimental".to_string(), "mcp_apps".to_string()],
                if value.is_null() { None } else { Some(value) },
            )?;
        }
    }
    if strip_jsonc(&current).trim().is_empty() {
        current = "{}\n".to_string();
    }
    serde_json::from_str::<Value>(&strip_jsonc(&current))
        .map_err(|err| format!("Patched config is not valid JSON: {err}"))?;
    Ok(current)
}

fn apply_agent_model_patch(text: &str, id: &str, model: &Value) -> Result<String, String> {
    let root = parse_jsonc_tree(text)?;
    let parsed = serde_json::from_str::<Value>(&strip_jsonc(text)).unwrap_or(Value::Null);
    let has_agents = parsed
        .get("agents")
        .and_then(Value::as_object)
        .is_some_and(|agents| agents.contains_key(id));
    let has_mode = parsed
        .get("mode")
        .and_then(Value::as_object)
        .is_some_and(|agents| agents.contains_key(id));
    let has_legacy_agent = parsed
        .get("agent")
        .and_then(Value::as_object)
        .is_some_and(|agents| agents.contains_key(id));
    let _ = root;
    let target_root = if has_agents || (!has_mode && !has_legacy_agent) {
        "agents"
    } else if has_mode {
        "mode"
    } else {
        "agent"
    };
    let Some(text_value) = model.as_str() else {
        // Null clears the model and prunes an emptied native agent entry.
        let mut updated = edit_jsonc(
            text,
            &[target_root.to_string(), id.to_string(), "model".to_string()],
            None,
        )?;
        if target_root == "agents" {
            updated = prune_empty_config_object(&updated, &["agents", id])?;
            updated = prune_empty_config_object(&updated, &["agents"])?;
        }
        return Ok(updated);
    };
    let (base, variant) = match text_value.split_once('#') {
        Some((base, variant)) => (base, (!variant.is_empty()).then_some(variant)),
        None => (text_value, None),
    };
    let mut updated = edit_jsonc(
        text,
        &[target_root.to_string(), id.to_string(), "model".to_string()],
        Some(&Value::String(base.to_string())),
    )?;
    let has_variant = parsed
        .get(target_root)
        .and_then(|root| root.get(id))
        .and_then(Value::as_object)
        .is_some_and(|entry| entry.contains_key("variant"));
    if let Some(variant) = variant {
        updated = edit_jsonc(
            &updated,
            &[
                target_root.to_string(),
                id.to_string(),
                "variant".to_string(),
            ],
            Some(&Value::String(variant.to_string())),
        )?;
    } else if has_variant {
        updated = edit_jsonc(
            &updated,
            &[
                target_root.to_string(),
                id.to_string(),
                "variant".to_string(),
            ],
            None,
        )?;
    }
    Ok(updated)
}

fn prune_empty_config_object(text: &str, path: &[&str]) -> Result<String, String> {
    let parsed: Value = serde_json::from_str(&strip_jsonc(text))
        .map_err(|err| format!("Patched config is not valid JSON: {err}"))?;
    let mut current = &parsed;
    for segment in path {
        let Some(next) = current.get(*segment) else {
            return Ok(text.to_string());
        };
        current = next;
    }
    let empty = current.as_object().is_some_and(|map| map.is_empty());
    if !empty {
        return Ok(text.to_string());
    }
    let path: Vec<String> = path.iter().map(|item| item.to_string()).collect();
    edit_jsonc(text, &path, None)
}

// A tiny JSONC tree used only to locate value spans without disturbing comments or formatting.
#[derive(Debug, Clone)]
struct JsoncNode {
    start: usize,
    end: usize,
    kind: JsoncKind,
}

#[derive(Debug, Clone)]
enum JsoncKind {
    Object(Vec<JsoncProp>),
    Array,
    Scalar,
}

#[derive(Debug, Clone)]
struct JsoncProp {
    key: String,
    key_start: usize,
    value: JsoncNode,
    comma: Option<usize>,
}

struct JsoncParser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsoncParser<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            bytes: text.as_bytes(),
            pos: 0,
        }
    }

    fn skip_trivia(&mut self) {
        let len = self.bytes.len();
        while self.pos < len {
            let b = self.bytes[self.pos];
            if b.is_ascii_whitespace() {
                self.pos += 1;
                continue;
            }
            if b == b'/' && self.pos + 1 < len && self.bytes[self.pos + 1] == b'/' {
                self.pos += 2;
                while self.pos < len && self.bytes[self.pos] != b'\n' {
                    self.pos += 1;
                }
                continue;
            }
            if b == b'/' && self.pos + 1 < len && self.bytes[self.pos + 1] == b'*' {
                self.pos += 2;
                while self.pos + 1 < len
                    && !(self.bytes[self.pos] == b'*' && self.bytes[self.pos + 1] == b'/')
                {
                    self.pos += 1;
                }
                self.pos = (self.pos + 2).min(len);
                continue;
            }
            break;
        }
    }

    fn parse_value(&mut self) -> Result<JsoncNode, String> {
        self.skip_trivia();
        let start = self.pos;
        let Some(&b) = self.bytes.get(self.pos) else {
            return Err("Unexpected end of JSONC document".to_string());
        };
        match b {
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b'"' => {
                self.skip_string()?;
                Ok(JsoncNode {
                    start,
                    end: self.pos,
                    kind: JsoncKind::Scalar,
                })
            }
            _ => {
                while self.pos < self.bytes.len() {
                    let byte = self.bytes[self.pos];
                    if byte.is_ascii_whitespace()
                        || matches!(byte, b',' | b'}' | b']')
                        || (byte == b'/' && self.pos + 1 < self.bytes.len())
                    {
                        break;
                    }
                    self.pos += 1;
                }
                if self.pos == start {
                    return Err("Unexpected token in JSONC document".to_string());
                }
                Ok(JsoncNode {
                    start,
                    end: self.pos,
                    kind: JsoncKind::Scalar,
                })
            }
        }
    }

    fn parse_object(&mut self) -> Result<JsoncNode, String> {
        let start = self.pos;
        self.pos += 1;
        let mut props = Vec::new();
        loop {
            self.skip_trivia();
            let Some(&b) = self.bytes.get(self.pos) else {
                return Err("Unterminated object in JSONC document".to_string());
            };
            if b == b'}' {
                self.pos += 1;
                return Ok(JsoncNode {
                    start,
                    end: self.pos,
                    kind: JsoncKind::Object(props),
                });
            }
            if b == b',' {
                self.pos += 1;
                continue;
            }
            if b != b'"' {
                return Err("Expected property name in JSONC object".to_string());
            }
            let key_start = self.pos;
            self.skip_string()?;
            let key_slice = &self.text[key_start..self.pos];
            let key: String = serde_json::from_str(key_slice)
                .map_err(|_| "Invalid string in JSONC document".to_string())?;
            self.skip_trivia();
            if self.bytes.get(self.pos) != Some(&b':') {
                return Err("Expected ':' in JSONC object".to_string());
            }
            self.pos += 1;
            let value = self.parse_value()?;
            self.skip_trivia();
            let mut comma = None;
            if self.bytes.get(self.pos) == Some(&b',') {
                comma = Some(self.pos);
                self.pos += 1;
            }
            props.push(JsoncProp {
                key,
                key_start,
                value,
                comma,
            });
        }
    }

    fn parse_array(&mut self) -> Result<JsoncNode, String> {
        let start = self.pos;
        self.pos += 1;
        loop {
            self.skip_trivia();
            let Some(&b) = self.bytes.get(self.pos) else {
                return Err("Unterminated array in JSONC document".to_string());
            };
            if b == b']' {
                self.pos += 1;
                return Ok(JsoncNode {
                    start,
                    end: self.pos,
                    kind: JsoncKind::Array,
                });
            }
            if b == b',' {
                self.pos += 1;
                continue;
            }
            self.parse_value()?;
            self.skip_trivia();
            if self.bytes.get(self.pos) == Some(&b',') {
                self.pos += 1;
            }
        }
    }

    fn skip_string(&mut self) -> Result<(), String> {
        self.pos += 1;
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'\\' => self.pos += 2,
                b'"' => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => self.pos += 1,
            }
        }
        Err("Unterminated string in JSONC document".to_string())
    }
}

fn parse_jsonc_tree(text: &str) -> Result<JsoncNode, String> {
    let mut parser = JsoncParser::new(text);
    parser.parse_value()
}

fn find_path<'a>(node: &'a JsoncNode, path: &[String]) -> Option<&'a JsoncNode> {
    if path.is_empty() {
        return Some(node);
    }
    let JsoncKind::Object(props) = &node.kind else {
        return None;
    };
    let prop = props.iter().find(|prop| prop.key == path[0])?;
    find_path(&prop.value, &path[1..])
}

fn find_prop<'a>(node: &'a JsoncNode, key: &str) -> Option<&'a JsoncProp> {
    let JsoncKind::Object(props) = &node.kind else {
        return None;
    };
    props.iter().find(|prop| prop.key == key)
}

fn apply_edits(text: &str, mut edits: Vec<(usize, usize, String)>) -> String {
    edits.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    let mut out = text.to_string();
    let mut last_start = usize::MAX;
    for (start, end, replacement) in edits {
        if end > out.len() || start > end {
            continue;
        }
        if end > last_start {
            continue;
        }
        out.replace_range(start..end, &replacement);
        last_start = start;
    }
    out
}

fn edit_jsonc(text: &str, path: &[String], value: Option<&Value>) -> Result<String, String> {
    let root = parse_jsonc_tree(text)?;
    match value {
        Some(value) => set_jsonc_path(text, &root, path, value),
        None => remove_jsonc_path(text, &root, path),
    }
}

fn set_jsonc_path(
    text: &str,
    root: &JsoncNode,
    path: &[String],
    value: &Value,
) -> Result<String, String> {
    if path.is_empty() {
        return Ok(text[..root.start].to_string() + &value_json(value) + &text[root.end..]);
    }
    if let Some(node) = find_path(root, path) {
        let replacement = value_json(value);
        return Ok(text[..node.start].to_string() + &replacement + &text[node.end..]);
    }
    // Find deepest existing object along the path.
    let mut current = root;
    let mut consumed = 0usize;
    while consumed < path.len() {
        let Some(prop) = find_prop(current, &path[consumed]) else {
            break;
        };
        if !matches!(prop.value.kind, JsoncKind::Object(_)) {
            if consumed == path.len() - 1 {
                let replacement = value_json(value);
                return Ok(text[..prop.value.start].to_string()
                    + &replacement
                    + &text[prop.value.end..]);
            }
            // Replace the non-object intermediate with a newly built nested object.
            let nested = nest_value(&path[consumed + 1..], value);
            let replacement = value_json(&nested);
            return Ok(text[..prop.value.start].to_string()
                + &replacement
                + &text[prop.value.end..]);
        }
        current = &prop.value;
        consumed += 1;
    }
    let JsoncKind::Object(props) = &current.kind else {
        return Err("Cannot edit a non-object config path".to_string());
    };
    let closing = current.end - 1;
    let rest = nest_value(&path[consumed + 1..], value);
    let key = &path[consumed];
    let inserting_multiple = path.len() - consumed > 1;
    let serialized = if inserting_multiple {
        value_json(&rest)
    } else {
        value_json(value)
    };
    let indent = member_indent(text, current, props);
    let closing_indent = line_indent(text, closing);
    let mut edits = Vec::new();
    let mut prefix = String::new();
    if let Some(last) = props.last() {
        if last.comma.is_none() {
            if last.value.end == closing {
                prefix.push(',');
            } else {
                edits.push((last.value.end, last.value.end, ",".to_string()));
            }
        }
    }
    let insertion = format!(
        "{prefix}\n{indent}{}: {serialized}\n{closing_indent}",
        json_string(key)
    );
    edits.push((closing, closing, insertion));
    Ok(apply_edits(text, edits))
}

fn remove_jsonc_path(text: &str, root: &JsoncNode, path: &[String]) -> Result<String, String> {
    if path.is_empty() {
        return Ok(text.to_string());
    }
    let Some(parent) = find_path(root, &path[..path.len() - 1]) else {
        return Ok(text.to_string());
    };
    let JsoncKind::Object(props) = &parent.kind else {
        return Ok(text.to_string());
    };
    let Some(index) = props
        .iter()
        .position(|prop| prop.key == path[path.len() - 1])
    else {
        return Ok(text.to_string());
    };
    let prop = &props[index];
    let mut edits = Vec::new();
    if let Some(comma) = prop.comma {
        edits.push((prop.key_start, comma + 1, String::new()));
    } else {
        if index > 0 {
            if let Some(comma) = props[index - 1].comma {
                edits.push((comma, comma + 1, String::new()));
            }
        }
        edits.push((prop.key_start, prop.value.end, String::new()));
    }
    Ok(apply_edits(text, edits))
}

fn nest_value(remaining: &[String], value: &Value) -> Value {
    let mut current = value.clone();
    for segment in remaining.iter().rev() {
        let mut map = Map::new();
        map.insert(segment.clone(), current);
        current = Value::Object(map);
    }
    current
}

fn value_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_string())
}

fn json_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

fn line_indent(text: &str, offset: usize) -> String {
    let line_start = text[..offset]
        .rfind('\n')
        .map(|index| index + 1)
        .unwrap_or(0);
    text[line_start..offset]
        .chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .collect()
}

fn member_indent(text: &str, object: &JsoncNode, props: &[JsoncProp]) -> String {
    if let Some(first) = props.first() {
        let indent = line_indent(text, first.key_start);
        if !indent.is_empty() {
            return indent;
        }
    }
    format!("{}  ", line_indent(text, object.end - 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn service_with_value(directory: &Path, value: Value) -> ConfigService {
        ConfigService {
            inner: Arc::new(RwLock::new(State {
                directory: directory.to_path_buf(),
                global_dir: directory.to_path_buf(),
                value,
                entries: Vec::new(),
                fingerprint: Fingerprint {
                    files: Vec::new(),
                    dirs: Vec::new(),
                    explicit: None,
                    inline: None,
                },
            })),
            revision: Arc::new(AtomicU64::new(1)),
        }
    }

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
        let service = service_with_value(dir.path(), value);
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
        let service = service_with_value(dir.path(), value);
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

    #[test]
    fn remote_access_denied_reads_policies_and_last_match_wins() {
        let dir = tempfile::tempdir().unwrap();
        let service = service_with_value(
            dir.path(),
            json!({
                "experimental": {
                    "policies": [
                        { "action": "experimental.server.pair", "resource": "*", "effect": "deny" }
                    ]
                }
            }),
        );
        assert_eq!(
            service.remote_access_denied().as_deref(),
            Some("Blocked by configuration policy: remote access is turned off")
        );
        let allow = service_with_value(
            dir.path(),
            json!({
                "experimental": {
                    "policies": [
                        { "action": "experimental.server.pair", "resource": "*", "effect": "deny" }
                    ]
                },
                "policies": [
                    { "action": "experimental.server.pair", "resource": "*", "effect": "allow" }
                ]
            }),
        );
        assert_eq!(allow.remote_access_denied(), None);
    }

    #[test]
    fn canonical_providers_and_legacy_provider_merge_preserving_order() {
        let dir = tempfile::tempdir().unwrap();
        let global = tempfile::tempdir().unwrap();
        std::fs::write(
            global.path().join("opencode.json"),
            r#"{
                "providers": {
                    "one": { "name": "One", "settings": { "baseURL": "http://one" } }
                }
            }"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("opencode.json"),
            r#"{
                "provider": {
                    "two": { "name": "Two", "options": { "baseURL": "http://two", "apiKey": "k2" } }
                },
                "providers": {
                    "one": { "name": "One Project", "settings": { "baseURL": "http://one-proj" } }
                }
            }"#,
        )
        .unwrap();
        let config = ConfigService::load_with_global(dir.path(), global.path()).unwrap();
        let providers = config.providers();
        let ids: Vec<&String> = providers.keys().collect();
        assert!(ids.contains(&&"one".to_string()));
        assert!(ids.contains(&&"two".to_string()));
        let one = config.provider_config("one").unwrap();
        assert_eq!(one["name"], "One Project");
        assert_eq!(one["settings"]["baseURL"], "http://one-proj");
        let two = config.provider_config("two").unwrap();
        assert_eq!(two["name"], "Two");
        assert_eq!(two["settings"]["baseURL"], "http://two");
        assert_eq!(two["settings"]["apiKey"], "k2");
    }

    #[test]
    fn config_entries_normalize_legacy_model_variants_and_cost() {
        let dir = tempfile::tempdir().unwrap();
        let global = tempfile::tempdir().unwrap();
        std::fs::write(
            global.path().join("opencode.json"),
            r#"{
                "provider": {
                    "shub": {
                        "settings": { "baseURL": "http://shub" },
                        "models": {
                            "deepseek": {
                                "reasoning": true,
                                "variants": {
                                    "low": { "reasoningEffort": "low" },
                                    "high": { "reasoningEffort": "high" }
                                },
                                "cost": { "input": 0.1, "output": 0.2, "cache_read": 0.01 }
                            }
                        }
                    }
                }
            }"#,
        )
        .unwrap();
        let service = ConfigService::load_with_global(dir.path(), global.path()).unwrap();
        let entries = service.entries();
        let document = entries
            .iter()
            .find(|entry| entry["type"] == "document")
            .expect("config document entry");
        let model = &document["info"]["providers"]["shub"]["models"]["deepseek"];
        let variants = model["variants"].as_array().expect("canonical variants array");
        assert_eq!(variants.len(), 2);
        assert_eq!(variants[0]["id"], "low");
        assert_eq!(variants[0]["settings"]["reasoningEffort"], "low");
        assert_eq!(variants[1]["id"], "high");
        let cost = model["cost"].as_array().expect("canonical cost array");
        assert_eq!(cost[0]["input"], 0.1);
        assert_eq!(cost[0]["cache"]["read"], 0.01);
        // Provider resolution accepts the canonical array shape too.
        let providers = crate::providers::Providers::new(service.clone());
        let model_info = providers
            .list_models()
            .into_iter()
            .find(|model| model["providerID"] == "shub" && model["id"] == "deepseek")
            .expect("model listed");
        let ids: Vec<_> = model_info["variants"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|variant| variant["id"].as_str())
            .collect();
        assert_eq!(ids, vec!["low", "high"]);
    }

    #[test]
    fn config_entries_include_documents_and_directories_in_priority_order() {
        let dir = tempfile::tempdir().unwrap();
        let global = tempfile::tempdir().unwrap();
        std::fs::write(
            global.path().join("opencode.json"),
            r#"{"providers":{"one":{"name":"One"}}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join(".opencode")).unwrap();
        std::fs::write(
            dir.path().join("opencode.jsonc"),
            r#"{"provider":{"two":{"name":"Two"}}}"#,
        )
        .unwrap();
        let config = ConfigService::load_with_global(dir.path(), global.path()).unwrap();
        let entries = config.entries();
        let documents: Vec<&Value> = entries
            .iter()
            .filter(|entry| entry["type"] == "document")
            .collect();
        assert!(documents.len() >= 2);
        assert_eq!(
            documents[0]["path"],
            absolute_clean(&global.path().join("opencode.json"))
                .to_string_lossy()
                .as_ref()
        );
        let project_doc = documents
            .iter()
            .find(|doc| {
                doc["path"]
                    .as_str()
                    .is_some_and(|path| path.ends_with("opencode.jsonc"))
                    && doc["info"]["providers"]["two"]["name"] == "Two"
            })
            .expect("project document carries canonical providers");
        assert_eq!(project_doc["info"]["providers"]["two"]["name"], "Two");
        assert!(entries.iter().any(|entry| entry["type"] == "directory"));
    }

    #[test]
    fn config_patch_preserves_jsonc_comments_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let global = tempfile::tempdir().unwrap();
        let file = global.path().join("opencode.jsonc");
        std::fs::write(
            &file,
            r#"{
  // keep this comment
  "$schema": "https://opencode.ai/config.json",
  "providers": {
    "one": { "name": "One" } // inline comment
  }
}
"#,
        )
        .unwrap();
        let config = ConfigService::load_with_global(dir.path(), global.path()).unwrap();
        let patch = json!({
            "shell": "/bin/zsh",
            "agents": { "build": { "model": "openai/gpt-4.1-mini" } },
            "experimental": { "mcp_apps": true }
        });
        validate_patch(&patch).unwrap();
        config.update_global(&patch).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("// keep this comment"), "{text}");
        assert!(text.contains("// inline comment"), "{text}");
        let parsed: Value = serde_json::from_str(&strip_jsonc(&text)).unwrap();
        assert_eq!(parsed["shell"], "/bin/zsh");
        assert_eq!(parsed["agents"]["build"]["model"], "openai/gpt-4.1-mini");
        assert_eq!(parsed["experimental"]["mcp_apps"], true);
        assert_eq!(parsed["providers"]["one"]["name"], "One");
        assert_eq!(config.get("shell"), Some(json!("/bin/zsh")));
        assert_eq!(
            config
                .agents_config()
                .get("build")
                .and_then(|a| a.get("model")),
            Some(&json!("openai/gpt-4.1-mini"))
        );

        // Clearing fields removes them while keeping comments.
        config
            .update_global(&json!({
                "shell": null,
                "agents": { "build": { "model": null } },
                "experimental": { "mcp_apps": null }
            }))
            .unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("// keep this comment"), "{text}");
        let parsed: Value = serde_json::from_str(&strip_jsonc(&text)).unwrap();
        assert!(parsed.get("shell").is_none());
        assert!(
            parsed
                .get("experimental")
                .and_then(|value| value.get("mcp_apps"))
                .is_none()
        );
        assert!(parsed.get("agents").is_none());
        assert_eq!(config.get("shell"), None);
    }

    #[test]
    fn config_patch_validation_rejects_bad_shapes() {
        assert!(validate_patch(&json!({"shell": 5})).is_err());
        assert!(validate_patch(&json!({"agents": {"build": {"model": "nope"}}})).is_err());
        assert!(validate_patch(&json!({"unknown": true})).is_err());
        assert!(
            validate_patch(&json!({
                "shell": null,
                "agents": {"build": {"model": null}},
                "experimental": {"mcp_apps": false}
            }))
            .is_ok()
        );
    }

    #[test]
    fn reload_if_changed_detects_file_edits() {
        let dir = tempfile::tempdir().unwrap();
        let global = tempfile::tempdir().unwrap();
        let file = dir.path().join("opencode.json");
        std::fs::write(&file, r#"{"shell":"a"}"#).unwrap();
        let config = ConfigService::load_with_global(dir.path(), global.path()).unwrap();
        assert_eq!(config.get("shell"), Some(json!("a")));
        assert!(!config.reload_if_changed());
        std::fs::write(&file, r#"{"shell":"b","extra":1}"#).unwrap();
        assert!(config.reload_if_changed());
        assert_eq!(config.get("shell"), Some(json!("b")));
        // Same-size rewrite should still be observed because mtime advances.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&file, r#"{"shell":"c","extra":1}"#).unwrap();
        assert!(config.reload_if_changed());
        assert_eq!(config.get("shell"), Some(json!("c")));
    }
}
