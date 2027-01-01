//! Built-in `patch` tool: apply multi-file patches to the filesystem.
//!
//! Supports both unified diff text (`--- a/path` / `+++ b/path` with `@@` hunks) and the
//! `*** Begin Patch` / `*** End Patch` format used by the TypeScript implementation.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use super::{
    MAX_OUTPUT_BYTES, Tool, ToolContext, ToolError, ToolFuture, ToolMap, ToolOutput, resolve_path,
    truncate_utf8,
};

const DESCRIPTION: &str = "\
Apply a patch to create, update, or delete files.

Use either the `*** Begin Patch` ... `*** End Patch` format:
- `*** Add File: <path>` followed by lines prefixed with `+`
- `*** Delete File: <path>`
- `*** Update File: <path>` (optional `*** Move to: <path>`) followed by `@@` context hunks with space/`-`/`+` line prefixes

or a standard unified diff with `--- a/<path>` / `+++ b/<path>` headers and `@@ -l,s +l,s @@` hunks (`--- /dev/null` adds a file, `+++ /dev/null` deletes one).";

pub fn register(map: &mut ToolMap) {
    map.insert("patch".to_string(), Arc::new(PatchTool));
}

struct PatchTool;

impl Tool for PatchTool {
    fn name(&self) -> &str {
        "patch"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "patchText": {
                    "type": "string",
                    "description": "The full patch text describing add, update, and delete operations"
                }
            },
            "required": ["patchText"]
        })
    }

    fn execute<'a>(&'a self, input: Value, ctx: &'a ToolContext) -> ToolFuture<'a> {
        let directory = ctx.directory.clone();
        Box::pin(async move {
            match tokio::task::spawn_blocking(move || run_patch(&input, &directory)).await {
                Ok(result) => result,
                Err(error) => Err(ToolError::new(format!("Tool task failed: {error}"))),
            }
        })
    }
}

struct UpdateHunk {
    old_start: Option<usize>,
    context: Option<String>,
    old_lines: Vec<String>,
    new_lines: Vec<String>,
    end_of_file: bool,
    old_no_newline: bool,
    new_no_newline: bool,
    additions: usize,
    deletions: usize,
}

enum FileAction {
    Add { content: String },
    Delete { deletions: usize },
    Update { hunks: Vec<UpdateHunk> },
}

struct PatchOperation {
    path: String,
    action: FileAction,
    move_path: Option<String>,
}

enum FilePlan {
    Write(String),
    Delete,
}

struct HunkHeader {
    old_start: usize,
    old_count: usize,
    new_count: usize,
}

#[derive(Clone, Copy)]
enum BodyKind {
    Context,
    Removed,
    Added,
}

fn run_patch(input: &Value, directory: &Path) -> Result<ToolOutput, ToolError> {
    let raw = match input.get("patchText").or_else(|| input.get("patch")) {
        Some(Value::String(value)) => value.clone(),
        Some(_) => return Err(ToolError::new("Argument \"patchText\" must be a string")),
        None => return Err(ToolError::new("Missing required argument: patchText")),
    };
    let text = raw.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        return Err(ToolError::new("patchText is required"));
    }
    let first_line = text.lines().next().unwrap_or("").trim();
    let operations = if first_line == "*** Begin Patch" {
        parse_apply_patch(text)?
    } else if text
        .lines()
        .any(|line| line.starts_with("@@") || line.starts_with("--- "))
    {
        parse_unified(text)?
    } else {
        return Err(ToolError::new(
            "Unrecognized patch format: expected '*** Begin Patch' ... '*** End Patch' or a unified diff with '--- ' / '+++ ' headers",
        ));
    };
    if operations.is_empty() {
        return Err(ToolError::new("patch rejected: empty patch"));
    }

    let mut cache: HashMap<PathBuf, Option<String>> = HashMap::new();
    let mut plans: Vec<(PathBuf, FilePlan)> = Vec::new();
    let mut summaries: Vec<Value> = Vec::new();
    let mut summary_lines: Vec<String> = Vec::new();

    for operation in operations {
        let PatchOperation {
            path,
            action,
            move_path,
        } = operation;
        let full = resolve_path(directory, &path);
        let (action_name, display_path, additions, deletions) = match action {
            FileAction::Add { content } => {
                let additions = split_file_lines(&content).0.len();
                cache.insert(full.clone(), Some(content.clone()));
                set_plan(&mut plans, &full, FilePlan::Write(content));
                ("add".to_string(), path.clone(), additions, 0usize)
            }
            FileAction::Delete { deletions } => {
                let current = read_current(&full, &mut cache)?;
                let Some(content) = current else {
                    return Err(ToolError::new(format!(
                        "Failed to delete {path}: file does not exist"
                    )));
                };
                let deletions = if deletions > 0 {
                    deletions
                } else {
                    split_file_lines(&content).0.len()
                };
                cache.insert(full.clone(), None);
                set_plan(&mut plans, &full, FilePlan::Delete);
                ("delete".to_string(), path.clone(), 0usize, deletions)
            }
            FileAction::Update { hunks } => {
                let current = read_current(&full, &mut cache)?;
                let Some(source) = current else {
                    return Err(ToolError::new(format!(
                        "Failed to read file to update {path}: file does not exist"
                    )));
                };
                let (updated, additions, deletions) = apply_update_hunks(&path, &source, &hunks)?;
                if let Some(destination) = move_path {
                    let moved = resolve_path(directory, &destination);
                    cache.insert(full.clone(), None);
                    cache.insert(moved.clone(), Some(updated.clone()));
                    if moved != full {
                        set_plan(&mut plans, &full, FilePlan::Delete);
                    }
                    set_plan(&mut plans, &moved, FilePlan::Write(updated));
                    ("update".to_string(), destination, additions, deletions)
                } else {
                    cache.insert(full.clone(), Some(updated.clone()));
                    set_plan(&mut plans, &full, FilePlan::Write(updated));
                    ("update".to_string(), path.clone(), additions, deletions)
                }
            }
        };
        summary_lines.push(match action_name.as_str() {
            "add" => format!("Added {display_path}"),
            "delete" => format!("Deleted {display_path}"),
            _ => format!("Updated {display_path}"),
        });
        summaries.push(json!({
            "path": display_path,
            "action": action_name,
            "additions": additions,
            "deletions": deletions,
        }));
    }

    for (full, plan) in plans {
        match plan {
            FilePlan::Write(content) => {
                write_file_atomic(&full, &content).map_err(|error| {
                    ToolError::new(format!("Unable to write {}: {error}", full.display()))
                })?;
            }
            FilePlan::Delete => match fs::remove_file(&full) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(ToolError::new(format!(
                        "Unable to delete {}: {error}",
                        full.display()
                    )));
                }
            },
        }
    }

    let content = truncate_utf8(&summary_lines.join("\n"), MAX_OUTPUT_BYTES);
    Ok(ToolOutput::text(content).with_metadata(json!({ "files": summaries })))
}

fn set_plan(plans: &mut Vec<(PathBuf, FilePlan)>, path: &Path, plan: FilePlan) {
    if let Some(entry) = plans.iter_mut().find(|(existing, _)| existing == path) {
        entry.1 = plan;
    } else {
        plans.push((path.to_path_buf(), plan));
    }
}

fn read_current(
    path: &Path,
    cache: &mut HashMap<PathBuf, Option<String>>,
) -> Result<Option<String>, ToolError> {
    if let Some(value) = cache.get(path) {
        return Ok(value.clone());
    }
    let value = read_existing_text(path)?;
    cache.insert(path.to_path_buf(), value.clone());
    Ok(value)
}

fn read_existing_text(path: &Path) -> Result<Option<String>, ToolError> {
    match fs::metadata(path) {
        Ok(metadata) => {
            if metadata.is_dir() {
                return Err(ToolError::new(format!(
                    "Path is a directory, not a file: {}",
                    path.display()
                )));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(ToolError::new(format!(
                "Unable to read {}: {error}",
                path.display()
            )));
        }
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(ToolError::new(format!(
                "Unable to read {}: {error}",
                path.display()
            )));
        }
    };
    match String::from_utf8(bytes) {
        Ok(text) => Ok(Some(text)),
        Err(_) => Err(ToolError::new(format!(
            "Unable to read {}: file is not valid UTF-8",
            path.display()
        ))),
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

fn parse_diff_path(raw: &str) -> Option<String> {
    let trimmed = raw.split('\t').next().unwrap_or(raw).trim();
    if trimmed.is_empty() || trimmed == "/dev/null" {
        return None;
    }
    let path = trimmed
        .strip_prefix("a/")
        .or_else(|| trimmed.strip_prefix("b/"))
        .unwrap_or(trimmed);
    if path.is_empty() {
        None
    } else {
        Some(path.to_string())
    }
}

fn parse_range(part: &str, sign: char, line_no: usize) -> Result<(usize, usize), ToolError> {
    let body = part.strip_prefix(sign).ok_or_else(|| {
        ToolError::new(format!(
            "Invalid hunk header at line {line_no}: expected range starting with '{sign}'"
        ))
    })?;
    let mut pieces = body.split(',');
    let start_raw = pieces.next().unwrap_or("");
    let start = start_raw.parse::<usize>().map_err(|_| {
        ToolError::new(format!(
            "Invalid hunk header at line {line_no}: invalid line number '{start_raw}'"
        ))
    })?;
    let count = match pieces.next() {
        Some(value) => value.parse::<usize>().map_err(|_| {
            ToolError::new(format!(
                "Invalid hunk header at line {line_no}: invalid line count '{value}'"
            ))
        })?,
        None => 1,
    };
    Ok((start, count))
}

fn parse_hunk_header(line: &str, line_no: usize) -> Result<HunkHeader, ToolError> {
    let rest = line
        .strip_prefix("@@")
        .ok_or_else(|| ToolError::new(format!("Invalid hunk header at line {line_no}: {line}")))?;
    let close = rest
        .find("@@")
        .ok_or_else(|| ToolError::new(format!("Invalid hunk header at line {line_no}: {line}")))?;
    let ranges = rest[..close].trim();
    let mut parts = ranges.split_whitespace();
    let old_part = parts.next().ok_or_else(|| {
        ToolError::new(format!(
            "Invalid hunk header at line {line_no}: missing old range"
        ))
    })?;
    let new_part = parts.next().ok_or_else(|| {
        ToolError::new(format!(
            "Invalid hunk header at line {line_no}: missing new range"
        ))
    })?;
    let (old_start, old_count) = parse_range(old_part, '-', line_no)?;
    let (_, new_count) = parse_range(new_part, '+', line_no)?;
    Ok(HunkHeader {
        old_start,
        old_count,
        new_count,
    })
}

fn parse_unified(text: &str) -> Result<Vec<PatchOperation>, ToolError> {
    let lines: Vec<&str> = text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let len = lines.len();
    let mut operations = Vec::new();
    let mut index = 0usize;

    while index < len {
        let line = lines[index];
        if !line.starts_with("--- ") {
            if line.starts_with("@@") {
                return Err(ToolError::new(format!(
                    "Invalid patch at line {}: hunk header has no preceding '--- ' / '+++ ' file header",
                    index + 1
                )));
            }
            index += 1;
            continue;
        }
        if index + 1 >= len || !lines[index + 1].starts_with("+++ ") {
            return Err(ToolError::new(format!(
                "Invalid patch at line {}: expected '+++ <path>' after '--- <path>'",
                index + 1
            )));
        }
        let old_path = parse_diff_path(&line[4..]);
        let new_path = parse_diff_path(&lines[index + 1][4..]);
        let is_add = old_path.is_none();
        let is_delete = new_path.is_none();
        if is_add && is_delete {
            return Err(ToolError::new(format!(
                "Invalid patch at line {}: both old and new paths are /dev/null",
                index + 1
            )));
        }
        let path = new_path.or(old_path).ok_or_else(|| {
            ToolError::new(format!(
                "Invalid patch at line {}: missing file path",
                index + 1
            ))
        })?;
        index += 2;
        let mut hunks: Vec<UpdateHunk> = Vec::new();

        loop {
            if index >= len {
                break;
            }
            let current = lines[index];
            if current.starts_with("--- ")
                && index + 1 < len
                && lines[index + 1].starts_with("+++ ")
            {
                break;
            }
            if current.starts_with("@@") && (current == "@@" || current.starts_with("@@ ")) {
                let header_line_no = index + 1;
                let header = parse_hunk_header(current, header_line_no)?;
                index += 1;
                let mut hunk = UpdateHunk {
                    old_start: Some(header.old_start),
                    context: None,
                    old_lines: Vec::new(),
                    new_lines: Vec::new(),
                    end_of_file: false,
                    old_no_newline: false,
                    new_no_newline: false,
                    additions: 0,
                    deletions: 0,
                };
                let mut last_kind: Option<BodyKind> = None;
                let mut consumed_old = 0usize;
                let mut consumed_new = 0usize;
                while index < len {
                    let body_line = lines[index];
                    if body_line.starts_with("@@")
                        && (body_line == "@@" || body_line.starts_with("@@ "))
                    {
                        break;
                    }
                    if body_line.starts_with("--- ")
                        && index + 1 < len
                        && lines[index + 1].starts_with("+++ ")
                    {
                        break;
                    }
                    if body_line.starts_with('\\') {
                        match last_kind {
                            Some(BodyKind::Removed) => hunk.old_no_newline = true,
                            Some(BodyKind::Added) => hunk.new_no_newline = true,
                            Some(BodyKind::Context) => {
                                hunk.old_no_newline = true;
                                hunk.new_no_newline = true;
                            }
                            None => {}
                        }
                        index += 1;
                        continue;
                    }
                    if consumed_old >= header.old_count && consumed_new >= header.new_count {
                        break;
                    }
                    if body_line.is_empty() {
                        hunk.old_lines.push(String::new());
                        hunk.new_lines.push(String::new());
                        consumed_old += 1;
                        consumed_new += 1;
                        last_kind = Some(BodyKind::Context);
                        index += 1;
                        continue;
                    }
                    if let Some(rest) = body_line.strip_prefix(' ') {
                        hunk.old_lines.push(rest.to_string());
                        hunk.new_lines.push(rest.to_string());
                        consumed_old += 1;
                        consumed_new += 1;
                        last_kind = Some(BodyKind::Context);
                        index += 1;
                        continue;
                    }
                    if let Some(rest) = body_line.strip_prefix('-') {
                        hunk.old_lines.push(rest.to_string());
                        hunk.deletions += 1;
                        consumed_old += 1;
                        last_kind = Some(BodyKind::Removed);
                        index += 1;
                        continue;
                    }
                    if let Some(rest) = body_line.strip_prefix('+') {
                        hunk.new_lines.push(rest.to_string());
                        hunk.additions += 1;
                        consumed_new += 1;
                        last_kind = Some(BodyKind::Added);
                        index += 1;
                        continue;
                    }
                    return Err(ToolError::new(format!(
                        "Invalid patch at line {}: unexpected line in hunk: '{body_line}'",
                        index + 1
                    )));
                }
                if consumed_old != header.old_count || consumed_new != header.new_count {
                    return Err(ToolError::new(format!(
                        "Invalid hunk at line {header_line_no}: expected {} old and {} new lines, found {} old and {} new lines",
                        header.old_count, header.new_count, consumed_old, consumed_new
                    )));
                }
                hunks.push(hunk);
                continue;
            }
            if is_git_header(current) || current.trim().is_empty() {
                index += 1;
                continue;
            }
            break;
        }

        if is_add {
            let mut content_lines: Vec<String> = Vec::new();
            let mut no_newline = false;
            for hunk in &hunks {
                if hunk.new_no_newline {
                    no_newline = true;
                }
                content_lines.extend(hunk.new_lines.iter().cloned());
            }
            let mut content = content_lines.join("\n");
            if !content_lines.is_empty() && !no_newline {
                content.push('\n');
            }
            operations.push(PatchOperation {
                path,
                action: FileAction::Add { content },
                move_path: None,
            });
        } else if is_delete {
            let deletions: usize = hunks.iter().map(|hunk| hunk.deletions).sum();
            operations.push(PatchOperation {
                path,
                action: FileAction::Delete { deletions },
                move_path: None,
            });
        } else {
            if hunks.is_empty() {
                return Err(ToolError::new(format!(
                    "Invalid patch for {path}: no hunks found"
                )));
            }
            operations.push(PatchOperation {
                path,
                action: FileAction::Update { hunks },
                move_path: None,
            });
        }
    }

    if operations.is_empty() {
        return Err(ToolError::new("patch rejected: empty patch"));
    }
    Ok(operations)
}

fn is_git_header(line: &str) -> bool {
    line.starts_with("diff --git")
        || line.starts_with("index ")
        || line.starts_with("new file mode")
        || line.starts_with("deleted file mode")
        || line.starts_with("similarity index")
        || line.starts_with("dissimilarity index")
        || line.starts_with("rename from")
        || line.starts_with("rename to")
        || line.starts_with("old mode")
        || line.starts_with("new mode")
        || line.starts_with('\\')
}

fn is_apply_boundary(line: &str) -> bool {
    line == "*** End Patch"
        || line.starts_with("*** Add File: ")
        || line.starts_with("*** Delete File: ")
        || line.starts_with("*** Update File: ")
}

fn parse_apply_patch(text: &str) -> Result<Vec<PatchOperation>, ToolError> {
    let lines: Vec<&str> = text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    if lines.len() < 2 {
        return Err(ToolError::new(
            "The first line of the patch must be '*** Begin Patch'",
        ));
    }
    let first = lines.first().map(|line| line.trim()).unwrap_or("");
    let last = lines.last().map(|line| line.trim()).unwrap_or("");
    if first != "*** Begin Patch" {
        return Err(ToolError::new(
            "The first line of the patch must be '*** Begin Patch'",
        ));
    }
    if last != "*** End Patch" {
        return Err(ToolError::new(
            "The last line of the patch must be '*** End Patch'",
        ));
    }
    let end = lines.len() - 1;
    let mut operations: Vec<PatchOperation> = Vec::new();
    let mut index = 1usize;

    while index < end {
        let raw = lines[index];
        let header = raw.trim();
        if index == 1
            && header.starts_with("*** Environment ID:")
            && !header
                .strip_prefix("*** Environment ID:")
                .unwrap_or("")
                .trim()
                .is_empty()
        {
            index += 1;
            continue;
        }
        if header.is_empty() {
            index += 1;
            continue;
        }
        if let Some(path) = header.strip_prefix("*** Add File: ") {
            let path = path.trim().to_string();
            if path.is_empty() {
                return Err(ToolError::new("Add File path must not be empty"));
            }
            let mut content = String::new();
            index += 1;
            while index < end && !is_apply_boundary(lines[index].trim()) {
                let body = lines[index];
                let Some(rest) = body.strip_prefix('+') else {
                    return Err(ToolError::new(format!(
                        "Invalid Add File line for '{path}': expected a line starting with '+', got '{}'",
                        body.trim()
                    )));
                };
                content.push_str(rest);
                content.push('\n');
                index += 1;
            }
            operations.push(PatchOperation {
                path,
                action: FileAction::Add { content },
                move_path: None,
            });
            continue;
        }
        if let Some(path) = header.strip_prefix("*** Delete File: ") {
            let path = path.trim().to_string();
            if path.is_empty() {
                return Err(ToolError::new("Delete File path must not be empty"));
            }
            index += 1;
            if index < end {
                let next = lines[index].trim();
                if !is_apply_boundary(next) {
                    return Err(ToolError::new(format!(
                        "Unexpected line after Delete File '{path}': '{next}'. Delete hunks do not contain body lines"
                    )));
                }
            }
            operations.push(PatchOperation {
                path,
                action: FileAction::Delete { deletions: 0 },
                move_path: None,
            });
            continue;
        }
        if let Some(path) = header.strip_prefix("*** Update File: ") {
            let path = path.trim().to_string();
            if path.is_empty() {
                return Err(ToolError::new("Update File path must not be empty"));
            }
            index += 1;
            while index < end && lines[index].trim_end() == "*** End of File" {
                index += 1;
            }
            let mut move_path: Option<String> = None;
            if index < end {
                let maybe_move = lines[index].trim_end();
                if maybe_move == "*** Move to:" || maybe_move.starts_with("*** Move to: ") {
                    let destination = maybe_move
                        .strip_prefix("*** Move to:")
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if destination.is_empty() {
                        return Err(ToolError::new(format!(
                            "Move destination for '{path}' must not be empty"
                        )));
                    }
                    move_path = Some(destination);
                    index += 1;
                }
            }
            let mut hunks: Vec<UpdateHunk> = Vec::new();
            let mut after_end_of_file = false;
            while index < end {
                let raw_body = lines[index];
                let update_line = raw_body.trim_end();
                if after_end_of_file {
                    if update_line.is_empty() {
                        index += 1;
                        continue;
                    }
                    if update_line == "@@" || update_line.starts_with("@@ ") {
                        after_end_of_file = false;
                    } else if is_apply_boundary(update_line) {
                        break;
                    } else {
                        return Err(ToolError::new(format!(
                            "Expected update hunk to start with a @@ context marker, got: '{raw_body}'"
                        )));
                    }
                }
                if update_line == "*** End of File" {
                    if let Some(previous) = hunks.last_mut() {
                        if previous.old_lines.is_empty() && previous.new_lines.is_empty() {
                            return Err(ToolError::new("Update hunk does not contain any lines"));
                        }
                        previous.end_of_file = true;
                        after_end_of_file = true;
                    }
                    index += 1;
                    continue;
                }
                if is_apply_boundary(update_line) {
                    break;
                }
                if update_line == "@@" || update_line.starts_with("@@ ") {
                    if let Some(previous) = hunks.last() {
                        if previous.old_lines.is_empty() && previous.new_lines.is_empty() {
                            return Err(ToolError::new(format!(
                                "Unexpected line found in update hunk: '{raw_body}'. Every line should start with ' ' (context line), '+' (added line), or '-' (removed line)"
                            )));
                        }
                    }
                    let context = update_line
                        .strip_prefix("@@ ")
                        .map(|value| value.to_string());
                    hunks.push(UpdateHunk {
                        old_start: None,
                        context,
                        old_lines: Vec::new(),
                        new_lines: Vec::new(),
                        end_of_file: false,
                        old_no_newline: false,
                        new_no_newline: false,
                        additions: 0,
                        deletions: 0,
                    });
                    index += 1;
                    continue;
                }
                if hunks.is_empty() {
                    hunks.push(UpdateHunk {
                        old_start: None,
                        context: None,
                        old_lines: Vec::new(),
                        new_lines: Vec::new(),
                        end_of_file: false,
                        old_no_newline: false,
                        new_no_newline: false,
                        additions: 0,
                        deletions: 0,
                    });
                }
                let Some(hunk) = hunks.last_mut() else {
                    return Err(ToolError::new("Update hunk state is invalid"));
                };
                if raw_body.is_empty() {
                    hunk.old_lines.push(String::new());
                    hunk.new_lines.push(String::new());
                    index += 1;
                    continue;
                }
                if let Some(rest) = raw_body.strip_prefix(' ') {
                    hunk.old_lines.push(rest.to_string());
                    hunk.new_lines.push(rest.to_string());
                    index += 1;
                    continue;
                }
                if let Some(rest) = raw_body.strip_prefix('-') {
                    hunk.old_lines.push(rest.to_string());
                    hunk.deletions += 1;
                    index += 1;
                    continue;
                }
                if let Some(rest) = raw_body.strip_prefix('+') {
                    hunk.new_lines.push(rest.to_string());
                    hunk.additions += 1;
                    index += 1;
                    continue;
                }
                let populated = !hunk.old_lines.is_empty() || !hunk.new_lines.is_empty();
                if populated {
                    return Err(ToolError::new(format!(
                        "Expected update hunk to start with a @@ context marker, got: '{raw_body}'"
                    )));
                }
                return Err(ToolError::new(format!(
                    "Unexpected line found in update hunk: '{raw_body}'. Every line should start with ' ' (context line), '+' (added line), or '-' (removed line)"
                )));
            }
            if hunks.is_empty() {
                return Err(ToolError::new(format!(
                    "Update file hunk for path '{path}' is empty"
                )));
            }
            if let Some(previous) = hunks.last() {
                if previous.old_lines.is_empty() && previous.new_lines.is_empty() {
                    return Err(ToolError::new("Update hunk does not contain any lines"));
                }
            }
            operations.push(PatchOperation {
                path,
                action: FileAction::Update { hunks },
                move_path,
            });
            continue;
        }
        return Err(ToolError::new(format!(
            "Invalid hunk at line {}: '{header}' is not a valid hunk header. Valid hunk headers: '*** Add File: {{path}}', '*** Delete File: {{path}}', '*** Update File: {{path}}'",
            index + 1
        )));
    }

    Ok(operations)
}

fn split_file_lines(content: &str) -> (Vec<String>, bool) {
    if content.is_empty() {
        return (Vec::new(), false);
    }
    let ended = content.ends_with('\n');
    let body = if ended {
        &content[..content.len() - 1]
    } else {
        content
    };
    let lines = body
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
        .collect();
    (lines, ended)
}

fn find_block(lines: &[String], pattern: &[String], start: usize, end_only: bool) -> Option<usize> {
    if pattern.is_empty() || pattern.len() > lines.len() {
        return None;
    }
    if end_only {
        let offset = lines.len() - pattern.len();
        if offset < start {
            return None;
        }
        return if lines[offset..]
            .iter()
            .zip(pattern.iter())
            .all(|(left, right)| left == right)
        {
            Some(offset)
        } else {
            None
        };
    }
    if start > lines.len() - pattern.len() {
        return None;
    }
    for offset in start..=(lines.len() - pattern.len()) {
        if lines[offset..offset + pattern.len()]
            .iter()
            .zip(pattern.iter())
            .all(|(left, right)| left == right)
        {
            return Some(offset);
        }
    }
    None
}

fn apply_update_hunks(
    path: &str,
    source: &str,
    hunks: &[UpdateHunk],
) -> Result<(String, usize, usize), ToolError> {
    let (mut lines, old_ended) = split_file_lines(source);
    let mut cursor = 0usize;
    let mut additions = 0usize;
    let mut deletions = 0usize;
    let mut force_no_newline = false;
    let mut force_newline = false;

    for (hunk_index, hunk) in hunks.iter().enumerate() {
        additions += hunk.additions;
        deletions += hunk.deletions;
        if hunk.new_no_newline {
            force_no_newline = true;
        }
        if hunk.old_no_newline && !hunk.new_no_newline {
            force_newline = true;
        }
        if let Some(context) = &hunk.context {
            let pattern = [context.clone()];
            match find_block(&lines, &pattern, cursor, false) {
                Some(position) => cursor = position + 1,
                None => {
                    return Err(ToolError::new(format!(
                        "Failed to apply patch to {path} at hunk {}: failed to find context '{context}'",
                        hunk_index + 1
                    )));
                }
            }
        }
        if hunk.old_lines.is_empty() {
            let insert_at = match hunk.old_start {
                Some(start) => start.min(lines.len()).max(cursor.min(lines.len())),
                None => lines.len(),
            };
            lines.splice(insert_at..insert_at, hunk.new_lines.iter().cloned());
            cursor = insert_at + hunk.new_lines.len();
            continue;
        }
        let mut old_pattern: &[String] = &hunk.old_lines;
        let mut new_pattern: &[String] = &hunk.new_lines;
        let mut found = find_block(&lines, old_pattern, cursor, hunk.end_of_file);
        if found.is_none()
            && old_pattern
                .last()
                .map(|line| line.is_empty())
                .unwrap_or(false)
        {
            let trimmed_old = &old_pattern[..old_pattern.len() - 1];
            let trimmed_new = if new_pattern
                .last()
                .map(|line| line.is_empty())
                .unwrap_or(false)
            {
                &new_pattern[..new_pattern.len() - 1]
            } else {
                new_pattern
            };
            if let Some(position) = find_block(&lines, trimmed_old, cursor, hunk.end_of_file) {
                found = Some(position);
                old_pattern = trimmed_old;
                new_pattern = trimmed_new;
            }
        }
        let Some(position) = found else {
            return Err(ToolError::new(format!(
                "Failed to apply patch to {path} at hunk {}: expected lines were not found:\n{}",
                hunk_index + 1,
                hunk.old_lines.join("\n")
            )));
        };
        lines.splice(
            position..position + old_pattern.len(),
            new_pattern.iter().cloned(),
        );
        cursor = position + new_pattern.len();
    }

    let mut result = lines.join("\n");
    let ended = if force_no_newline {
        false
    } else if force_newline {
        true
    } else {
        old_ended
    };
    if ended && !lines.is_empty() {
        result.push('\n');
    }
    Ok((result, additions, deletions))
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
    async fn patch_updates_single_and_multiple_hunks() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("hello.txt");
        fs::write(&file, "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n").unwrap();
        let map = registry();
        let ctx = context(dir.path());

        let output = tool(&map, "patch")
            .execute(
                json!({
                    "patchText": "--- a/hello.txt\n+++ b/hello.txt\n@@ -1,2 +1,2 @@\n one\n-two\n+TWO\n"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(output.content, "Updated hello.txt");
        let metadata = output.metadata.unwrap();
        assert_eq!(metadata["files"][0]["path"], "hello.txt");
        assert_eq!(metadata["files"][0]["action"], "update");
        assert_eq!(metadata["files"][0]["additions"], 1);
        assert_eq!(metadata["files"][0]["deletions"], 1);
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "one\nTWO\nthree\nfour\nfive\nsix\nseven\neight\n"
        );

        let multi = tool(&map, "patch")
            .execute(
                json!({
                    "patchText": "--- a/hello.txt\n+++ b/hello.txt\n@@ -1,2 +1,2 @@\n one\n-TWO\n+two\n@@ -6,2 +6,2 @@\n six\n-seven\n+SEVEN\n"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(multi.content.contains("Updated hello.txt"));
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "one\ntwo\nthree\nfour\nfive\nsix\nSEVEN\neight\n"
        );
        let metadata = multi.metadata.unwrap();
        assert_eq!(metadata["files"][0]["additions"], 2);
        assert_eq!(metadata["files"][0]["deletions"], 2);
    }

    #[tokio::test]
    async fn patch_adds_and_deletes_files() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("remove.txt"), "a\nb\n").unwrap();
        let map = registry();
        let ctx = context(dir.path());

        let added = tool(&map, "patch")
            .execute(
                json!({
                    "patchText": "--- /dev/null\n+++ b/nested/new.txt\n@@ -0,0 +1,2 @@\n+first\n+second\n"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(added.content, "Added nested/new.txt");
        assert_eq!(
            fs::read_to_string(dir.path().join("nested/new.txt")).unwrap(),
            "first\nsecond\n"
        );
        assert_eq!(added.metadata.unwrap()["files"][0]["action"], "add");

        let deleted = tool(&map, "patch")
            .execute(
                json!({
                    "patchText": "--- a/remove.txt\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-a\n-b\n"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(deleted.content, "Deleted remove.txt");
        assert!(!dir.path().join("remove.txt").exists());
        let metadata = deleted.metadata.unwrap();
        assert_eq!(metadata["files"][0]["action"], "delete");
        assert_eq!(metadata["files"][0]["deletions"], 2);
    }

    #[tokio::test]
    async fn patch_failure_leaves_files_untouched() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("keep.txt");
        fs::write(&file, "alpha\nbeta\n").unwrap();
        let map = registry();
        let ctx = context(dir.path());

        let error = tool(&map, "patch")
            .execute(
                json!({
                    "patchText": "--- a/keep.txt\n+++ b/keep.txt\n@@ -1,2 +1,2 @@\n alpha\n-gamma\n+delta\n"
                }),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(error.message.contains("keep.txt"));
        assert!(error.message.contains("hunk 1"));
        assert_eq!(fs::read_to_string(&file).unwrap(), "alpha\nbeta\n");
    }

    #[tokio::test]
    async fn patch_preserves_missing_final_newline() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("no-newline.txt");
        fs::write(&file, "a").unwrap();
        let map = registry();
        let ctx = context(dir.path());
        tool(&map, "patch")
            .execute(
                json!({
                    "patchText": "--- a/no-newline.txt\n+++ b/no-newline.txt\n@@ -1 +1 @@\n-a\n\\ No newline at end of file\n+b\n\\ No newline at end of file\n"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "b");
    }

    #[tokio::test]
    async fn patch_supports_apply_patch_format() {
        let dir = tempdir().unwrap();
        let map = registry();
        let ctx = context(dir.path());
        let patch = "*** Begin Patch\n*** Add File: a.txt\n+hello\n*** Update File: a.txt\n@@\n-hello\n+hi\n*** Add File: b.txt\n+bye\n*** Delete File: b.txt\n*** Update File: a.txt\n*** Move to: renamed.txt\n@@\n-hi\n+done\n*** End Patch";

        let output = tool(&map, "patch")
            .execute(json!({ "patchText": patch }), &ctx)
            .await
            .unwrap();
        assert!(output.content.contains("Updated renamed.txt"));
        assert!(!dir.path().join("a.txt").exists());
        assert_eq!(
            fs::read_to_string(dir.path().join("renamed.txt")).unwrap(),
            "done\n"
        );
        assert_eq!(
            output.metadata.unwrap()["files"].as_array().unwrap().len(),
            5
        );
    }

    #[tokio::test]
    async fn patch_reports_bad_format_and_missing_args() {
        let dir = tempdir().unwrap();
        let map = registry();
        let ctx = context(dir.path());
        let missing = tool(&map, "patch")
            .execute(json!({}), &ctx)
            .await
            .unwrap_err();
        assert!(missing.message.contains("patchText"));
        let bad = tool(&map, "patch")
            .execute(json!({ "patchText": "not a patch" }), &ctx)
            .await
            .unwrap_err();
        assert!(bad.message.contains("Unrecognized patch format"));
    }
}
