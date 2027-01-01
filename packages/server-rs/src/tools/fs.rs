//! Built-in filesystem tools: `read`, `write`, `edit`, and `list`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

type PathLock = Arc<Mutex<()>>;

static EDIT_LOCKS: LazyLock<Mutex<HashMap<PathBuf, PathLock>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn edit_lock_for(path: &Path) -> PathLock {
    let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut locks = match EDIT_LOCKS.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    locks
        .entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

use serde_json::{Value, json};

use super::{
    MAX_OUTPUT_BYTES, Tool, ToolContext, ToolError, ToolFuture, ToolMap, resolve_path,
    truncate_utf8,
};

const DEFAULT_READ_LIMIT: usize = 2000;
const MAX_READ_LIMIT: usize = 2000;
const MAX_LIST_ENTRIES: usize = 200;

pub fn register(map: &mut ToolMap) {
    let tools: [Arc<dyn Tool>; 4] = [
        Arc::new(ReadTool),
        Arc::new(WriteTool),
        Arc::new(EditTool),
        Arc::new(ListTool),
    ];
    for tool in tools {
        map.insert(tool.name().to_string(), tool);
    }
}

async fn spawn_blocking_tool<F>(f: F) -> Result<super::ToolOutput, ToolError>
where
    F: FnOnce() -> Result<super::ToolOutput, ToolError> + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(result) => result,
        Err(error) => Err(ToolError::new(format!("Tool task failed: {error}"))),
    }
}

fn required_string(input: &Value, key: &str) -> Result<String, ToolError> {
    match input.get(key) {
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(ToolError::new(format!(
            "Argument \"{key}\" must be a string"
        ))),
        None => Err(ToolError::new(format!("Missing required argument: {key}"))),
    }
}

fn optional_usize(input: &Value, key: &str, default: usize) -> Result<usize, ToolError> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(number)) => match number.as_u64() {
            Some(value) => Ok(value as usize),
            None => Err(ToolError::new(format!(
                "Argument \"{key}\" must be a non-negative integer"
            ))),
        },
        Some(_) => Err(ToolError::new(format!(
            "Argument \"{key}\" must be a non-negative integer"
        ))),
    }
}

fn optional_bool(input: &Value, key: &str, default: bool) -> Result<bool, ToolError> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(ToolError::new(format!(
            "Argument \"{key}\" must be a boolean"
        ))),
    }
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn find_byte_boundary(text: &str, index: usize, ceil: bool) -> usize {
    let mut pos = index.min(text.len());
    if ceil {
        while pos < text.len() && !text.is_char_boundary(pos) {
            pos += 1;
        }
    } else {
        while pos > 0 && !text.is_char_boundary(pos) {
            pos -= 1;
        }
    }
    pos
}

/// Bound model-facing output to `MAX_OUTPUT_BYTES`, keeping both the head and the tail when possible.
fn cap_output(text: &str) -> (String, bool) {
    if text.len() <= MAX_OUTPUT_BYTES {
        return (text.to_string(), false);
    }
    let marker_budget = 64usize;
    let available = MAX_OUTPUT_BYTES.saturating_sub(marker_budget);
    let head_budget = available / 2;
    let tail_budget = available - head_budget;
    let head_end = find_byte_boundary(text, head_budget, false);
    let tail_start = find_byte_boundary(text, text.len().saturating_sub(tail_budget), true);
    if tail_start < head_end {
        return (truncate_utf8(text, MAX_OUTPUT_BYTES), true);
    }
    let omitted = tail_start - head_end;
    let bounded = format!(
        "{}\n... ({omitted} bytes truncated) ...\n{}",
        &text[..head_end],
        &text[tail_start..]
    );
    if bounded.len() <= MAX_OUTPUT_BYTES {
        (bounded, true)
    } else {
        (truncate_utf8(text, MAX_OUTPUT_BYTES), true)
    }
}

fn read_error(raw: &str, error: std::io::Error) -> ToolError {
    match error.kind() {
        std::io::ErrorKind::NotFound => ToolError::new(format!("File not found: {raw}")),
        std::io::ErrorKind::PermissionDenied => ToolError::new(format!("Permission denied: {raw}")),
        _ => ToolError::new(format!("Unable to read {raw}: {error}")),
    }
}

fn write_error(raw: &str, error: std::io::Error) -> ToolError {
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => ToolError::new(format!("Permission denied: {raw}")),
        _ => ToolError::new(format!("Unable to write {raw}: {error}")),
    }
}

fn write_file_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let file_name = match path.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => "file".to_string(),
    };
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = parent.join(format!(".{file_name}.tmp-{}-{counter}", std::process::id()));
    match fs::write(&temp_path, content) {
        Ok(()) => match fs::rename(&temp_path, path) {
            Ok(()) => Ok(()),
            Err(_) => {
                let _ = fs::remove_file(&temp_path);
                fs::write(path, content)
            }
        },
        Err(_) => fs::write(path, content),
    }
}

fn read_text_file(raw: &str, path: &Path) -> Result<String, ToolError> {
    match fs::metadata(path) {
        Ok(metadata) => {
            if metadata.is_dir() {
                return Err(ToolError::new(format!(
                    "Path is a directory, not a file: {raw}"
                )));
            }
        }
        Err(error) => return Err(read_error(raw, error)),
    }
    let bytes = fs::read(path).map_err(|error| read_error(raw, error))?;
    String::from_utf8(bytes)
        .map_err(|_| ToolError::new(format!("Unable to read {raw}: file is not valid UTF-8")))
}

struct ReadTool;

impl Tool for ReadTool {
    fn name(&self) -> &str {
        "read"
    }

    fn description(&self) -> &str {
        "Read the contents of a file. Each line is prefixed by its 1-based line number as `<line>: <content>`. The prefix is for reference and is not part of the file content. Use offset and limit to read large files in sections. Prefer one larger read over many small slices, and use grep to find specific content in large files."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "File to read"
                },
                "offset": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "The line to start reading from (1-based)"
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "The maximum number of lines to read (defaults to and capped at 2000)"
                }
            },
            "required": ["path"]
        })
    }

    fn execute<'a>(&'a self, input: Value, ctx: &'a ToolContext) -> ToolFuture<'a> {
        let directory = ctx.directory.clone();
        Box::pin(async move { spawn_blocking_tool(move || run_read(&input, &directory)).await })
    }
}

fn run_read(input: &Value, directory: &Path) -> Result<super::ToolOutput, ToolError> {
    let raw = required_string(input, "path")?;
    let offset = optional_usize(input, "offset", 1)?;
    if offset == 0 {
        return Err(ToolError::new("Offset must be a positive integer"));
    }
    let limit = optional_usize(input, "limit", DEFAULT_READ_LIMIT)?;
    if limit == 0 {
        return Err(ToolError::new("Limit must be a positive integer"));
    }
    let limit = limit.min(MAX_READ_LIMIT);

    let path = resolve_path(directory, &raw);
    let content = read_text_file(&raw, &path)?;

    let mut lines: Vec<&str> = content.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let total = lines.len();
    let start_index = offset - 1;
    let page: &[&str] = if start_index >= total {
        &[]
    } else {
        &lines[start_index..(start_index + limit).min(total)]
    };
    let end_index = start_index.saturating_add(page.len());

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
        let last = end_index;
        let mut output = format!("Read file {raw}, lines {offset}-{last}");
        for (index, line) in page.iter().enumerate() {
            let line_number = offset + index;
            let display = line.strip_suffix('\r').unwrap_or(line);
            output.push('\n');
            output.push_str(&format!("{line_number}: {display}"));
        }
        output
    };

    let more_lines = end_index < total;
    if more_lines {
        text.push_str(&format!(
            "\n[Output truncated. Continue reading with offset: {}]",
            end_index + 1
        ));
    }
    let (bounded, byte_truncated) = cap_output(&text);
    let truncated = more_lines || byte_truncated;
    Ok(super::ToolOutput::text(bounded).with_metadata(json!({
        "path": path_string(&path),
        "lines": page.len(),
        "truncated": truncated,
    })))
}

struct WriteTool;

impl Tool for WriteTool {
    fn name(&self) -> &str {
        "write"
    }

    fn description(&self) -> &str {
        "Writes a file to the local filesystem, overwriting if one exists.\n\nMissing parent directories are created automatically.\n\nUse this tool to create new files or overwrite existing files. For partial changes, use the edit tool instead."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file to write to"
                },
                "content": {
                    "type": "string",
                    "description": "Content to write to the file"
                }
            },
            "required": ["path", "content"]
        })
    }

    fn execute<'a>(&'a self, input: Value, ctx: &'a ToolContext) -> ToolFuture<'a> {
        let directory = ctx.directory.clone();
        Box::pin(async move { spawn_blocking_tool(move || run_write(&input, &directory)).await })
    }
}

fn run_write(input: &Value, directory: &Path) -> Result<super::ToolOutput, ToolError> {
    let raw = required_string(input, "path")?;
    let content = required_string(input, "content")?;
    let path = resolve_path(directory, &raw);
    if let Ok(metadata) = fs::metadata(&path) {
        if metadata.is_dir() {
            return Err(ToolError::new(format!(
                "Path is a directory, not a file: {raw}"
            )));
        }
    }
    write_file_atomic(&path, &content).map_err(|error| write_error(&raw, error))?;
    let bytes = content.len();
    Ok(
        super::ToolOutput::text("Wrote file successfully.").with_metadata(json!({
            "path": path_string(&path),
            "bytes": bytes,
        })),
    )
}

struct EditTool;

impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        "Edit the contents of a file by finding and replacing exact text. When editing text from Read output, preserve the exact indentation (tabs or spaces) and omit the line-number prefix, such as `1: `. Never include the prefix in oldString or newString. Write line breaks as \\n. The edit fails if oldString is not found. By default, oldString must identify a UNIQUE location. Multiple matches FAIL unless replaceAll is true. Add more surrounding context to disambiguate, or set replaceAll to true to replace every occurrence."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "File to edit"
                },
                "oldString": {
                    "type": "string",
                    "description": "Exact text to find and replace"
                },
                "newString": {
                    "type": "string",
                    "description": "Text to replace oldString with (must differ from oldString)"
                },
                "replaceAll": {
                    "type": "boolean",
                    "description": "Whether to replace every occurrence of oldString. When false, oldString must match exactly once. Defaults to false."
                }
            },
            "required": ["path", "oldString", "newString"]
        })
    }

    fn execute<'a>(&'a self, input: Value, ctx: &'a ToolContext) -> ToolFuture<'a> {
        let directory = ctx.directory.clone();
        Box::pin(async move { spawn_blocking_tool(move || run_edit(&input, &directory)).await })
    }
}

fn run_edit(input: &Value, directory: &Path) -> Result<super::ToolOutput, ToolError> {
    let raw = required_string(input, "path")?;
    let old_string = required_string(input, "oldString")?;
    let new_string = required_string(input, "newString")?;
    let replace_all = optional_bool(input, "replaceAll", false)?;

    if old_string == new_string {
        return Err(ToolError::new(
            "No changes to apply: oldString and newString are identical.",
        ));
    }
    if old_string.is_empty() {
        return Err(ToolError::new(
            "oldString must not be empty. Use write to create or overwrite a file.",
        ));
    }

    let path = resolve_path(directory, &raw);
    let lock = edit_lock_for(&path);
    let _guard = match lock.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };

    let source = read_text_file(&raw, &path)?;
    let style = LineEndingStyle::detect(&source);
    let new_style = style.normalize_new(&new_string);
    let ranges = find_edit_ranges(&source, &old_string);
    if ranges.is_empty() {
        return Err(ToolError::new(format!(
            "Could not find oldString in {raw}. It must match exactly (or fuzzy after normalizing line endings, whitespace and quotes), including whitespace and indentation."
        )));
    }
    let occurrences = ranges.len();
    if occurrences > 1 && !replace_all {
        return Err(ToolError::new(format!(
            "Found {occurrences} matches for oldString, but expected exactly one. Add more surrounding context to make oldString unique, or set replaceAll to true to replace every occurrence."
        )));
    }
    let selected: Vec<(usize, usize)> = if replace_all {
        ranges
    } else {
        vec![ranges[0]]
    };
    let replacements = selected.len();
    let mut replaced = String::with_capacity(source.len() + new_style.len());
    let mut cursor = 0usize;
    for (start, end) in selected {
        if start < cursor || end > source.len() || !source.is_char_boundary(start) || !source.is_char_boundary(end) {
            continue;
        }
        replaced.push_str(&source[cursor..start]);
        replaced.push_str(&new_style);
        cursor = end;
    }
    replaced.push_str(&source[cursor..]);

    write_file_atomic(&path, &replaced).map_err(|error| write_error(&raw, error))?;
    let plural = if replacements == 1 {
        "replacement"
    } else {
        "replacements"
    };
    Ok(
        super::ToolOutput::text(format!("Edited {raw} ({replacements} {plural})")).with_metadata(
            json!({
                "path": path_string(&path),
                "occurrences": replacements,
            }),
        ),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineEndingStyle {
    Lf,
    Crlf,
}

impl LineEndingStyle {
    fn detect(text: &str) -> Self {
        if text.contains("\r\n") {
            Self::Crlf
        } else {
            Self::Lf
        }
    }

    fn normalize_new(self, value: &str) -> String {
        let lf = value.replace("\r\n", "\n").replace('\r', "\n");
        match self {
            Self::Lf => lf,
            Self::Crlf => lf.replace('\n', "\r\n"),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct NormChar {
    ch: char,
    start: usize,
    end: usize,
}

/// Normalize text for fuzzy edit matching while keeping a mapping back to original byte ranges:
/// CRLF/CR become LF, curly quotes become straight quotes, and horizontal whitespace runs collapse
/// to a single space (which also makes tab/space indentation differences match).
fn normalize_with_map(text: &str, fuzzy: bool) -> Vec<NormChar> {
    let mut out: Vec<NormChar> = Vec::with_capacity(text.len());
    let mut chars = text.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if ch == '\r' {
            let mut end = index + 1;
            if matches!(chars.peek(), Some((_, '\n'))) {
                chars.next();
                end += 1;
            }
            out.push(NormChar {
                ch: '\n',
                start: index,
                end,
            });
            continue;
        }
        if fuzzy && ch == '\n' {
            out.push(NormChar {
                ch: '\n',
                start: index,
                end: index + 1,
            });
            continue;
        }
        let mapped = if fuzzy {
            match ch {
                '\u{2018}' | '\u{2019}' => '\'',
                '\u{201c}' | '\u{201d}' => '"',
                other => other,
            }
        } else {
            ch
        };
        if fuzzy && (mapped == ' ' || mapped == '\t') {
            let mut end = index + ch.len_utf8();
            while let Some((next_index, next_ch)) = chars.peek().copied() {
                if next_ch == ' ' || next_ch == '\t' {
                    end = next_index + next_ch.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            if out.last().is_some_and(|last| last.ch == ' ') {
                if let Some(last) = out.last_mut() {
                    last.end = end;
                }
                continue;
            }
            out.push(NormChar {
                ch: ' ',
                start: index,
                end,
            });
            continue;
        }
        out.push(NormChar {
            ch: mapped,
            start: index,
            end: index + ch.len_utf8(),
        });
    }
    out
}

fn find_norm_matches(
    source: &str,
    old: &str,
    fuzzy: bool,
) -> Vec<(usize, usize)> {
    let source_chars = normalize_with_map(source, fuzzy);
    let old_chars = normalize_with_map(old, fuzzy);
    if old_chars.is_empty() || old_chars.len() > source_chars.len() {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    let mut index = 0usize;
    while index + old_chars.len() <= source_chars.len() {
        let matched = old_chars
            .iter()
            .enumerate()
            .all(|(offset, item)| source_chars[index + offset].ch == item.ch);
        if matched {
            let start = source_chars[index].start;
            let end = source_chars[index + old_chars.len() - 1].end;
            ranges.push((start, end));
            index += old_chars.len();
        } else {
            index += 1;
        }
    }
    ranges
}

fn find_exact_ranges(source: &str, old: &str) -> Vec<(usize, usize)> {
    if old.is_empty() {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    let mut cursor = 0usize;
    while let Some(found) = source[cursor..].find(old) {
        let start = cursor + found;
        let end = start + old.len();
        ranges.push((start, end));
        cursor = end;
    }
    ranges
}

fn find_edit_ranges(source: &str, old: &str) -> Vec<(usize, usize)> {
    let exact = find_exact_ranges(source, old);
    if !exact.is_empty() {
        return exact;
    }
    // Line-ending-insensitive match (CRLF vs LF).
    let eol = find_norm_matches(source, old, false);
    if !eol.is_empty() {
        return eol;
    }
    // Fuzzy fallback: whitespace runs and curly quotes.
    find_norm_matches(source, old, true)
}

struct ListTool;

impl Tool for ListTool {
    fn name(&self) -> &str {
        "list"
    }

    fn description(&self) -> &str {
        "List the entries of a directory. Directory entries end with `/`. Entries are sorted with directories first. The path defaults to the working directory."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Directory to list (defaults to the working directory)"
                }
            }
        })
    }

    fn execute<'a>(&'a self, input: Value, ctx: &'a ToolContext) -> ToolFuture<'a> {
        let directory = ctx.directory.clone();
        Box::pin(async move { spawn_blocking_tool(move || run_list(&input, &directory)).await })
    }
}

fn run_list(input: &Value, directory: &Path) -> Result<super::ToolOutput, ToolError> {
    let raw = match input.get("path") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => return Err(ToolError::new("Argument \"path\" must be a string")),
    };
    let path = match raw.as_deref() {
        Some(value) => resolve_path(directory, value),
        None => directory.to_path_buf(),
    };
    let display = raw.clone().unwrap_or_else(|| path_string(directory));

    match fs::metadata(&path) {
        Ok(metadata) => {
            if !metadata.is_dir() {
                return Err(ToolError::new(format!(
                    "Path is not a directory: {display}"
                )));
            }
        }
        Err(error) => {
            let message = match error.kind() {
                std::io::ErrorKind::NotFound => format!("Directory not found: {display}"),
                std::io::ErrorKind::PermissionDenied => format!("Permission denied: {display}"),
                _ => format!("Unable to list {display}: {error}"),
            };
            return Err(ToolError::new(message));
        }
    }

    let read_dir = fs::read_dir(&path).map_err(|error| match error.kind() {
        std::io::ErrorKind::PermissionDenied => {
            ToolError::new(format!("Permission denied: {display}"))
        }
        _ => ToolError::new(format!("Unable to list {display}: {error}")),
    })?;

    let mut entries: Vec<(String, bool)> = Vec::new();
    for entry in read_dir {
        let entry = match entry {
            Ok(value) => value,
            Err(_) => continue,
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_dir = match entry.file_type() {
            Ok(file_type) if file_type.is_dir() => true,
            Ok(file_type) if file_type.is_symlink() => match fs::metadata(entry.path()) {
                Ok(metadata) => metadata.is_dir(),
                Err(_) => false,
            },
            _ => false,
        };
        entries.push((name, is_dir));
    }

    entries.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase()))
            .then_with(|| a.0.cmp(&b.0))
    });

    let total = entries.len();
    let listed: Vec<&(String, bool)> = entries.iter().take(MAX_LIST_ENTRIES).collect();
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
            output.push_str(&format!(
                "\n... ({} more entries truncated)",
                total - MAX_LIST_ENTRIES
            ));
        }
        output
    };
    if text.len() > MAX_OUTPUT_BYTES {
        text = cap_output(&text).0;
    }

    Ok(super::ToolOutput::text(text).with_metadata(json!({
        "path": path_string(&path),
        "count": listed.len(),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn context(directory: &Path) -> ToolContext {
        ToolContext {
            session_id: "ses_test".to_string(),
            agent: "test".to_string(),
            message_id: "msg_test".to_string(),
            call_id: "call_test".to_string(),
            directory: directory.to_path_buf(),
            environment: Vec::new(),
            snapshot: None,
        }
    }

    fn registry() -> ToolMap {
        let mut map = ToolMap::new();
        register(&mut map);
        map
    }

    fn tool(map: &ToolMap, name: &str) -> Arc<dyn Tool> {
        map.get(name).expect("tool registered").clone()
    }

    #[tokio::test]
    async fn read_respects_offset_and_limit() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("lines.txt"),
            "one\ntwo\nthree\nfour\nfive\n",
        )
        .unwrap();
        let map = registry();
        let ctx = context(dir.path());
        let output = tool(&map, "read")
            .execute(json!({"path": "lines.txt", "offset": 2, "limit": 2}), &ctx)
            .await
            .unwrap();
        assert!(output.content.contains("Read file lines.txt, lines 2-3"));
        assert!(output.content.contains("2: two"));
        assert!(output.content.contains("3: three"));
        assert!(!output.content.contains("1: one"));
        assert!(output.content.contains("Continue reading with offset: 4"));
        let metadata = output.metadata.unwrap();
        assert_eq!(metadata["lines"], 2);
        assert_eq!(metadata["truncated"], true);

        let whole = tool(&map, "read")
            .execute(json!({"path": "lines.txt"}), &ctx)
            .await
            .unwrap();
        assert!(whole.content.contains("Read file lines.txt, lines 1-5"));
        assert!(whole.content.contains("5: five"));
    }

    #[tokio::test]
    async fn read_errors_for_missing_and_directory() {
        let dir = tempdir().unwrap();
        fs::create_dir(dir.path().join("folder")).unwrap();
        let map = registry();
        let ctx = context(dir.path());
        let missing = tool(&map, "read")
            .execute(json!({"path": "nope.txt"}), &ctx)
            .await;
        assert!(missing.is_err());
        let directory = tool(&map, "read")
            .execute(json!({"path": "folder"}), &ctx)
            .await;
        assert!(directory.is_err());
    }

    #[tokio::test]
    async fn write_creates_parents_and_overwrites() {
        let dir = tempdir().unwrap();
        let map = registry();
        let ctx = context(dir.path());
        let output = tool(&map, "write")
            .execute(
                json!({"path": "nested/deep/a.txt", "content": "hello\n"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(output.content, "Wrote file successfully.");
        let metadata = output.metadata.unwrap();
        assert_eq!(metadata["bytes"], 6);
        assert_eq!(
            fs::read_to_string(dir.path().join("nested/deep/a.txt")).unwrap(),
            "hello\n"
        );

        tool(&map, "write")
            .execute(
                json!({"path": "nested/deep/a.txt", "content": "replaced"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("nested/deep/a.txt")).unwrap(),
            "replaced"
        );

        let missing_content = tool(&map, "write")
            .execute(json!({"path": "x.txt"}), &ctx)
            .await;
        assert!(missing_content.is_err());
    }

    #[tokio::test]
    async fn edit_single_multiple_and_missing() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("edit.txt");
        fs::write(&file, "foo bar foo").unwrap();
        let map = registry();
        let ctx = context(dir.path());

        let single = tool(&map, "edit")
            .execute(
                json!({"path": "edit.txt", "oldString": "bar", "newString": "baz"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(single.content.contains("Edited edit.txt (1 replacement)"));
        assert_eq!(fs::read_to_string(&file).unwrap(), "foo baz foo");
        assert_eq!(single.metadata.unwrap()["occurrences"], 1);

        let multiple = tool(&map, "edit")
            .execute(
                json!({"path": "edit.txt", "oldString": "foo", "newString": "qux"}),
                &ctx,
            )
            .await;
        assert!(multiple.is_err());

        let all = tool(&map, "edit")
            .execute(
                json!({"path": "edit.txt", "oldString": "foo", "newString": "qux", "replaceAll": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(all.content.contains("(2 replacements)"));
        assert_eq!(fs::read_to_string(&file).unwrap(), "qux baz qux");
        assert_eq!(all.metadata.unwrap()["occurrences"], 2);

        let none = tool(&map, "edit")
            .execute(
                json!({"path": "edit.txt", "oldString": "missing", "newString": "x"}),
                &ctx,
            )
            .await;
        assert!(none.is_err());

        let same = tool(&map, "edit")
            .execute(
                json!({"path": "edit.txt", "oldString": "qux", "newString": "qux"}),
                &ctx,
            )
            .await;
        assert!(same.is_err());
    }

    #[tokio::test]
    async fn list_sorts_and_bounds_entries() {
        let dir = tempdir().unwrap();
        fs::create_dir(dir.path().join("zdir")).unwrap();
        fs::write(dir.path().join("b.txt"), "b").unwrap();
        fs::write(dir.path().join("a.txt"), "a").unwrap();
        let map = registry();
        let ctx = context(dir.path());

        let output = tool(&map, "list").execute(json!({}), &ctx).await.unwrap();
        let lines: Vec<&str> = output.content.lines().collect();
        assert!(lines[0].starts_with("Directory "));
        assert_eq!(lines[1], "zdir/");
        assert_eq!(lines[2], "a.txt");
        assert_eq!(lines[3], "b.txt");
        assert_eq!(output.metadata.unwrap()["count"], 3);

        let missing = tool(&map, "list")
            .execute(json!({"path": "missing"}), &ctx)
            .await;
        assert!(missing.is_err());
        let not_dir = tool(&map, "list")
            .execute(json!({"path": "a.txt"}), &ctx)
            .await;
        assert!(not_dir.is_err());
    }

    #[tokio::test]
    async fn list_bounds_to_max_entries() {
        let dir = tempdir().unwrap();
        for index in 0..(MAX_LIST_ENTRIES + 5) {
            fs::write(dir.path().join(format!("f{index:04}.txt")), "").unwrap();
        }
        let map = registry();
        let ctx = context(dir.path());
        let output = tool(&map, "list")
            .execute(
                json!({"path": dir.path().to_string_lossy().to_string()}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(output.metadata.unwrap()["count"], MAX_LIST_ENTRIES);
        assert!(output.content.contains("5 more entries truncated"));
    }
}
