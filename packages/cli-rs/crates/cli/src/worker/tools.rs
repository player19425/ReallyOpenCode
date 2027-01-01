//! Local tool execution for `opencode worker`: maps server paths under `remoteRoot` to the PC's `localRoot`
//! and runs `read`, `write`, `edit`, `list`, `grep`, `glob` and `bash` locally.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use regex::RegexBuilder;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const DEFAULT_READ_LIMIT: usize = 2000;
const MAX_READ_LIMIT: usize = 2000;
const MAX_LIST_ENTRIES: usize = 200;
const GREP_MAX_MATCHES: usize = 200;
const GLOB_MAX_ENTRIES: usize = 500;
const BINARY_SNIFF_BYTES: usize = 8192;
const MAX_DISPLAY_LINE_BYTES: usize = 4000;
const DEFAULT_TIMEOUT_SECS: u64 = 120;
const MAX_TIMEOUT_SECS: u64 = 600;

#[derive(Debug, Clone)]
pub struct ToolOutput {
    pub content: String,
    pub metadata: Option<Value>,
}

/// Maps a server directory tree onto a local PC directory.
#[derive(Debug, Clone)]
pub struct PathMapper {
    local_root: PathBuf,
    canonical_local_root: PathBuf,
    remote_root: String,
}

impl PathMapper {
    pub fn new(local_root: &Path, remote_root: &str) -> Result<Self, String> {
        let canonical = fs::canonicalize(local_root)
            .map_err(|error| format!("Invalid local root {}: {error}", local_root.display()))?;
        let canonical_local_root = clean_verbatim(canonical);
        if !canonical_local_root.is_dir() {
            return Err(format!("Local root is not a directory: {}", local_root.display()));
        }
        let remote_root = normalize_remote(remote_root);
        if remote_root.is_empty() {
            return Err("Remote root must not be empty".to_string());
        }
        Ok(Self { local_root: clean_verbatim(local_root.to_path_buf()), canonical_local_root, remote_root })
    }

    pub fn local_root(&self) -> &Path {
        &self.canonical_local_root
    }

    pub fn remote_root(&self) -> &str {
        &self.remote_root
    }

    /// Maps a remote absolute path (session directory or absolute input path) under `remoteRoot` to a local path.
    pub fn map_remote(&self, remote: &str) -> Result<PathBuf, String> {
        let normalized = normalize_remote(remote);
        if !remote_prefix(&self.remote_root, &normalized) {
            return Err(format!("Path is outside the configured remote root {}: {remote}", self.remote_root));
        }
        let rest = strip_remote_prefix(&self.remote_root, &normalized);
        Ok(if rest.is_empty() { self.canonical_local_root.clone() } else { self.canonical_local_root.join(rest) })
    }

    /// Resolves a server `directory` plus an optional tool path argument within the mapped root.
    pub fn resolve(&self, server_directory: &str, path: Option<&str>) -> Result<PathBuf, String> {
        let base = self.map_remote(server_directory)?;
        let candidate = match path.map(str::trim).filter(|value| !value.is_empty()) {
            None => base,
            Some(raw) if looks_absolute(raw) => self.map_remote(raw)?,
            Some(raw) => base.join(raw),
        };
        let cleaned = clean_local(&candidate);
        if !local_prefix(&self.canonical_local_root, &cleaned) {
            return Err(format!("Path escapes the configured local root {}: {path:?}", self.local_root.display()));
        }
        self.ensure_confined(&cleaned)?;
        Ok(cleaned)
    }

    /// Best-effort symlink check: canonicalize the path (or its nearest existing ancestor) and require it
    /// to stay inside the canonical local root.
    fn ensure_confined(&self, path: &Path) -> Result<(), String> {
        let mut probe = path.to_path_buf();
        let canonical = loop {
            if let Ok(canonical) = fs::canonicalize(&probe) {
                break clean_verbatim(canonical);
            }
            match probe.parent() {
                Some(parent) if parent != probe => probe = parent.to_path_buf(),
                _ => break clean_verbatim(probe.clone()),
            }
        };
        if !local_prefix(&self.canonical_local_root, &canonical) {
            return Err(format!(
                "Path resolves outside the configured local root {}: {}",
                self.local_root.display(),
                path.display()
            ));
        }
        Ok(())
    }

    /// Turns a local path back into the server-visible path (best effort).
    pub fn remoteize(&self, path: &Path) -> String {
        let cleaned = clean_local(path);
        if local_prefix(&self.canonical_local_root, &cleaned) {
            let rest = strip_local_prefix(&self.canonical_local_root, &cleaned);
            if rest.is_empty() {
                return self.remote_root.clone();
            }
            let rest = rest.replace('\\', "/");
            return join_remote(&self.remote_root, &rest);
        }
        path.to_string_lossy().replace('\\', "/")
    }
}

fn join_remote(root: &str, rest: &str) -> String {
    if root.ends_with('/') { format!("{root}{rest}") } else { format!("{root}/{rest}") }
}

fn clean_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            if rest.as_bytes().get(1) == Some(&b':') {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

/// Normalizes a remote path: forward slashes, `.`/`..` cleaned, no trailing slash (except root/drive).
pub fn normalize_remote(input: &str) -> String {
    let replaced = input.trim().replace('\\', "/");
    if replaced.is_empty() {
        return String::new();
    }
    let mut prefix = String::new();
    let mut rest = replaced.as_str();
    if rest.len() >= 2 && rest.as_bytes()[0].is_ascii_alphabetic() && rest.as_bytes()[1] == b':' {
        prefix.push_str(&rest[..2]);
        prefix.push('/');
        rest = rest[2..].trim_start_matches('/');
    } else if let Some(after) = rest.strip_prefix('/') {
        prefix.push('/');
        rest = after.trim_start_matches('/');
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            parts.pop();
            continue;
        }
        parts.push(part);
    }
    if parts.is_empty() {
        if prefix.is_empty() { String::new() } else { prefix }
    } else {
        format!("{prefix}{}", parts.join("/"))
    }
}

fn clean_local(path: &Path) -> PathBuf {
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

fn looks_absolute(raw: &str) -> bool {
    raw.starts_with('/')
        || raw.starts_with('\\')
        || (raw.len() >= 3
            && raw.as_bytes()[0].is_ascii_alphabetic()
            && raw.as_bytes()[1] == b':'
            && matches!(raw.as_bytes()[2], b'/' | b'\\'))
}

fn split_components(path: &str) -> Vec<String> {
    path.replace('\\', "/").split('/').filter(|part| !part.is_empty()).map(str::to_string).collect()
}

fn remote_prefix(root: &str, path: &str) -> bool {
    let root_parts = split_components(root);
    let path_parts = split_components(path);
    if root_parts.len() > path_parts.len() {
        return false;
    }
    let root_abs = root.starts_with('/') || root.contains(":/");
    let path_abs = path.starts_with('/') || path.contains(":/");
    if root_abs && !path_abs {
        return false;
    }
    let fold = root.contains(':') || path.contains(':');
    if fold
        && root.len() >= 2
        && path.len() >= 2
        && root.as_bytes()[1] == b':'
        && path.as_bytes()[1] == b':'
        && !root[..2].eq_ignore_ascii_case(&path[..2])
    {
        return false;
    }
    root_parts.iter().zip(path_parts.iter()).all(
        |(left, right)| {
            if fold { left.eq_ignore_ascii_case(right) } else { left == right }
        },
    )
}

fn strip_remote_prefix(root: &str, path: &str) -> String {
    let root_parts = split_components(root);
    let path_parts = split_components(path);
    path_parts[root_parts.len()..].join("/")
}

fn local_prefix(root: &Path, path: &Path) -> bool {
    let ok = |a: &std::path::Component<'_>, b: &std::path::Component<'_>| -> bool {
        match (a, b) {
            (std::path::Component::Prefix(left), std::path::Component::Prefix(right)) => {
                left.as_os_str().to_string_lossy().eq_ignore_ascii_case(&right.as_os_str().to_string_lossy())
            }
            _ => {
                let left = a.as_os_str().to_string_lossy();
                let right = b.as_os_str().to_string_lossy();
                #[cfg(windows)]
                {
                    left.eq_ignore_ascii_case(&right)
                }
                #[cfg(not(windows))]
                {
                    left == right
                }
            }
        }
    };
    let root_count = root.components().count();
    let path_count = path.components().count();
    if path_count < root_count {
        return false;
    }
    root.components().zip(path.components()).all(|(left, right)| ok(&left, &right))
}

fn strip_local_prefix(root: &Path, path: &Path) -> String {
    let count = root.components().count();
    path.components()
        .skip(count)
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

// ---------------------------------------------------------------------------------------------------------------
// Entry point

pub async fn execute(mapper: &PathMapper, tool: &str, input: &Value, directory: &str) -> Result<ToolOutput, String> {
    if !input.is_object() {
        return Err("Tool input must be an object".to_string());
    }
    match tool {
        "read" => run_read(mapper, input, directory),
        "write" => run_write(mapper, input, directory),
        "edit" => run_edit(mapper, input, directory),
        "list" => run_list(mapper, input, directory),
        "grep" => run_grep(mapper, input, directory),
        "glob" => run_glob(mapper, input, directory),
        "bash" => run_bash(mapper, input, directory).await,
        other => Err(format!("Tool \"{other}\" is not supported by the PC worker")),
    }
}

fn required_string<'a>(input: &'a Value, key: &str) -> Result<&'a str, String> {
    input.get(key).and_then(Value::as_str).ok_or_else(|| format!("Missing required string argument: {key}"))
}

fn optional_bool(input: &Value, key: &str, default: bool) -> bool {
    input.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn optional_usize(input: &Value, key: &str, default: usize) -> Result<usize, String> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_u64()
            .map(|value| value as usize)
            .ok_or_else(|| format!("Argument \"{key}\" must be a non-negative integer")),
    }
}

fn cap_output(text: &str) -> (String, bool) {
    if text.len() <= MAX_OUTPUT_BYTES {
        return (text.to_string(), false);
    }
    (truncate_head_tail(text, MAX_OUTPUT_BYTES), true)
}

fn truncate_utf8(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n... ({} bytes truncated)", &text[..end], text.len() - end)
}

fn truncate_head_tail(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let marker = format!("\n... ({} bytes omitted) ...\n", text.len());
    let budget = max.saturating_sub(marker.len());
    let head_budget = budget / 2;
    let tail_budget = budget.saturating_sub(head_budget);
    let mut head_end = head_budget.min(text.len());
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = text.len().saturating_sub(tail_budget);
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    if tail_start < head_end {
        return truncate_utf8(text, max);
    }
    format!("{}{}{}", &text[..head_end], marker, &text[tail_start..])
}

fn read_text(raw: &str, path: &Path) -> Result<String, String> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            return Err(format!("Path is a directory, not a file: {raw}"));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(format!("File not found: {raw}"));
        }
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            return Err(format!("Permission denied: {raw}"));
        }
        Err(error) => return Err(format!("Unable to read {raw}: {error}")),
        _ => {}
    }
    let bytes = fs::read(path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => format!("File not found: {raw}"),
        io::ErrorKind::PermissionDenied => format!("Permission denied: {raw}"),
        _ => format!("Unable to read {raw}: {error}"),
    })?;
    String::from_utf8(bytes).map_err(|_| format!("Unable to read {raw}: file is not valid UTF-8"))
}

fn write_text(raw: &str, path: &Path, content: &str) -> Result<usize, String> {
    if let Ok(metadata) = fs::metadata(path) {
        if metadata.is_dir() {
            return Err(format!("Path is a directory, not a file: {raw}"));
        }
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|error| match error.kind() {
                io::ErrorKind::PermissionDenied => format!("Permission denied: {raw}"),
                _ => format!("Unable to write {raw}: {error}"),
            })?;
        }
    }
    fs::write(path, content).map_err(|error| match error.kind() {
        io::ErrorKind::PermissionDenied => format!("Permission denied: {raw}"),
        _ => format!("Unable to write {raw}: {error}"),
    })?;
    Ok(content.len())
}

// ---------------------------------------------------------------------------------------------------------------
// read / write / edit / list

fn run_read(mapper: &PathMapper, input: &Value, directory: &str) -> Result<ToolOutput, String> {
    let raw = required_string(input, "path")?;
    let offset = optional_usize(input, "offset", 1)?;
    let limit = optional_usize(input, "limit", DEFAULT_READ_LIMIT)?;
    if offset == 0 {
        return Err("Offset must be a positive integer".into());
    }
    if limit == 0 {
        return Err("Limit must be a positive integer".into());
    }
    let limit = limit.min(MAX_READ_LIMIT);
    let path = mapper.resolve(directory, Some(raw))?;
    let content = read_text(raw, &path)?;
    let mut lines: Vec<&str> = content.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let total = lines.len();
    let start = offset - 1;
    let page: &[&str] = if start >= total { &[] } else { &lines[start..(start + limit).min(total)] };
    let end = start.saturating_add(page.len());
    let mut text = if page.is_empty() {
        let mut header = format!("Read file {raw}, 0 lines");
        if total > 0 && offset > total {
            header.push_str(&format!(
                " (offset {offset} is past the end; the file has {total} {})",
                if total == 1 { "line" } else { "lines" }
            ));
        }
        header
    } else {
        let mut output = format!("Read file {raw}, lines {offset}-{end}");
        for (index, line) in page.iter().enumerate() {
            let display = line.strip_suffix('\r').unwrap_or(line);
            output.push('\n');
            output.push_str(&format!("{}: {display}", offset + index));
        }
        output
    };
    let more = end < total;
    if more {
        text.push_str(&format!("\n[Output truncated. Continue reading with offset: {}]", end + 1));
    }
    let (bounded, byte_truncated) = cap_output(&text);
    Ok(ToolOutput {
        content: bounded,
        metadata: Some(json!({
            "path": mapper.remoteize(&path),
            "lines": page.len(),
            "truncated": more || byte_truncated,
        })),
    })
}

fn run_write(mapper: &PathMapper, input: &Value, directory: &str) -> Result<ToolOutput, String> {
    let raw = required_string(input, "path")?;
    let content = required_string(input, "content")?;
    let path = mapper.resolve(directory, Some(raw))?;
    let bytes = write_text(raw, &path, content)?;
    Ok(ToolOutput {
        content: "Wrote file successfully.".into(),
        metadata: Some(json!({
            "path": mapper.remoteize(&path),
            "bytes": bytes,
        })),
    })
}

fn run_edit(mapper: &PathMapper, input: &Value, directory: &str) -> Result<ToolOutput, String> {
    let raw = required_string(input, "path")?;
    let old_string = required_string(input, "oldString")?;
    let new_string = required_string(input, "newString")?;
    let replace_all = optional_bool(input, "replaceAll", false);
    if old_string == new_string {
        return Err("No changes to apply: oldString and newString are identical.".into());
    }
    if old_string.is_empty() {
        return Err("oldString must not be empty. Use write to create or overwrite a file.".into());
    }
    let path = mapper.resolve(directory, Some(raw))?;
    let source = read_text(raw, &path)?;
    let occurrences = source.matches(old_string).count();
    if occurrences == 0 {
        return Err(format!(
            "Could not find oldString in {raw}. It must match exactly, including whitespace and indentation."
        ));
    }
    if occurrences > 1 && !replace_all {
        return Err(format!(
            "Found {occurrences} matches for oldString, but expected exactly one. Add more surrounding context to make oldString unique, or set replaceAll to true to replace every occurrence."
        ));
    }
    let (replaced, replacements) = if replace_all {
        (source.replace(old_string, new_string), occurrences)
    } else {
        (source.replacen(old_string, new_string, 1), 1)
    };
    write_text(raw, &path, &replaced)?;
    let plural = if replacements == 1 { "replacement" } else { "replacements" };
    Ok(ToolOutput {
        content: format!("Edited {raw} ({replacements} {plural})"),
        metadata: Some(json!({
            "path": mapper.remoteize(&path),
            "occurrences": replacements,
        })),
    })
}

fn run_list(mapper: &PathMapper, input: &Value, directory: &str) -> Result<ToolOutput, String> {
    let raw = match input.get("path") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.as_str()),
        Some(_) => return Err("Argument \"path\" must be a string".into()),
    };
    let path = mapper.resolve(directory, raw)?;
    let display = raw.map(str::to_string).unwrap_or_else(|| mapper.remoteize(&path));
    match fs::metadata(&path) {
        Ok(metadata) => {
            if !metadata.is_dir() {
                return Err(format!("Path is not a directory: {display}"));
            }
        }
        Err(_) => return Err(format!("Path not found: {display}")),
    }
    let entries = fs::read_dir(&path).map_err(|error| format!("Unable to list {display}: {error}"))?;
    let mut items: Vec<(String, bool)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        items.push((name, is_dir));
    }
    items.sort_by(|a, b| {
        b.1.cmp(&a.1).then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase())).then_with(|| a.0.cmp(&b.0))
    });
    let total = items.len();
    let listed: Vec<&(String, bool)> = items.iter().take(MAX_LIST_ENTRIES).collect();
    let mut text = if total == 0 {
        format!("Directory {display} is empty")
    } else {
        let mut output = format!("Directory {display}:");
        for entry in &listed {
            output.push('\n');
            output.push_str(&entry.0);
            if entry.1 {
                output.push('/');
            }
        }
        if total > MAX_LIST_ENTRIES {
            output.push_str(&format!("\n... ({} more entries truncated)", total - MAX_LIST_ENTRIES));
        }
        output
    };
    if text.len() > MAX_OUTPUT_BYTES {
        text = truncate_utf8(&text, MAX_OUTPUT_BYTES);
    }
    Ok(ToolOutput {
        content: text,
        metadata: Some(json!({
            "path": mapper.remoteize(&path),
            "count": listed.len(),
        })),
    })
}

// ---------------------------------------------------------------------------------------------------------------
// grep / glob

fn walk_files(root: &Path, include_hidden: bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut children: Vec<_> = entries.flatten().collect();
    children.sort_by_key(|entry| entry.file_name());
    for entry in children {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".git" {
            continue;
        }
        if !include_hidden && name.starts_with('.') {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        // Never follow symlinks: they could point outside the configured local root.
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            walk_files(&entry.path(), include_hidden, out);
        } else if file_type.is_file() {
            out.push(entry.path());
        }
    }
}

fn run_grep(mapper: &PathMapper, input: &Value, directory: &str) -> Result<ToolOutput, String> {
    let pattern =
        input.get("pattern").and_then(Value::as_str).ok_or_else(|| "Missing required field `pattern`".to_string())?;
    if pattern.is_empty() {
        return Err("Pattern must not be empty".into());
    }
    let literal = optional_bool(input, "literal", false);
    let case_sensitive = optional_bool(input, "caseSensitive", true);
    let source = if literal { regex::escape(pattern) } else { pattern.to_string() };
    let regex = RegexBuilder::new(&source)
        .case_insensitive(!case_sensitive)
        .build()
        .map_err(|error| format!("Invalid regex pattern: {error}"))?;
    let include = input
        .get("include")
        .and_then(Value::as_str)
        .or_else(|| input.get("glob").and_then(Value::as_str))
        .filter(|value| !value.is_empty())
        .map(CompiledGlob::new)
        .transpose()?;
    let context = input.get("context").and_then(Value::as_u64).unwrap_or(0).min(50) as usize;
    let max_matches = input
        .get("limit")
        .and_then(Value::as_u64)
        .map(|value| value.clamp(1, GREP_MAX_MATCHES as u64) as usize)
        .unwrap_or(GREP_MAX_MATCHES);
    let path_arg = input.get("path").and_then(Value::as_str).unwrap_or(".");
    let root = mapper.resolve(directory, Some(path_arg))?;
    if !root.exists() {
        return Err(format!("Path not found: {path_arg}"));
    }
    let local_directory = mapper.resolve(directory, None)?;

    let mut files = Vec::new();
    if root.is_file() {
        files.push(root.clone());
    } else {
        walk_files(&root, true, &mut files);
    }
    files.sort();

    let mut content = String::new();
    let mut matches = 0usize;
    let mut truncated = false;
    'walk: for path in files {
        let relative = path.strip_prefix(&local_directory).unwrap_or(&path);
        let rel = relative.to_string_lossy().replace('\\', "/");
        if let Some(glob) = &include {
            let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
            if !glob.is_match(&rel) && !glob.is_match(name) {
                continue;
            }
        }
        let Ok(bytes) = fs::read(&path) else {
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
        return Ok(ToolOutput {
            content: "No matches found.".into(),
            metadata: Some(json!({"matches": 0, "truncated": false})),
        });
    }
    Ok(ToolOutput { content, metadata: Some(json!({"matches": matches, "truncated": truncated})) })
}

fn run_glob(mapper: &PathMapper, input: &Value, directory: &str) -> Result<ToolOutput, String> {
    let pattern =
        input.get("pattern").and_then(Value::as_str).ok_or_else(|| "Missing required field `pattern`".to_string())?;
    if pattern.is_empty() {
        return Err("Pattern must not be empty".into());
    }
    let matcher = CompiledGlob::new(pattern)?;
    let hidden = optional_bool(input, "hidden", false);
    let max_entries = input
        .get("limit")
        .and_then(Value::as_u64)
        .map(|value| value.clamp(1, GLOB_MAX_ENTRIES as u64) as usize)
        .unwrap_or(GLOB_MAX_ENTRIES);
    let path_arg = input.get("path").and_then(Value::as_str).unwrap_or(".");
    let root = mapper.resolve(directory, Some(path_arg))?;
    if !root.exists() {
        return Err(format!("Path not found: {path_arg}"));
    }
    if !root.is_dir() {
        return Err(format!("Search path is not a directory: {path_arg}"));
    }
    let mut entries = Vec::new();
    walk_entries(&root, hidden, &mut entries);

    let mut matches = Vec::new();
    for path in entries {
        let relative = path.strip_prefix(&root).unwrap_or(&path);
        let rel = relative.to_string_lossy().replace('\\', "/");
        if !matcher.is_match(&rel) {
            continue;
        }
        let is_dir = fs::metadata(&path).map(|meta| meta.is_dir()).unwrap_or(false);
        if is_dir {
            matches.push(format!("{rel}/"));
        } else {
            matches.push(rel);
        }
    }
    matches.sort();
    if matches.is_empty() {
        return Ok(ToolOutput {
            content: "No files found".into(),
            metadata: Some(json!({"count": 0, "truncated": false})),
        });
    }
    let mut content = String::new();
    let mut shown = 0usize;
    let mut truncated = false;
    for entry in &matches {
        if shown >= max_entries {
            truncated = true;
            break;
        }
        let separator = usize::from(!content.is_empty());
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
    if matches.len() > shown {
        truncated = true;
    }
    Ok(ToolOutput { content, metadata: Some(json!({"count": shown, "truncated": truncated})) })
}

fn walk_entries(root: &Path, include_hidden: bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut children: Vec<_> = entries.flatten().collect();
    children.sort_by_key(|entry| entry.file_name());
    for entry in children {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".git" {
            continue;
        }
        if !include_hidden && name.starts_with('.') {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            out.push(path.clone());
            walk_entries(&path, include_hidden, out);
        } else if file_type.is_file() {
            out.push(path);
        }
    }
}

/// A small glob matcher supporting `*`, `**`, `?`, `[abc]` classes and `{a,b}` alternatives.
#[derive(Debug, Clone)]
pub struct CompiledGlob {
    patterns: Vec<Vec<char>>,
}

impl CompiledGlob {
    pub fn new(pattern: &str) -> Result<Self, String> {
        let normalized = pattern.replace('\\', "/");
        validate_pattern(&normalized)?;
        let expanded = expand_braces(&normalized)?;
        let patterns: Vec<Vec<char>> = expanded.into_iter().map(|item| item.chars().collect()).collect();
        Ok(Self { patterns })
    }

    pub fn is_match(&self, text: &str) -> bool {
        let text: Vec<char> = text.replace('\\', "/").chars().collect();
        self.patterns.iter().any(|pattern| glob_match(pattern, &text))
    }
}

fn validate_pattern(pattern: &str) -> Result<(), String> {
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '[' {
            let mut closed = false;
            while let Some(next) = chars.next() {
                if next == ']' {
                    closed = true;
                    break;
                }
            }
            if !closed {
                return Err("Invalid glob: unclosed character class".into());
            }
        }
    }
    Ok(())
}

fn expand_braces(pattern: &str) -> Result<Vec<String>, String> {
    let Some(open) = pattern.find('{') else {
        if pattern.contains('}') {
            return Err("Invalid glob: unmatched `}`".into());
        }
        return Ok(vec![pattern.to_string()]);
    };
    let close = pattern[open + 1..]
        .find('}')
        .map(|offset| open + 1 + offset)
        .ok_or_else(|| "Invalid glob: unclosed `{`".to_string())?;
    let body = &pattern[open + 1..close];
    let prefix = &pattern[..open];
    let suffix = &pattern[close + 1..];
    let mut out = Vec::new();
    for alternative in body.split(',') {
        let joined = format!("{prefix}{alternative}{suffix}");
        out.extend(expand_braces(&joined)?);
    }
    Ok(out)
}

fn glob_match(pattern: &[char], text: &[char]) -> bool {
    let mut memo: HashMap<(usize, usize), bool> = HashMap::new();
    glob_match_at(pattern, 0, text, 0, &mut memo)
}

fn glob_match_at(
    pattern: &[char],
    pi: usize,
    text: &[char],
    ti: usize,
    memo: &mut HashMap<(usize, usize), bool>,
) -> bool {
    if let Some(value) = memo.get(&(pi, ti)) {
        return *value;
    }
    let result = if pi >= pattern.len() {
        ti >= text.len()
    } else if pattern[pi] == '*' {
        let mut next = pi;
        let mut double = false;
        while next < pattern.len() && pattern[next] == '*' {
            next += 1;
        }
        if next - pi >= 2 {
            double = true;
        }
        if double && pattern.get(next) == Some(&'/') {
            // `**/` may match zero directories.
            if glob_match_at(pattern, next + 1, text, ti, memo) {
                memo.insert((pi, ti), true);
                return true;
            }
        }
        // `*` (and `**`) match any sequence, including `/` (globset literal_separator(false)).
        let mut matched = glob_match_at(pattern, next, text, ti, memo);
        let mut cursor = ti;
        while !matched && cursor < text.len() {
            cursor += 1;
            matched = glob_match_at(pattern, next, text, cursor, memo);
        }
        matched
    } else if pattern[pi] == '?' {
        ti < text.len() && glob_match_at(pattern, pi + 1, text, ti + 1, memo)
    } else if pattern[pi] == '[' {
        let mut end = pi + 1;
        while end < pattern.len() && pattern[end] != ']' {
            end += 1;
        }
        if end >= pattern.len() {
            false
        } else if ti >= text.len() {
            false
        } else {
            let mut negate = false;
            let mut start = pi + 1;
            if start < end && (pattern[start] == '!' || pattern[start] == '^') {
                negate = true;
                start += 1;
            }
            let target = text[ti];
            let mut matched = false;
            let mut index = start;
            while index < end {
                if index + 2 < end && pattern[index + 1] == '-' {
                    let low = pattern[index];
                    let high = pattern[index + 2];
                    if target >= low && target <= high {
                        matched = true;
                    }
                    index += 3;
                } else {
                    if pattern[index] == target {
                        matched = true;
                    }
                    index += 1;
                }
            }
            if matched != negate { glob_match_at(pattern, end + 1, text, ti + 1, memo) } else { false }
        }
    } else {
        ti < text.len() && pattern[pi] == text[ti] && glob_match_at(pattern, pi + 1, text, ti + 1, memo)
    };
    memo.insert((pi, ti), result);
    result
}

// ---------------------------------------------------------------------------------------------------------------
// bash

async fn run_bash(mapper: &PathMapper, input: &Value, directory: &str) -> Result<ToolOutput, String> {
    let command = match input.get("command") {
        Some(Value::String(command)) if !command.trim().is_empty() => command.clone(),
        Some(Value::String(_)) => return Err("field `command` must not be empty".into()),
        _ => return Err("missing required string field `command`".into()),
    };
    let timeout_secs = match input.get("timeout").and_then(Value::as_f64) {
        Some(value) if value.is_finite() => value.round().clamp(1.0, MAX_TIMEOUT_SECS as f64) as u64,
        _ => DEFAULT_TIMEOUT_SECS,
    };
    let workdir = match input.get("workdir") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.as_str()),
        Some(_) => return Err("field `workdir` must be a string".into()),
    };
    let cwd = mapper.resolve(directory, workdir)?;
    if !cwd.is_dir() {
        return Err(format!("working directory is not a directory: {}", mapper.remoteize(&cwd)));
    }

    let mut cmd = command_for(&command);
    cmd.current_dir(&cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let mut child =
        cmd.spawn().map_err(|error| format!("failed to execute command in {}: {error}", mapper.remoteize(&cwd)))?;
    let stdout_sink = Arc::new(Mutex::new(Vec::new()));
    let stderr_sink = Arc::new(Mutex::new(Vec::new()));
    let mut stdout_task = tokio::spawn(drain_pipe(child.stdout.take(), Arc::clone(&stdout_sink)));
    let mut stderr_task = tokio::spawn(drain_pipe(child.stderr.take(), Arc::clone(&stderr_sink)));

    let mut timed_out = false;
    let status = match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait()).await {
        Ok(Ok(status)) => Some(status),
        Ok(Err(error)) => {
            stdout_task.abort();
            stderr_task.abort();
            return Err(format!("failed to wait for command: {error}"));
        }
        Err(_) => {
            timed_out = true;
            let _ = child.kill().await;
            None
        }
    };
    let reader_wait = if timed_out { Duration::from_millis(500) } else { Duration::from_secs(2) };
    let _ = tokio::time::timeout(reader_wait, async {
        let _ = (&mut stdout_task).await;
        let _ = (&mut stderr_task).await;
    })
    .await;
    if !stdout_task.is_finished() {
        stdout_task.abort();
    }
    if !stderr_task.is_finished() {
        stderr_task.abort();
    }
    let stdout_bytes = stdout_sink.lock().map(|guard| guard.clone()).unwrap_or_default();
    let stderr_bytes = stderr_sink.lock().map(|guard| guard.clone()).unwrap_or_default();
    let exit_code = match &status {
        Some(status) => status.code().unwrap_or(-1),
        None => -1,
    };
    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let stderr = String::from_utf8_lossy(&stderr_bytes);
    let stdout = stdout.trim_end();
    let stderr = stderr.trim_end();
    let combined = match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => String::new(),
        (false, true) => stdout.to_string(),
        (true, false) => stderr.to_string(),
        (false, false) => format!("{stdout}\n\n[stderr]\n{stderr}"),
    };
    let bounded = truncate_head_tail(&combined, MAX_OUTPUT_BYTES);
    let mut content = if bounded.is_empty() { "(no output)".to_string() } else { bounded };
    if timed_out {
        content.push_str(&format!("\n\n[command timed out after {timeout_secs}s]"));
    } else if exit_code != 0 {
        content.push_str(&format!("\n\n[exit code: {exit_code}]"));
    }
    Ok(ToolOutput {
        content,
        metadata: Some(json!({
            "exitCode": exit_code,
            "timedOut": timed_out,
            "workdir": mapper.remoteize(&cwd),
        })),
    })
}

fn command_for(command: &str) -> Command {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", command]);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", command]);
        cmd
    }
}

async fn drain_pipe<R>(pipe: Option<R>, sink: Arc<Mutex<Vec<u8>>>)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let Some(mut pipe) = pipe else {
        return;
    };
    let mut buffer = [0u8; 8192];
    loop {
        match pipe.read(&mut buffer).await {
            Ok(0) => break,
            Ok(read) => match sink.lock() {
                Ok(mut guard) => guard.extend_from_slice(&buffer[..read]),
                Err(poisoned) => poisoned.into_inner().extend_from_slice(&buffer[..read]),
            },
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn mapper(dir: &Path, remote: &str) -> PathMapper {
        PathMapper::new(dir, remote).expect("mapper")
    }

    #[test]
    fn maps_remote_paths_and_rejects_escapes() {
        let dir = opencode_util::temp::tempdir().unwrap();
        let map = mapper(dir.path(), "/srv/pc/project/");
        let role = dir.path().join("role.txt");
        fs::write(&role, "ok").unwrap();

        let mapped = map.resolve("/srv/pc/project", Some("role.txt")).unwrap();
        assert_eq!(
            clean_local(&mapped),
            clean_local(&clean_verbatim(dir.path().canonicalize().unwrap()).join("role.txt"))
        );
        let abs = map.resolve("/srv/pc/project/sub", Some("/srv/pc/project/role.txt")).unwrap();
        assert!(abs.ends_with("role.txt"));
        assert_eq!(map.remoteize(&map.resolve("/srv/pc/project", Some("sub/x")).unwrap()), "/srv/pc/project/sub/x");
        assert!(map.resolve("/srv/pc/project", Some("../outside.txt")).is_err());
        assert!(map.resolve("/srv/other", Some("x")).is_err());
        assert!(map.resolve("/srv/pc/project", Some("/srv/pc/project/../../etc/passwd")).is_err());
        assert!(map.resolve("/srv/pc/project", Some("/etc/passwd")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_escaping_local_root() {
        use std::os::unix::fs::symlink;
        let dir = opencode_util::temp::tempdir().unwrap();
        let outside = opencode_util::temp::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), "secret").unwrap();
        symlink(outside.path(), dir.path().join("link")).unwrap();
        let map = mapper(dir.path(), "/srv/pc");
        assert!(map.resolve("/srv/pc", Some("link/secret.txt")).is_err());
    }

    #[test]
    fn read_write_edit_and_list_work_locally() {
        let dir = opencode_util::temp::tempdir().unwrap();
        let map = mapper(dir.path(), "/srv/pc");

        run_write(&map, &json!({"path": "nested/a.txt", "content": "hello\nworld\n"}), "/srv/pc").unwrap();
        assert_eq!(fs::read_to_string(dir.path().join("nested/a.txt")).unwrap(), "hello\nworld\n");
        let read = run_read(&map, &json!({"path": "nested/a.txt", "offset": 2, "limit": 1}), "/srv/pc").unwrap();
        assert!(read.content.contains("Read file nested/a.txt, lines 2-2"));
        assert!(read.content.contains("2: world"));
        let metadata = read.metadata.unwrap();
        assert_eq!(metadata["path"], "/srv/pc/nested/a.txt");
        assert_eq!(metadata["lines"], 1);

        let edit = run_edit(&map, &json!({"path": "nested/a.txt", "oldString": "world", "newString": "pc"}), "/srv/pc")
            .unwrap();
        assert!(edit.content.contains("Edited nested/a.txt (1 replacement)"));
        assert_eq!(fs::read_to_string(dir.path().join("nested/a.txt")).unwrap(), "hello\npc\n");
        let ambiguous = run_edit(&map, &json!({"path": "nested/a.txt", "oldString": "l", "newString": "L"}), "/srv/pc")
            .unwrap_err();
        assert!(ambiguous.contains("Found 2 matches"));
        let all = run_edit(
            &map,
            &json!({"path": "nested/a.txt", "oldString": "l", "newString": "L", "replaceAll": true}),
            "/srv/pc",
        )
        .unwrap();
        assert!(all.content.contains("(2 replacements)"));
        assert_eq!(fs::read_to_string(dir.path().join("nested/a.txt")).unwrap(), "heLLo\npc\n");

        fs::create_dir(dir.path().join("zdir")).unwrap();
        fs::write(dir.path().join("b.txt"), "b").unwrap();
        let list = run_list(&map, &json!({}), "/srv/pc").unwrap();
        let lines: Vec<&str> = list.content.lines().collect();
        assert_eq!(lines[0], "Directory /srv/pc:");
        assert!(lines.iter().any(|line| *line == "zdir/"));
        assert_eq!(list.metadata.unwrap()["count"], 3);
    }

    #[test]
    fn grep_and_glob_search_local_tree() {
        let dir = opencode_util::temp::tempdir().unwrap();
        let map = mapper(dir.path(), "/srv/pc");
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/main.rs"), "fn main() {\n    let needle = 1;\n}\n").unwrap();
        fs::write(dir.path().join("src/other.ts"), "const needle = 2;\n").unwrap();
        fs::write(dir.path().join("README.md"), "needle docs\n").unwrap();
        fs::write(dir.path().join("binary.bin"), b"needle\x00more\n").unwrap();

        let grep = run_grep(&map, &json!({"pattern": "needle"}), "/srv/pc").unwrap();
        assert!(grep.content.contains("src/main.rs:2:"));
        assert!(grep.content.contains("README.md:1:"));
        assert!(!grep.content.contains("binary.bin"));
        assert_eq!(grep.metadata.unwrap()["matches"], 3);

        let filtered = run_grep(&map, &json!({"pattern": "needle", "include": "*.rs"}), "/srv/pc").unwrap();
        assert!(filtered.content.contains("src/main.rs:2:"));
        assert!(!filtered.content.contains("other.ts"));

        let context = run_grep(
            &map,
            &json!({"pattern": "needle", "path": "src/main.rs", "context": 1, "literal": true}),
            "/srv/pc",
        )
        .unwrap();
        assert!(context.content.contains("src/main.rs:1: fn main() {"));
        assert!(context.content.contains("src/main.rs:3: }"));

        let none = run_grep(&map, &json!({"pattern": "zzz"}), "/srv/pc").unwrap();
        assert_eq!(none.content, "No matches found.");
        assert!(run_grep(&map, &json!({"pattern": "("}), "/srv/pc").is_err());

        let glob = run_glob(&map, &json!({"pattern": "**/*.rs"}), "/srv/pc").unwrap();
        assert_eq!(glob.content, "src/main.rs");
        assert_eq!(glob.metadata.unwrap()["count"], 1);
        let none = run_glob(&map, &json!({"pattern": "**/*.py"}), "/srv/pc").unwrap();
        assert_eq!(none.content, "No files found");
        assert!(run_glob(&map, &json!({"pattern": "["}), "/srv/pc").is_err());
        let hidden_root = opencode_util::temp::tempdir().unwrap();
        let hidden_map = mapper(hidden_root.path(), "/srv/pc");
        fs::write(hidden_root.path().join(".hidden.ts"), "x").unwrap();
        let visible = run_glob(&hidden_map, &json!({"pattern": "**/*.ts"}), "/srv/pc").unwrap();
        assert!(!visible.content.contains(".hidden.ts"));
        let with_hidden = run_glob(&hidden_map, &json!({"pattern": "**/*.ts", "hidden": true}), "/srv/pc").unwrap();
        assert!(with_hidden.content.contains(".hidden.ts"));
    }

    #[test]
    fn glob_supports_braces_questions_and_classes() {
        let glob = CompiledGlob::new("src/*.{ts,tsx}").unwrap();
        assert!(glob.is_match("src/a.ts"));
        assert!(glob.is_match("src/a.tsx"));
        assert!(!glob.is_match("src/a.js"));
        assert!(!glob.is_match("lib/a.ts"));
        let glob = CompiledGlob::new("file?[0-9].txt").unwrap();
        assert!(glob.is_match("filea1.txt"));
        assert!(!glob.is_match("filea12.txt"));
        assert!(CompiledGlob::new("{a,b").is_err());
    }

    #[tokio::test]
    async fn bash_runs_in_mapped_directory_with_exit_and_timeout() {
        let dir = opencode_util::temp::tempdir().unwrap();
        fs::write(dir.path().join("hello.txt"), "hello").unwrap();
        let map = mapper(dir.path(), "/srv/pc");
        let echo = if cfg!(windows) { "type hello.txt" } else { "cat hello.txt" };
        let output = execute(&map, "bash", &json!({"command": echo}), "/srv/pc").await.unwrap();
        assert!(output.content.contains("hello"));
        assert_eq!(output.metadata.unwrap()["exitCode"], 0);

        let failing = if cfg!(windows) { "exit 3" } else { "exit 3" };
        let output = execute(&map, "bash", &json!({"command": failing}), "/srv/pc").await.unwrap();
        assert!(output.content.contains("[exit code: 3]"));

        let slow = if cfg!(windows) { "ping -n 8 127.0.0.1 > nul" } else { "sleep 8" };
        let output = execute(&map, "bash", &json!({"command": slow, "timeout": 1}), "/srv/pc").await.unwrap();
        assert!(output.content.contains("timed out"));
        let metadata = output.metadata.unwrap();
        assert_eq!(metadata["timedOut"], true);
        assert_eq!(metadata["workdir"], "/srv/pc");
    }

    #[tokio::test]
    async fn unknown_tool_and_path_escape_are_errors() {
        let dir = opencode_util::temp::tempdir().unwrap();
        let map = mapper(dir.path(), "/srv/pc");
        assert!(execute(&map, "webfetch", &json!({}), "/srv/pc").await.unwrap_err().contains("not supported"));
        assert!(execute(&map, "read", &json!({"path": "../secret"}), "/srv/pc").await.unwrap_err().contains("escapes"));
    }
}
