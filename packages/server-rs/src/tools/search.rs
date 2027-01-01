//! `grep` and `glob` built-in tools.
//!
//! Both tools walk the filesystem honouring `.gitignore` and friends through `ignore::WalkBuilder`.
//! Blocking filesystem work runs inside `tokio::task::spawn_blocking` so tool futures stay `Send`
//! and never stall the async runtime.

use std::path::Path;
use std::time::Duration;

use globset::GlobBuilder;
use ignore::WalkBuilder;
use regex::RegexBuilder;
use serde_json::{Value, json};

use crate::tools::{
    MAX_OUTPUT_BYTES, Tool, ToolContext, ToolError, ToolFuture, ToolMap, ToolOutput, resolve_path,
    truncate_utf8,
};

const GREP_MAX_MATCHES: usize = 200;
const GLOB_MAX_ENTRIES: usize = 500;
const BINARY_SNIFF_BYTES: usize = 8192;
const MAX_DISPLAY_LINE_BYTES: usize = 4000;
const SEARCH_TIMEOUT_SECS: u64 = 30;

async fn run_blocking_search<F>(f: F) -> Result<ToolOutput, ToolError>
where
    F: FnOnce() -> Result<ToolOutput, ToolError> + Send + 'static,
{
    match tokio::time::timeout(
        Duration::from_secs(SEARCH_TIMEOUT_SECS),
        tokio::task::spawn_blocking(f),
    )
    .await
    {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => Err(ToolError::new(format!("Search task failed: {error}"))),
        Err(_) => Err(ToolError::new(format!(
            "Search timed out after {SEARCH_TIMEOUT_SECS}s"
        ))),
    }
}

pub fn register(map: &mut ToolMap) {
    map.insert("grep".to_string(), std::sync::Arc::new(GrepTool));
    map.insert("glob".to_string(), std::sync::Arc::new(GlobTool));
}

struct GrepTool;

impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }

    fn description(&self) -> &str {
        "Search file contents using regular expressions. Returns matching file paths, line numbers, and line previews. Narrow searches with `path` or `include`."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Regular expression or literal text to match in file contents."
                },
                "path": {
                    "type": "string",
                    "description": "File or directory to search. Defaults to the current working directory."
                },
                "include": {
                    "type": "string",
                    "description": "Glob pattern to filter files (for example, \"*.js\" or \"*.{ts,tsx}\")."
                },
                "context": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Number of surrounding lines to include for each match."
                },
                "literal": {
                    "type": "boolean",
                    "description": "Treat `pattern` as exact text instead of a regular expression (default: false)."
                },
                "caseSensitive": {
                    "type": "boolean",
                    "description": "Use case-sensitive matching (default: true)."
                },
                "hidden": {
                    "type": "boolean",
                    "description": "Include hidden files and directories (default: false)."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Maximum number of matching lines to return (default: 200)."
                }
            },
            "required": ["pattern"]
        })
    }

    fn execute<'a>(&'a self, input: Value, ctx: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            let directory = ctx.directory.clone();
            run_blocking_search(move || run_grep(&directory, &input)).await
        })
    }
}

struct GlobTool;

impl Tool for GlobTool {
    fn name(&self) -> &str {
        "glob"
    }

    fn description(&self) -> &str {
        "Search file paths using a glob pattern (examples: \"**/*.ts\", \"src/**/*.tsx\")."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Glob pattern to match files against."
                },
                "path": {
                    "type": "string",
                    "description": "Directory to search. Defaults to the current working directory."
                },
                "hidden": {
                    "type": "boolean",
                    "description": "Include hidden files and directories (default: false)."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Maximum number of matching entries to return (default: 500)."
                }
            },
            "required": ["pattern"]
        })
    }

    fn execute<'a>(&'a self, input: Value, ctx: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            let directory = ctx.directory.clone();
            run_blocking_search(move || run_glob(&directory, &input)).await
        })
    }
}

fn run_grep(directory: &Path, input: &Value) -> Result<ToolOutput, ToolError> {
    let pattern = input
        .get("pattern")
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::new("Missing required field `pattern`"))?;
    if pattern.is_empty() {
        return Err(ToolError::new("Pattern must not be empty"));
    }

    let literal = input
        .get("literal")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let case_sensitive = input
        .get("caseSensitive")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let source = if literal {
        regex::escape(pattern)
    } else {
        pattern.to_string()
    };
    let regex = RegexBuilder::new(&source)
        .case_insensitive(!case_sensitive)
        .build()
        .map_err(|error| ToolError::new(format!("Invalid regex pattern: {error}")))?;

    let include_raw = input
        .get("include")
        .and_then(Value::as_str)
        .or_else(|| input.get("glob").and_then(Value::as_str))
        .filter(|value| !value.is_empty());
    let include = match include_raw {
        Some(glob) => Some(
            GlobBuilder::new(glob)
                .literal_separator(false)
                .build()
                .map_err(|error| ToolError::new(format!("Invalid glob in include: {error}")))?
                .compile_matcher(),
        ),
        None => None,
    };

    let context = input
        .get("context")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(50) as usize;
    let max_matches = input
        .get("limit")
        .and_then(Value::as_u64)
        .map(|value| value.clamp(1, GREP_MAX_MATCHES as u64) as usize)
        .unwrap_or(GREP_MAX_MATCHES);

    let hidden = input
        .get("hidden")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let path_arg = input.get("path").and_then(Value::as_str).unwrap_or(".");
    let root = resolve_path(directory, path_arg);
    if !root.exists() {
        return Err(ToolError::new(format!("Path not found: {path_arg}")));
    }

    let mut walk = WalkBuilder::new(&root);
    walk.hidden(!hidden)
        .filter_entry(|entry| entry.file_name().to_string_lossy() != ".git");

    let mut content = String::new();
    let mut matches = 0usize;
    let mut truncated = false;

    'walk: for result in walk.build() {
        let Ok(entry) = result else {
            continue;
        };
        let path = entry.path();
        let is_file = entry
            .file_type()
            .map(|kind| kind.is_file())
            .unwrap_or(false);
        if !is_file {
            continue;
        }

        let relative = path.strip_prefix(directory).unwrap_or(path);
        let rel = relative.to_string_lossy().replace('\\', "/");
        if let Some(matcher) = &include {
            let name_matches = path
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| matcher.is_match(name))
                .unwrap_or(false);
            if !matcher.is_match(rel.as_str()) && !name_matches {
                continue;
            }
        }

        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        if bytes.iter().take(BINARY_SNIFF_BYTES).any(|byte| *byte == 0) {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };

        let lines: Vec<&str> = text.lines().collect();
        let mut last_emitted: Option<usize> = None;
        for (index, line) in lines.iter().enumerate() {
            if !regex.is_match(line) {
                continue;
            }
            matches += 1;

            let start = index.saturating_sub(context);
            let end = (index + context).min(lines.len().saturating_sub(1));
            let from = match last_emitted {
                Some(previous) if previous >= start => previous + 1,
                _ => start,
            };
            for current in from..=end {
                let preview = truncate_utf8(lines[current], MAX_DISPLAY_LINE_BYTES);
                let formatted = format!("{rel}:{}: {preview}", current + 1);
                if content.len() + formatted.len() + 1 > MAX_OUTPUT_BYTES {
                    truncated = true;
                    break 'walk;
                }
                content.push_str(&formatted);
                content.push('\n');
                last_emitted = Some(current);
            }

            if matches >= max_matches {
                truncated = true;
                break 'walk;
            }
        }
    }

    if content.ends_with('\n') {
        content.pop();
    }
    if content.is_empty() {
        return Ok(ToolOutput::text("No matches found.")
            .with_metadata(json!({ "matches": 0, "truncated": false })));
    }
    if truncated {
        content.push_str("\n... (results truncated)");
    }
    Ok(ToolOutput::text(content)
        .with_metadata(json!({ "matches": matches, "truncated": truncated })))
}

fn run_glob(directory: &Path, input: &Value) -> Result<ToolOutput, ToolError> {
    let pattern = input
        .get("pattern")
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::new("Missing required field `pattern`"))?;
    if pattern.is_empty() {
        return Err(ToolError::new("Pattern must not be empty"));
    }

    let matcher = GlobBuilder::new(pattern)
        .literal_separator(false)
        .build()
        .map_err(|error| ToolError::new(format!("Invalid glob in pattern: {error}")))?
        .compile_matcher();

    let hidden = input
        .get("hidden")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let max_entries = input
        .get("limit")
        .and_then(Value::as_u64)
        .map(|value| value.clamp(1, GLOB_MAX_ENTRIES as u64) as usize)
        .unwrap_or(GLOB_MAX_ENTRIES);

    let path_arg = input.get("path").and_then(Value::as_str).unwrap_or(".");
    let root = resolve_path(directory, path_arg);
    if !root.exists() {
        return Err(ToolError::new(format!("Path not found: {path_arg}")));
    }
    if !root.is_dir() {
        return Err(ToolError::new(format!(
            "Search path is not a directory: {path_arg}"
        )));
    }

    let mut walk = WalkBuilder::new(&root);
    walk.hidden(!hidden)
        .filter_entry(|entry| entry.file_name().to_string_lossy() != ".git");

    let mut entries: Vec<String> = Vec::new();
    for result in walk.build() {
        let Ok(entry) = result else {
            continue;
        };
        let path = entry.path();
        if path == root {
            continue;
        }
        // Match against both the search-root-relative path and the session-relative path, but
        // always report entries relative to the session directory (as OpenCode does).
        let root_relative = path.strip_prefix(&root).unwrap_or(path);
        let root_rel = root_relative.to_string_lossy().replace('\\', "/");
        let session_relative = path.strip_prefix(directory).unwrap_or(path);
        let rel = session_relative.to_string_lossy().replace('\\', "/");
        if !matcher.is_match(rel.as_str()) && !matcher.is_match(root_rel.as_str()) {
            continue;
        }
        let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        if is_dir {
            entries.push(format!("{rel}/"));
        } else {
            entries.push(rel);
        }
    }
    entries.sort();

    if entries.is_empty() {
        return Ok(ToolOutput::text("No files found")
            .with_metadata(json!({ "count": 0, "truncated": false })));
    }

    let mut content = String::new();
    let mut shown = 0usize;
    let mut truncated = false;
    for entry in &entries {
        if shown >= max_entries {
            truncated = true;
            break;
        }
        let separator = if content.is_empty() { 0 } else { 1 };
        if content.len() + separator + entry.len() > MAX_OUTPUT_BYTES {
            truncated = true;
            break;
        }
        if separator == 1 {
            content.push('\n');
        }
        content.push_str(entry);
        shown += 1;
    }
    if entries.len() > shown {
        truncated = true;
    }
    if truncated {
        content.push_str("\n... (results truncated)");
    }

    Ok(ToolOutput::text(content).with_metadata(json!({ "count": shown, "truncated": truncated })))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;

    use super::register;
    use crate::tools::{ToolContext, ToolMap};

    fn context(directory: &std::path::Path) -> ToolContext {
        ToolContext {
            session_id: "ses_test".to_string(),
            agent: "build".to_string(),
            message_id: "msg_test".to_string(),
            call_id: "call_test".to_string(),
            directory: directory.to_path_buf(),
            environment: Vec::new(),
            snapshot: None,
        }
    }

    fn setup() -> (tempfile::TempDir, ToolMap) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/main.rs"),
            "fn main() {\n    let needle = 1;\n}\n",
        )
        .unwrap();
        fs::write(dir.path().join("src/other.ts"), "const needle = 2;\n").unwrap();
        fs::write(dir.path().join("README.md"), "needle docs\n").unwrap();
        let mut map: ToolMap = ToolMap::new();
        register(&mut map);
        (dir, map)
    }

    #[tokio::test]
    async fn registers_both_tools() {
        let (_dir, map) = setup();
        assert!(map.contains_key("grep"));
        assert!(map.contains_key("glob"));
    }

    #[tokio::test]
    async fn grep_finds_matches_across_files() {
        let (dir, map) = setup();
        let ctx = context(dir.path());
        let grep = map.get("grep").unwrap();
        let output = grep
            .execute(json!({ "pattern": "needle" }), &ctx)
            .await
            .unwrap();
        assert!(output.content.contains("src/main.rs:2:"));
        assert!(output.content.contains("src/other.ts:1:"));
        assert!(output.content.contains("README.md:1:"));
        assert_eq!(output.metadata.unwrap()["matches"].as_u64(), Some(3));
    }

    #[tokio::test]
    async fn grep_include_filters_files() {
        let (dir, map) = setup();
        let ctx = context(dir.path());
        let grep = map.get("grep").unwrap();
        let output = grep
            .execute(json!({ "pattern": "needle", "include": "*.rs" }), &ctx)
            .await
            .unwrap();
        assert!(output.content.contains("src/main.rs:2:"));
        assert!(!output.content.contains("other.ts"));
        assert!(!output.content.contains("README.md"));
    }

    #[tokio::test]
    async fn grep_includes_context_lines() {
        let (dir, map) = setup();
        let ctx = context(dir.path());
        let grep = map.get("grep").unwrap();
        let output = grep
            .execute(
                json!({ "pattern": "needle", "path": "src/main.rs", "context": 1 }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(output.content.contains("src/main.rs:1: fn main() {"));
        assert!(output.content.contains("src/main.rs:2:"));
        assert!(output.content.contains("src/main.rs:3: }"));
    }

    #[tokio::test]
    async fn grep_no_matches() {
        let (dir, map) = setup();
        let ctx = context(dir.path());
        let grep = map.get("grep").unwrap();
        let output = grep
            .execute(json!({ "pattern": "zzz_not_there" }), &ctx)
            .await
            .unwrap();
        assert_eq!(output.content, "No matches found.");
        assert_eq!(output.metadata.unwrap()["matches"].as_u64(), Some(0));
    }

    #[tokio::test]
    async fn grep_invalid_regex_errors() {
        let (dir, map) = setup();
        let ctx = context(dir.path());
        let grep = map.get("grep").unwrap();
        let error = grep
            .execute(json!({ "pattern": "(" }), &ctx)
            .await
            .err()
            .unwrap();
        assert!(error.message.contains("Invalid regex pattern"));
    }

    #[tokio::test]
    async fn grep_skips_binary_files() {
        let (dir, map) = setup();
        fs::write(dir.path().join("binary.bin"), b"needle\x00more\n").unwrap();
        let ctx = context(dir.path());
        let grep = map.get("grep").unwrap();
        let output = grep
            .execute(json!({ "pattern": "needle" }), &ctx)
            .await
            .unwrap();
        assert!(!output.content.contains("binary.bin"));
    }

    #[tokio::test]
    async fn glob_matches_sorted_paths() {
        let (dir, map) = setup();
        let ctx = context(dir.path());
        let glob = map.get("glob").unwrap();
        let output = glob
            .execute(json!({ "pattern": "**/*.rs" }), &ctx)
            .await
            .unwrap();
        assert_eq!(output.content, "src/main.rs");
        assert_eq!(output.metadata.unwrap()["count"].as_u64(), Some(1));
    }

    #[tokio::test]
    async fn glob_no_matches() {
        let (dir, map) = setup();
        let ctx = context(dir.path());
        let glob = map.get("glob").unwrap();
        let output = glob
            .execute(json!({ "pattern": "**/*.py" }), &ctx)
            .await
            .unwrap();
        assert_eq!(output.content, "No files found");
        assert_eq!(output.metadata.unwrap()["count"].as_u64(), Some(0));
    }

    #[tokio::test]
    async fn glob_invalid_pattern_errors() {
        let (dir, map) = setup();
        let ctx = context(dir.path());
        let glob = map.get("glob").unwrap();
        let error = glob
            .execute(json!({ "pattern": "[" }), &ctx)
            .await
            .err()
            .unwrap();
        assert!(error.message.contains("Invalid glob"));
    }

    #[tokio::test]
    async fn glob_respects_hidden_flag() {
        let (dir, map) = setup();
        fs::write(dir.path().join(".hidden.ts"), "x\n").unwrap();
        let ctx = context(dir.path());
        let glob = map.get("glob").unwrap();
        let default = glob
            .execute(json!({ "pattern": "**/*.ts" }), &ctx)
            .await
            .unwrap();
        assert!(!default.content.contains(".hidden.ts"));
        let hidden = glob
            .execute(json!({ "pattern": "**/*.ts", "hidden": true }), &ctx)
            .await
            .unwrap();
        assert!(hidden.content.contains(".hidden.ts"));
    }

    #[tokio::test]
    async fn glob_rejects_file_as_search_path() {
        let (dir, map) = setup();
        let ctx = context(dir.path());
        let glob = map.get("glob").unwrap();
        let error = glob
            .execute(json!({ "pattern": "*.rs", "path": "README.md" }), &ctx)
            .await
            .err()
            .unwrap();
        assert!(error.message.contains("not a directory"));
    }
}
