//! Native equivalent of the plugin-owned configuration source selection (`config.ts`): a non-empty inline
//! `options` object on the `cli.json` plugin entry selects inline configuration exclusively; otherwise the
//! preferred `~/.config/opencode/opencode-tui-usage.json` and the fallback `opencode-tui-usage.config.json`
//! (config directory, or beside the configured plugin package directory) are read in order.

use std::path::{Path, PathBuf};

use opencode_local::cli_config::{CliConfig, Plugin};
use opencode_local::paths::Paths;
use serde_json::{Map, Value};

pub const PACKAGE: &str = "opencode-tui-usage";
pub const PLUGIN_ID: &str = "nomaed.opencode-tui-usage.tui";

#[derive(Debug, Clone)]
pub struct ConfigPaths {
    pub preferred: PathBuf,
    pub fallback: Vec<PathBuf>,
}

/// The config files for the current process environment. `OPENCODE_CONFIG_DIR` / XDG config determine the
/// preferred directory, matching the TS plugin's `homedir()/.config/opencode` on the default layout.
pub fn config_paths() -> Option<ConfigPaths> {
    let paths = Paths::from_env().ok()?;
    Some(config_paths_in(&paths))
}

pub fn config_paths_in(paths: &Paths) -> ConfigPaths {
    let preferred = paths.config.join(format!("{PACKAGE}.json"));
    let mut fallback = vec![paths.config.join(format!("{PACKAGE}.config.json"))];
    // The installed plugin's own fallback file, when `cli.json` names a local package directory.
    if let Ok(info) = CliConfig::new(paths).get() {
        if let Some(entry) = info.plugins.iter().flatten().find(|plugin| matches_target(plugin)) {
            if let Plugin::Package { package, .. } = entry {
                let root = PathBuf::from(package);
                if root.is_absolute() || root.components().count() > 1 {
                    fallback.push(root.join(format!("{PACKAGE}.config.json")));
                }
            }
        }
    }
    ConfigPaths { preferred, fallback }
}

fn matches_target(plugin: &Plugin) -> bool {
    let target = match plugin {
        Plugin::Name(name) => name.as_str(),
        Plugin::Package { package, .. } => package.as_str(),
    };
    target == PLUGIN_ID || target == PACKAGE || target.ends_with(PACKAGE) || target.ends_with(PLUGIN_ID)
}

/// A non-empty plain inline `options` object from the `plugins` entry, if present. The TS plugin treats an
/// object with any key (including unknown keys) as selecting inline configuration, and empty/non-object values
/// as selecting the external files.
pub fn inline_options(options: Option<&Value>) -> Option<Value> {
    let value = options.filter(|value| value.as_object().is_some_and(|map| !map.is_empty()))?;
    Some(value.clone())
}

/// Inline options from `cli.json` (or `OPENCODE_CLI_CONFIG_CONTENT`), when the configured entry has a non-empty
/// plain `options` object. The value is the options object itself (not wrapped in `package`).
pub fn cli_inline_options(paths: &Paths) -> Option<Value> {
    let info = CliConfig::new(paths).get().ok()?;
    for plugin in info.plugins.iter().flatten() {
        if let Plugin::Package { package, options } = plugin {
            if matches_target(&Plugin::Package { package: package.clone(), options: None }) {
                let map = options.as_ref()?;
                if map.is_empty() {
                    return None;
                }
                return Some(Value::Object(map.clone()));
            }
        }
    }
    None
}

/// What one config source read produced: normalized later by `model::parse_plugin_config` or
/// `model::resolve_inline_plugin_config`.
#[derive(Debug, Clone)]
pub enum ConfigSource {
    Inline(Value),
    File { path: PathBuf, text: String },
}

#[derive(Debug, Clone, Default)]
pub struct LoadResult {
    pub source: Option<ConfigSource>,
    /// A startup error to report (parse/read error of the sources tried). When `source` is `None` the built-in
    /// defaults are used.
    pub error: Option<String>,
    /// The config paths selected, kept so a reload can watch them.
    pub paths: Option<ConfigPaths>,
}

/// Startup selection: inline options, else the first valid external file. Mirrors `readEffective("startup")`:
/// a preferred file exists but is invalid and a fallback is valid returns the fallback config and keeps the
/// preferred error for the toast.
pub fn load_startup(options: Option<&Value>, paths: Option<ConfigPaths>) -> LoadResult {
    let inline = inline_options(options).or_else(|| {
        let paths = Paths::from_env().ok()?;
        cli_inline_options(&paths)
    });
    if let Some(inline) = inline {
        return LoadResult { source: Some(ConfigSource::Inline(inline)), error: None, paths: None };
    }
    let Some(paths) = paths else {
        return LoadResult::default();
    };
    load_external(&paths)
}

/// Reload of the external config files only: never re-reads `cli.json` or acquires its lock, since the entry
/// was already resolved at startup.
pub fn load_external(paths: &ConfigPaths) -> LoadResult {
    let mut preferred_error = None;
    if paths.preferred.exists() {
        match std::fs::read_to_string(&paths.preferred) {
            Ok(text) => {
                return LoadResult {
                    source: Some(ConfigSource::File { path: paths.preferred.clone(), text }),
                    error: None,
                    paths: Some(paths.clone()),
                };
            }
            Err(error) => {
                preferred_error = Some(format!("Could not read plugin configuration: {error}"));
            }
        }
    }
    for fallback in &paths.fallback {
        if !fallback.exists() {
            continue;
        }
        match std::fs::read_to_string(fallback) {
            Ok(text) => {
                return LoadResult {
                    source: Some(ConfigSource::File { path: fallback.clone(), text }),
                    error: preferred_error,
                    paths: Some(paths.clone()),
                };
            }
            Err(error) => {
                preferred_error.get_or_insert(format!("Could not read plugin configuration: {error}"));
            }
        }
    }
    LoadResult { source: None, error: preferred_error, paths: Some(paths.clone()) }
}

/// The raw startup text for a source, for callers that normalize with a parser.
pub fn source_text(source: &ConfigSource) -> Option<&str> {
    match source {
        ConfigSource::File { text, .. } => Some(text),
        ConfigSource::Inline(_) => None,
    }
}

/// Whether two path sets are the same (for reload checks).
pub fn same_paths(a: &ConfigPaths, b: &ConfigPaths) -> bool {
    a.preferred == b.preferred && a.fallback == b.fallback
}

/// A cheap modification stamp for all candidate files: preferred and every fallback.
pub fn stamp(paths: &ConfigPaths) -> String {
    let mut out = String::new();
    let mut add = |path: &Path| {
        out.push_str(path.to_string_lossy().as_ref());
        out.push('|');
        match std::fs::metadata(path) {
            Ok(meta) => {
                out.push_str(&format!(
                    "{}:{}:{}",
                    meta.len(),
                    meta.modified()
                        .ok()
                        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(0),
                    meta.created()
                        .ok()
                        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(0)
                ));
            }
            Err(_) => out.push_str("missing"),
        }
        out.push(';');
    };
    add(&paths.preferred);
    for fallback in &paths.fallback {
        add(fallback);
    }
    out
}

/// Ensures the options object is present as a `serde_json::Value` reference helper for tests/callers.
pub fn options_value(map: &Map<String, Value>) -> Value {
    Value::Object(map.clone())
}
