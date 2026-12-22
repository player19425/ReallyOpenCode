//! Skill discovery and loading for the native server.
//!
//! Mirrors OpenCode's directory-based skills: each skill is a folder with a `SKILL.md`
//! manifest (YAML-ish frontmatter plus markdown body), discovered from project `.opencode`
//! and compatibility `.claude`/`.agents` roots, global config roots, and configured paths.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use anyhow::{Context, anyhow, bail};
use serde_json::{Map, Value};

use crate::config::ConfigService;

const MAX_SCAN_DEPTH: usize = 6;

#[derive(Debug, Clone)]
pub struct Skill {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub autoinvoke: Option<bool>,
    /// Absolute path to the skill's `SKILL.md` (or top-level markdown manifest).
    pub path: PathBuf,
    /// Skill folder used as the base for relative file reads.
    pub directory: PathBuf,
    /// Markdown body with frontmatter stripped.
    pub content: String,
    pub license: Option<String>,
    pub compatibility: Option<String>,
    pub metadata: BTreeMap<String, Value>,
}

#[derive(Clone)]
pub struct SkillsService {
    skills: Arc<RwLock<Vec<Skill>>>,
}

impl SkillsService {
    /// Scan global + project skill directories for the given project directory.
    pub fn load(directory: &Path) -> anyhow::Result<Self> {
        let skills = load_all(directory);
        Ok(Self {
            skills: Arc::new(RwLock::new(skills)),
        })
    }

    /// Rescan all skill sources for the given project directory and swap the loaded list.
    pub fn reload(&self, directory: &Path) -> anyhow::Result<()> {
        let skills = load_all(directory);
        let mut guard = match self.skills.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = skills;
        Ok(())
    }

    /// Wire `Skill.Info` JSON objects for GET /api/skill `data`.
    pub fn list(&self) -> Vec<Value> {
        self.snapshot().iter().map(skill_to_json).collect()
    }

    /// Look up a skill by id or name.
    pub fn get(&self, id: &str) -> Option<Skill> {
        let skills = self.snapshot();
        if let Some(skill) = skills.iter().find(|skill| skill.id == id) {
            return Some(skill.clone());
        }
        if let Some(skill) = skills.iter().find(|skill| skill.name == id) {
            return Some(skill.clone());
        }
        skills
            .iter()
            .find(|skill| skill.id.eq_ignore_ascii_case(id) || skill.name.eq_ignore_ascii_case(id))
            .cloned()
    }

    /// Full SKILL.md body (frontmatter stripped) for prompt injection or file reads.
    pub fn body(&self, id: &str) -> Option<String> {
        self.get(id).map(|skill| skill.content)
    }

    /// Read one relative file within a skill's directory (path traversal guarded). Err if missing/outside.
    pub fn read_file(&self, id: &str, relative_path: &str) -> anyhow::Result<Vec<u8>> {
        let skill = self
            .get(id)
            .ok_or_else(|| anyhow!("skill not found: {id}"))?;

        if relative_path == "SKILL.md" {
            return Ok(skill.content.into_bytes());
        }
        if !is_safe_relative_path(relative_path) {
            bail!("invalid skill file path: {relative_path}");
        }

        let base = std::fs::canonicalize(&skill.directory).with_context(|| {
            format!("skill directory unavailable: {}", skill.directory.display())
        })?;
        let candidate = base.join(relative_path);
        let target = std::fs::canonicalize(&candidate)
            .with_context(|| format!("skill file not found: {relative_path}"))?;
        if target == base || !target.starts_with(&base) {
            bail!("skill file is outside the skill directory: {relative_path}");
        }
        let metadata = std::fs::metadata(&target)
            .with_context(|| format!("skill file unavailable: {relative_path}"))?;
        if !metadata.is_file() {
            bail!("skill path is not a file: {relative_path}");
        }
        std::fs::read(&target)
            .with_context(|| format!("failed to read skill file: {relative_path}"))
    }

    /// Short system-prompt section listing available skills (name + description), empty if none.
    pub fn prompt_section(&self) -> String {
        let mut skills: Vec<Skill> = self
            .snapshot()
            .into_iter()
            .filter(|skill| skill.autoinvoke != Some(false))
            .filter(|skill| {
                skill
                    .description
                    .as_deref()
                    .map(|description| !description.trim().is_empty())
                    .unwrap_or(false)
            })
            .collect();
        if skills.is_empty() {
            return String::new();
        }
        skills.sort_by(|a, b| a.id.cmp(&b.id));

        let mut out = String::from("## Available Skills\n");
        out.push_str(
            "Use the `skill` tool to load a skill when a task matches its description. \
             Supporting files can be read from the skill's directory.\n\n",
        );
        for skill in skills {
            let description = skill.description.as_deref().unwrap_or("").trim();
            out.push_str(&format!(
                "- **{}** (`{}`): {} (directory: `{}`)\n",
                skill.name,
                skill.id,
                description,
                skill.directory.display()
            ));
        }
        out
    }

    fn snapshot(&self) -> Vec<Skill> {
        match self.skills.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }
}

fn load_all(directory: &Path) -> Vec<Skill> {
    let config = ConfigService::load(directory)
        .ok()
        .map(|service| service.config());
    let roots = collect_roots(directory, config.as_ref());
    discover_from_roots(&roots)
}

fn collect_roots(directory: &Path, config: Option<&Value>) -> Vec<PathBuf> {
    let mut roots = Vec::new();

    // Global roots (lowest precedence).
    if let Some(global) = global_config_dir() {
        roots.push(global.join("skill"));
        roots.push(global.join("skills"));
    }
    if let Some(home) = home_dir() {
        roots.push(home.join(".claude").join("skills"));
        roots.push(home.join(".agents").join("skills"));
    }

    // Explicit paths from `skills` / legacy `skill` config values, best effort.
    if let Some(config) = config {
        for key in ["skills", "skill"] {
            if let Some(value) = config.get(key) {
                roots.extend(config_paths(value, directory));
            }
        }
    }

    // Project compatibility roots, then native OpenCode roots (highest precedence).
    roots.push(directory.join(".claude").join("skills"));
    roots.push(directory.join(".agents").join("skills"));
    roots.push(directory.join(".opencode").join("skill"));
    roots.push(directory.join(".opencode").join("skills"));

    dedupe_roots(roots)
}

fn dedupe_roots(roots: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for root in roots {
        if seen.insert(root.clone()) {
            out.push(root);
        }
    }
    out
}

fn discover_from_roots(roots: &[PathBuf]) -> Vec<Skill> {
    let mut skills: Vec<Skill> = Vec::new();
    for root in roots {
        let metadata = match std::fs::metadata(root) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if metadata.is_file() {
            let root_dir = root.parent().unwrap_or(root);
            if let Some(skill) = load_skill_file(root, root_dir) {
                insert_skill(&mut skills, skill);
            }
            continue;
        }
        if !metadata.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        scan_root(root, 0, &mut files);
        files.sort();
        for file in files {
            if let Some(skill) = load_skill_file(&file, root) {
                insert_skill(&mut skills, skill);
            }
        }
    }
    skills.sort_by(|a, b| a.id.cmp(&b.id));
    skills
}

fn insert_skill(skills: &mut Vec<Skill>, skill: Skill) {
    // Later (more specific) roots override earlier ones by id or display name.
    skills.retain(|existing| existing.id != skill.id && existing.name != skill.name);
    skills.push(skill);
}

fn scan_root(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if name_text.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        let resolved = if file_type.is_symlink() {
            match std::fs::metadata(&path) {
                Ok(metadata) => metadata.file_type(),
                Err(_) => continue,
            }
        } else {
            file_type
        };
        if resolved.is_dir() {
            if is_ignored_directory(&name_text) {
                continue;
            }
            dirs.push(path);
        } else if resolved.is_file() {
            files.push(path);
        }
    }
    dirs.sort();
    files.sort();

    if let Some(skill_file) = files.iter().find(|path| {
        path.file_name()
            .map(|name| name.to_string_lossy() == "SKILL.md")
            .unwrap_or(false)
    }) {
        out.push(skill_file.clone());
        return;
    }
    if depth == 0 {
        for file in &files {
            if file
                .extension()
                .map(|extension| extension == "md")
                .unwrap_or(false)
            {
                out.push(file.clone());
            }
        }
    }
    if depth < MAX_SCAN_DEPTH {
        for directory in dirs {
            scan_root(&directory, depth + 1, out);
        }
    }
}

fn is_ignored_directory(name: &str) -> bool {
    matches!(name, "node_modules" | "__pycache__")
}

fn load_skill_file(filepath: &Path, root: &Path) -> Option<Skill> {
    let raw = match std::fs::read_to_string(filepath) {
        Ok(raw) => raw,
        Err(err) => {
            tracing::debug!(path = %filepath.display(), error = %err, "skipping unreadable skill file");
            return None;
        }
    };
    if raw.is_empty() {
        return None;
    }
    Some(parse_skill_file(filepath, root, &raw))
}

fn parse_skill_file(filepath: &Path, root: &Path, raw: &str) -> Skill {
    let (frontmatter, body) = split_frontmatter(raw);
    let body = body.trim_start_matches(|ch| ch == '\r' || ch == '\n');
    let mut parsed = frontmatter.map(parse_frontmatter).unwrap_or_default();

    let parent = filepath.parent().unwrap_or(root);
    let filename = filepath
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let id = if parent == root && filename != "SKILL.md" {
        filepath
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(String::from)
            .unwrap_or_else(|| filename.to_string())
    } else {
        parent
            .file_name()
            .and_then(|name| name.to_str())
            .map(String::from)
            .or_else(|| {
                filepath
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .map(String::from)
            })
            .unwrap_or_else(|| "skill".to_string())
    };

    let name = parsed
        .name
        .take()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| id.clone());
    let description = parsed
        .description
        .take()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| first_body_line(body))
        .or_else(|| Some(name.clone()));

    let opencode_autoinvoke = parsed
        .metadata
        .get("opencode/autoinvoke")
        .and_then(value_bool);
    let disable_model_invocation = parsed
        .disable_model_invocation
        .as_deref()
        .and_then(parse_bool_str);
    let autoinvoke = match opencode_autoinvoke {
        Some(value) => Some(value),
        None if disable_model_invocation == Some(true) => Some(false),
        None => None,
    };

    let directory = absolute_path(parent);
    let path = absolute_path(filepath);

    Skill {
        id,
        name,
        description,
        autoinvoke,
        path,
        directory,
        content: body.to_string(),
        license: parsed.license.take(),
        compatibility: parsed.compatibility.take(),
        metadata: std::mem::take(&mut parsed.metadata),
    }
}

fn absolute_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return crate::util::clean_path(canonical);
    }
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

fn skill_to_json(skill: &Skill) -> Value {
    let mut map = Map::new();
    map.insert("id".to_string(), Value::String(skill.id.clone()));
    map.insert("name".to_string(), Value::String(skill.name.clone()));
    if let Some(description) = &skill.description {
        map.insert(
            "description".to_string(),
            Value::String(description.clone()),
        );
    }
    if let Some(autoinvoke) = skill.autoinvoke {
        map.insert("autoinvoke".to_string(), Value::Bool(autoinvoke));
    }
    map.insert(
        "path".to_string(),
        Value::String(skill.path.to_string_lossy().into_owned()),
    );
    map.insert("content".to_string(), Value::String(skill.content.clone()));
    Value::Object(map)
}

fn first_body_line(body: &str) -> Option<String> {
    body.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(String::from)
}

fn is_safe_relative_path(value: &str) -> bool {
    if value.is_empty()
        || value.contains('\\')
        || value.contains('\0')
        || value.contains('?')
        || value.contains('#')
    {
        return false;
    }
    if value.starts_with('/') || value.contains("://") || Path::new(value).is_absolute() {
        return false;
    }
    if value
        .split('/')
        .next()
        .map(|segment| segment.contains(':'))
        .unwrap_or(true)
    {
        return false;
    }
    value.split('/').all(|segment| {
        if !is_safe_segment(segment) {
            return false;
        }
        match percent_encoding::percent_decode_str(segment).decode_utf8() {
            Ok(decoded) => is_safe_segment(&decoded),
            Err(_) => false,
        }
    })
}

fn is_safe_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && !segment.contains('/')
        && !segment.contains('\\')
        && !segment.contains('\0')
}

#[derive(Default)]
struct ParsedFrontmatter {
    name: Option<String>,
    description: Option<String>,
    license: Option<String>,
    compatibility: Option<String>,
    disable_model_invocation: Option<String>,
    metadata: BTreeMap<String, Value>,
}

fn split_frontmatter(raw: &str) -> (Option<&str>, &str) {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut lines = text.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return (None, text);
    };
    if first.trim_end_matches(|ch| ch == '\r' || ch == '\n').trim() != "---" {
        return (None, text);
    }
    let frontmatter_start = first.len();
    let mut line_start = frontmatter_start;
    for line in lines {
        let trimmed = line.trim_end_matches(|ch| ch == '\r' || ch == '\n').trim();
        if trimmed == "---" || trimmed == "..." {
            let frontmatter = text.get(frontmatter_start..line_start).unwrap_or("");
            let body_start = line_start + line.len();
            let body = text.get(body_start..).unwrap_or("");
            return (Some(frontmatter), body);
        }
        line_start += line.len();
    }
    (None, text)
}

fn parse_frontmatter(text: &str) -> ParsedFrontmatter {
    let mut parsed = ParsedFrontmatter::default();
    let lines: Vec<&str> = text.lines().collect();
    let mut index = 0usize;
    while index < lines.len() {
        let line = lines[index];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            index += 1;
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            index += 1;
            continue;
        }
        let Some((raw_key, raw_value)) = line.split_once(':') else {
            index += 1;
            continue;
        };
        let key = raw_key.trim();
        let value_part = raw_value.trim();

        if value_part.starts_with('|') || value_part.starts_with('>') {
            let folded = value_part.starts_with('>');
            let mut block: Vec<String> = Vec::new();
            index += 1;
            let mut indent: Option<usize> = None;
            while index < lines.len() {
                let next = lines[index];
                if next.trim().is_empty() {
                    block.push(String::new());
                    index += 1;
                    continue;
                }
                let next_indent = leading_indent(next);
                if next_indent == 0 {
                    break;
                }
                let base = match indent {
                    Some(base) => base,
                    None => {
                        indent = Some(next_indent);
                        next_indent
                    }
                };
                let content = if next_indent >= base {
                    next.get(base..).unwrap_or("")
                } else {
                    next.trim()
                };
                block.push(content.to_string());
                index += 1;
            }
            while block.last().map(|line| line.is_empty()).unwrap_or(false) {
                block.pop();
            }
            let value = if folded {
                block.join(" ")
            } else {
                block.join("\n")
            };
            assign_frontmatter(&mut parsed, key, value);
            continue;
        }

        if key == "metadata" && value_part.is_empty() {
            index += 1;
            let mut indent: Option<usize> = None;
            while index < lines.len() {
                let next = lines[index];
                if next.trim().is_empty() {
                    index += 1;
                    continue;
                }
                let next_indent = leading_indent(next);
                if next_indent == 0 {
                    break;
                }
                let base = match indent {
                    Some(base) => base,
                    None => {
                        indent = Some(next_indent);
                        next_indent
                    }
                };
                if next_indent < base {
                    break;
                }
                let body = next.get(base..).unwrap_or("").trim();
                if let Some((nested_key, nested_value)) = body.split_once(':') {
                    let nested_key = nested_key.trim();
                    if !nested_key.is_empty() {
                        parsed
                            .metadata
                            .insert(nested_key.to_string(), parse_scalar(nested_value));
                    }
                }
                index += 1;
            }
            continue;
        }

        if key == "metadata" && value_part.starts_with('{') {
            parse_inline_metadata(value_part, &mut parsed.metadata);
            index += 1;
            continue;
        }

        assign_frontmatter(&mut parsed, key, parse_string_value(value_part));
        index += 1;
    }
    parsed
}

fn leading_indent(line: &str) -> usize {
    line.chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .count()
}

fn assign_frontmatter(parsed: &mut ParsedFrontmatter, key: &str, value: String) {
    let value = value.trim().to_string();
    if value.is_empty() {
        return;
    }
    match key {
        "name" => parsed.name = Some(value),
        "description" => parsed.description = Some(value),
        "license" => parsed.license = Some(value),
        "compatibility" => parsed.compatibility = Some(value),
        "disable-model-invocation" => parsed.disable_model_invocation = Some(value),
        _ => {}
    }
}

fn parse_string_value(raw: &str) -> String {
    let trimmed = strip_inline_comment(raw.trim()).trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        return unescape_double(trimmed.get(1..trimmed.len() - 1).unwrap_or(""));
    }
    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        return trimmed
            .get(1..trimmed.len() - 1)
            .unwrap_or("")
            .replace("''", "'");
    }
    trimmed.to_string()
}

fn parse_scalar(raw: &str) -> Value {
    let trimmed = strip_inline_comment(raw.trim()).trim();
    if trimmed.is_empty() {
        return Value::String(String::new());
    }
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        return Value::String(unescape_double(
            trimmed.get(1..trimmed.len() - 1).unwrap_or(""),
        ));
    }
    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        return Value::String(
            trimmed
                .get(1..trimmed.len() - 1)
                .unwrap_or("")
                .replace("''", "'"),
        );
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" => return Value::Bool(true),
        "false" | "no" | "off" => return Value::Bool(false),
        "null" | "~" => return Value::Null,
        _ => {}
    }
    if let Ok(integer) = trimmed.parse::<i64>() {
        return Value::from(integer);
    }
    if trimmed.contains('.') {
        if let Ok(float) = trimmed.parse::<f64>() {
            if let Some(number) = serde_json::Number::from_f64(float) {
                return Value::Number(number);
            }
        }
    }
    Value::String(trimmed.to_string())
}

fn parse_inline_metadata(text: &str, out: &mut BTreeMap<String, Value>) {
    let inner = text.trim().trim_start_matches('{').trim_end_matches('}');
    for pair in inner.split(',') {
        if let Some((key, value)) = pair.split_once(':') {
            let key = key.trim().trim_matches(|ch| ch == '"' || ch == '\'');
            if !key.is_empty() {
                out.insert(key.to_string(), parse_scalar(value));
            }
        }
    }
}

fn strip_inline_comment(text: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut prev_whitespace = true;
    for (index, ch) in text.char_indices() {
        if let Some(active) = quote {
            if active == '"' {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    quote = None;
                }
            } else if ch == '\'' {
                quote = None;
            }
            prev_whitespace = ch.is_whitespace();
            continue;
        }
        if (ch == '"' || ch == '\'') && prev_whitespace {
            quote = Some(ch);
        } else if ch == '#' && prev_whitespace {
            return text[..index].trim_end();
        }
        prev_whitespace = ch.is_whitespace();
    }
    text
}

fn unescape_double(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn parse_bool_str(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Some(true),
        "false" | "no" | "off" | "0" => Some(false),
        _ => None,
    }
}

fn value_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(boolean) => Some(*boolean),
        Value::Number(number) => match number.as_i64() {
            Some(1) => Some(true),
            Some(0) => Some(false),
            _ => None,
        },
        Value::String(text) => parse_bool_str(text),
        _ => None,
    }
}

fn config_paths(value: &Value, base: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect_config_paths(value, base, &mut out);
    out
}

fn collect_config_paths(value: &Value, base: &Path, out: &mut Vec<PathBuf>) {
    match value {
        Value::String(text) => {
            if let Some(path) = expand_config_path(text, base) {
                out.push(path);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_config_paths(item, base, out);
            }
        }
        Value::Object(map) => {
            if let Some(paths) = map.get("paths") {
                collect_config_paths(paths, base, out);
            } else if let Some(path) = map.get("path") {
                collect_config_paths(path, base, out);
            } else {
                for (key, item) in map {
                    if key == "urls" || key == "url" {
                        continue;
                    }
                    if let Value::String(text) = item {
                        if let Some(path) = expand_config_path(text, base) {
                            out.push(path);
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn expand_config_path(raw: &str, base: &Path) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains("://") {
        return None;
    }
    if trimmed == "~" {
        return home_dir();
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        return home_dir().map(|home| home.join(rest));
    }
    let path = PathBuf::from(trimmed);
    if path.is_absolute() {
        Some(path)
    } else {
        Some(base.join(path))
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

/// Real OpenCode global config dir (`OPENCODE_CONFIG_DIR`, `$XDG_CONFIG_HOME/opencode`, else `~/.config/opencode`).
fn global_config_dir() -> Option<PathBuf> {
    if let Some(dir) = env_path("OPENCODE_CONFIG_DIR") {
        return Some(dir);
    }
    if let Some(xdg) = env_path("XDG_CONFIG_HOME") {
        return Some(xdg.join("opencode"));
    }
    home_dir().map(|home| home.join(".config").join("opencode"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn service_with(skills: Vec<Skill>) -> SkillsService {
        SkillsService {
            skills: Arc::new(RwLock::new(skills)),
        }
    }

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    #[test]
    fn parses_frontmatter_values_blocks_and_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("my-skill").join("SKILL.md");
        let text = "---\nname: \"My Skill\"\ndescription: |\n  First line\n  Second line\nlicense: MIT\ncompatibility: opencode\nmetadata:\n  opencode/autoinvoke: false\n  owner: team\n---\n# Body\n\nHello\n";
        write_file(&file, text);
        let skill = parse_skill_file(&file, dir.path(), text);
        assert_eq!(skill.id, "my-skill");
        assert_eq!(skill.name, "My Skill");
        assert_eq!(
            skill.description.as_deref(),
            Some("First line\nSecond line")
        );
        assert_eq!(skill.license.as_deref(), Some("MIT"));
        assert_eq!(skill.compatibility.as_deref(), Some("opencode"));
        assert_eq!(skill.autoinvoke, Some(false));
        assert_eq!(skill.metadata.get("owner"), Some(&json!("team")));
        assert_eq!(
            skill.metadata.get("opencode/autoinvoke"),
            Some(&json!(false))
        );
        assert_eq!(skill.content, "# Body\n\nHello\n");
    }

    #[test]
    fn frontmatter_defaults_description_and_handles_crlf() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("beta").join("SKILL.md");
        let text = "---\r\nname: Beta\r\ndescription: >-\r\n  Folded line one\r\n  line two\r\n---\r\n\r\nFirst body line\r\nsecond\r\n";
        let skill = parse_skill_file(&file, dir.path(), text);
        assert_eq!(skill.name, "Beta");
        assert_eq!(
            skill.description.as_deref(),
            Some("Folded line one line two")
        );
        assert_eq!(skill.content, "First body line\r\nsecond\r\n");

        let plain_file = dir.path().join("plain").join("SKILL.md");
        let plain = "# Plain Heading\n\nmore";
        let plain_skill = parse_skill_file(&plain_file, dir.path(), plain);
        assert_eq!(plain_skill.id, "plain");
        assert_eq!(plain_skill.name, "plain");
        assert_eq!(plain_skill.description.as_deref(), Some("# Plain Heading"));
        assert_eq!(plain_skill.content, plain);

        let disabled_text = "---\nname: Quiet\ndisable-model-invocation: true\n---\nbody";
        let disabled = parse_skill_file(
            &dir.path().join("quiet").join("SKILL.md"),
            dir.path(),
            disabled_text,
        );
        assert_eq!(disabled.autoinvoke, Some(false));

        let override_text = "---\ndisable-model-invocation: true\nmetadata:\n  opencode/autoinvoke: true\n---\nbody";
        let overridden = parse_skill_file(
            &dir.path().join("override").join("SKILL.md"),
            dir.path(),
            override_text,
        );
        assert_eq!(overridden.autoinvoke, Some(true));
    }

    #[test]
    fn discovers_project_skill_layouts_and_compatibility_dirs() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            &dir.path()
                .join(".opencode")
                .join("skills")
                .join("alpha")
                .join("SKILL.md"),
            "---\nname: Alpha\ndescription: alpha desc\n---\nalpha body",
        );
        write_file(
            &dir.path()
                .join(".opencode")
                .join("skill")
                .join("beta")
                .join("SKILL.md"),
            "---\nname: Beta\ndescription: beta desc\n---\nbeta body",
        );
        write_file(
            &dir.path()
                .join(".opencode")
                .join("skills")
                .join("top-level.md"),
            "---\nname: Top\ndescription: top desc\n---\ntop body",
        );
        write_file(
            &dir.path()
                .join(".claude")
                .join("skills")
                .join("gamma")
                .join("SKILL.md"),
            "---\nname: Gamma\ndescription: gamma desc\n---\ngamma body",
        );
        write_file(
            &dir.path()
                .join(".agents")
                .join("skills")
                .join("delta")
                .join("SKILL.md"),
            "---\nname: Delta\ndescription: delta desc\n---\ndelta body",
        );

        let service = SkillsService::load(dir.path()).unwrap();
        for id in ["alpha", "beta", "gamma", "delta", "top-level"] {
            let skill = service
                .get(id)
                .unwrap_or_else(|| panic!("missing skill {id}"));
            assert_eq!(skill.id, id);
            assert!(skill.path.is_absolute());
            assert!(skill.path.ends_with("SKILL.md") || id == "top-level");
        }
        assert_eq!(service.body("alpha").as_deref(), Some("alpha body"));
        assert!(service.get("Alpha").is_some());
        assert_eq!(
            service.get("top-level").map(|skill| skill.name),
            Some("Top".to_string())
        );
    }

    #[test]
    fn project_overrides_global_for_same_id_or_name() {
        let dir = tempfile::tempdir().unwrap();
        let global_root = dir.path().join("global");
        let project_root = dir.path().join("project");
        write_file(
            &global_root.join("shared").join("SKILL.md"),
            "---\nname: Shared\ndescription: global desc\n---\nglobal body",
        );
        write_file(
            &project_root.join("shared").join("SKILL.md"),
            "---\nname: Shared\ndescription: project desc\n---\nproject body",
        );
        write_file(
            &global_root.join("renamed").join("SKILL.md"),
            "---\nname: Same Name\ndescription: global name\n---\nglobal",
        );
        write_file(
            &project_root.join("other-id").join("SKILL.md"),
            "---\nname: Same Name\ndescription: project name\n---\nproject",
        );

        let skills = discover_from_roots(&[global_root, project_root]);
        let shared: Vec<_> = skills.iter().filter(|skill| skill.id == "shared").collect();
        assert_eq!(shared.len(), 1);
        assert_eq!(shared[0].description.as_deref(), Some("project desc"));
        assert_eq!(shared[0].content, "project body");

        let same_name: Vec<_> = skills
            .iter()
            .filter(|skill| skill.name == "Same Name")
            .collect();
        assert_eq!(same_name.len(), 1);
        assert_eq!(same_name[0].id, "other-id");
        assert_eq!(same_name[0].content, "project");
    }

    #[test]
    fn list_json_matches_wire_shape_and_prompt_section_lists_skills() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("wire");
        let file = skill_dir.join("SKILL.md");
        let text = "---\nname: Wire Skill\ndescription: wire desc\nmetadata:\n  opencode/autoinvoke: false\n---\nwire body";
        write_file(&file, text);
        let mut skill = parse_skill_file(&file, dir.path(), text);
        let directory = skill.directory.clone();
        skill.autoinvoke = Some(false);

        let service = service_with(vec![skill.clone()]);
        let listed = service.list();
        assert_eq!(listed.len(), 1);
        let object = listed[0].as_object().unwrap();
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(
            keys,
            vec!["autoinvoke", "content", "description", "id", "name", "path"]
        );
        assert_eq!(listed[0]["id"], "wire");
        assert_eq!(listed[0]["name"], "Wire Skill");
        assert_eq!(listed[0]["description"], "wire desc");
        assert_eq!(listed[0]["path"], skill.path.to_string_lossy().as_ref());
        assert_eq!(listed[0]["content"], "wire body");
        assert_eq!(service.prompt_section(), "");

        skill.autoinvoke = None;
        let visible = service_with(vec![skill]);
        let section = visible.prompt_section();
        assert!(section.starts_with("## Available Skills"));
        assert!(section.contains("Wire Skill"));
        assert!(section.contains("wire desc"));
        assert!(section.contains(&directory.display().to_string()));
        assert_eq!(service_with(Vec::new()).prompt_section(), "");
    }

    #[test]
    fn read_file_guards_traversal_and_strips_skill_manifest_frontmatter() {
        let dir = tempfile::tempdir().unwrap();
        let id = "reader-unique-7c1";
        let skill_dir = dir.path().join(".opencode").join("skills").join(id);
        write_file(
            &skill_dir.join("SKILL.md"),
            "---\nname: Reader\ndescription: reads files\n---\nreader body\n",
        );
        write_file(
            &skill_dir.join("references").join("notes.md"),
            "notes content",
        );
        write_file(&dir.path().join("secret.txt"), "outside secret");

        let service = SkillsService::load(dir.path()).unwrap();
        assert_eq!(service.body(id).as_deref(), Some("reader body\n"));
        assert_eq!(
            service.read_file(id, "SKILL.md").unwrap(),
            b"reader body\n".to_vec()
        );
        assert_eq!(
            service.read_file(id, "references/notes.md").unwrap(),
            b"notes content".to_vec()
        );
        assert!(service.read_file(id, "../secret.txt").is_err());
        assert!(
            service
                .read_file(id, "references/../../secret.txt")
                .is_err()
        );
        assert!(service.read_file(id, "%2e%2e/secret.txt").is_err());
        assert!(service.read_file(id, "..\\secret.txt").is_err());
        assert!(service.read_file(id, "/etc/passwd").is_err());
        assert!(service.read_file(id, "missing.md").is_err());
        assert!(service.read_file("unknown-skill", "SKILL.md").is_err());
        assert!(service.get("Reader").is_some());
    }

    #[test]
    fn collects_config_skill_paths_best_effort() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let value = json!({
            "skills": {
                "paths": ["custom-skills", "https://example.com/skills.json"],
                "urls": ["https://example.com"]
            }
        });
        assert_eq!(
            config_paths(&value["skills"], base),
            vec![base.join("custom-skills")]
        );
        assert_eq!(
            config_paths(&json!(["one", 42, null]), base),
            vec![base.join("one")]
        );
        assert_eq!(
            config_paths(&json!({"my-skill": "mapped-skills"}), base),
            vec![base.join("mapped-skills")]
        );
    }

    #[test]
    fn loads_skills_from_config_paths_relative_to_project() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            &dir.path().join("custom").join("cfg-skill").join("SKILL.md"),
            "---\nname: Cfg\ndescription: cfg desc\n---\ncfg",
        );
        write_file(
            &dir.path().join("opencode.json"),
            r#"{"skills": {"paths": ["custom"]}}"#,
        );
        let service = SkillsService::load(dir.path()).unwrap();
        assert!(service.get("cfg-skill").is_some());
    }
}
