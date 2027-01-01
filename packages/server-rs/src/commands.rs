//! Slash-command discovery and template expansion.
//!
//! Commands come from the merged config `command` map, global command markdown files, and
//! project command markdown files. Precedence is project over global files and config entries
//! over files with the same name.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde_json::{Map, Value};

use crate::config::ConfigService;

/// A slash command definition.
#[derive(Debug, Clone)]
pub struct CommandInfo {
    pub name: String,
    pub description: Option<String>,
    pub template: String,
    pub agent: Option<String>,
    /// Wire `Model.Ref` object (`{"providerID","id"}` plus optional `variant`) when parseable.
    pub model: Option<Value>,
    pub subtask: Option<bool>,
}

/// Loaded command definitions. Cheap to clone; reloads swap atomically.
#[derive(Clone)]
pub struct CommandsService {
    inner: Arc<RwLock<Vec<CommandInfo>>>,
}

impl CommandsService {
    /// Load commands from config `command` map and project/global command markdown files.
    pub fn load(directory: &Path, config: &ConfigService) -> anyhow::Result<Self> {
        let commands = collect_commands(directory, config, &global_command_dirs());
        Ok(Self {
            inner: Arc::new(RwLock::new(commands)),
        })
    }

    /// Reload commands from disk and config.
    pub fn reload(&self, directory: &Path, config: &ConfigService) -> anyhow::Result<()> {
        let commands = collect_commands(directory, config, &global_command_dirs());
        let mut guard = match self.inner.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = commands;
        Ok(())
    }

    /// Wire `Command.Info` JSON objects for `GET /api/command` `data`.
    pub fn list(&self) -> Vec<Value> {
        let commands = match self.inner.read() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        commands.iter().map(command_to_json).collect()
    }

    pub fn get(&self, name: &str) -> Option<CommandInfo> {
        let commands = match self.inner.read() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        commands
            .iter()
            .find(|command| command.name == name)
            .cloned()
    }

    /// Expand a command template with arguments: replace `$ARGUMENTS` (all args) and positional
    /// `$1`..`$9` (split args on whitespace, respect simple quotes), leave other text untouched.
    /// Returns the expanded prompt text.
    pub fn expand(&self, name: &str, arguments: &str) -> Option<String> {
        let template = self.get(name)?.template;
        Some(expand_template(&template, arguments))
    }
}

fn collect_commands(
    directory: &Path,
    config: &ConfigService,
    global_dirs: &[PathBuf],
) -> Vec<CommandInfo> {
    let mut commands = Vec::new();
    for dir in global_dirs {
        scan_command_dir(dir, &mut commands);
    }
    for dir in project_command_dirs(directory) {
        scan_command_dir(&dir, &mut commands);
    }
    if let Some(Value::Object(entries)) = config.get("command") {
        for (name, entry) in entries {
            if let Some(command) = parse_config_command(&name, &entry) {
                upsert(&mut commands, command);
            }
        }
    }
    commands
}

fn upsert(commands: &mut Vec<CommandInfo>, command: CommandInfo) {
    if let Some(existing) = commands.iter_mut().find(|item| item.name == command.name) {
        *existing = command;
        return;
    }
    commands.push(command);
}

fn command_to_json(command: &CommandInfo) -> Value {
    let mut map = Map::new();
    map.insert("name".to_string(), Value::String(command.name.clone()));
    map.insert(
        "template".to_string(),
        Value::String(command.template.clone()),
    );
    if let Some(description) = &command.description {
        map.insert(
            "description".to_string(),
            Value::String(description.clone()),
        );
    }
    if let Some(agent) = &command.agent {
        map.insert("agent".to_string(), Value::String(agent.clone()));
    }
    if let Some(model) = &command.model {
        map.insert("model".to_string(), model.clone());
    }
    if let Some(subtask) = command.subtask {
        map.insert("subtask".to_string(), Value::Bool(subtask));
    }
    Value::Object(map)
}

fn parse_config_command(name: &str, value: &Value) -> Option<CommandInfo> {
    match value {
        Value::String(template) => Some(CommandInfo {
            name: name.to_string(),
            description: None,
            template: template.clone(),
            agent: None,
            model: None,
            subtask: None,
        }),
        Value::Object(map) => {
            let template = map.get("template")?.as_str()?.to_string();
            let description = map
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_string);
            let agent = map.get("agent").and_then(Value::as_str).map(str::to_string);
            let legacy_variant = valid_legacy_variant(map.get("variant").and_then(Value::as_str));
            let model = map
                .get("model")
                .and_then(|model| parse_model(model, legacy_variant));
            let subtask = map
                .get("subagent")
                .and_then(Value::as_bool)
                .or_else(|| map.get("subtask").and_then(Value::as_bool));
            Some(CommandInfo {
                name: name.to_string(),
                description,
                template,
                agent,
                model,
                subtask,
            })
        }
        _ => None,
    }
}

fn valid_legacy_variant(variant: Option<&str>) -> Option<&str> {
    variant.filter(|value| !value.is_empty() && !value.contains('#'))
}

fn parse_model(value: &Value, legacy_variant: Option<&str>) -> Option<Value> {
    match value {
        Value::String(text) => model_ref_from_string(text, legacy_variant),
        Value::Object(map) => {
            let provider = map
                .get("providerID")
                .or_else(|| map.get("provider"))
                .and_then(Value::as_str)?;
            let id = map
                .get("model")
                .or_else(|| map.get("id"))
                .and_then(Value::as_str)?;
            let variant = map
                .get("variant")
                .and_then(Value::as_str)
                .or(legacy_variant);
            build_model_ref(provider, id, variant)
        }
        _ => None,
    }
}

fn model_ref_from_string(text: &str, legacy_variant: Option<&str>) -> Option<Value> {
    let (provider, rest) = text.split_once('/')?;
    if let Some((id, variant)) = rest.split_once('#') {
        return build_model_ref(provider, id, Some(variant));
    }
    build_model_ref(provider, rest, legacy_variant)
}

fn build_model_ref(provider: &str, id: &str, variant: Option<&str>) -> Option<Value> {
    if provider.is_empty()
        || provider.contains('/')
        || provider.contains('#')
        || id.is_empty()
        || id.contains('#')
    {
        return None;
    }
    let mut map = Map::new();
    map.insert(
        "providerID".to_string(),
        Value::String(provider.to_string()),
    );
    map.insert("id".to_string(), Value::String(id.to_string()));
    if let Some(variant) = variant {
        if variant.is_empty() || variant.contains('#') {
            return None;
        }
        map.insert("variant".to_string(), Value::String(variant.to_string()));
    }
    Some(Value::Object(map))
}

fn project_command_dirs(directory: &Path) -> Vec<PathBuf> {
    // Load legacy/supporting locations first so `.opencode/command` wins on name collisions.
    vec![
        directory.join(".claude").join("commands"),
        directory.join(".opencode").join("commands"),
        directory.join(".opencode").join("command"),
    ]
}

fn global_command_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let base = global_config_dir();
    if let Some(home) = home_dir() {
        let legacy = home.join(".config").join("opencode").join("commands");
        if legacy.is_dir() {
            push_unique(&mut dirs, legacy);
        }
    }
    if let Some(base) = base {
        push_unique(&mut dirs, base.join("commands"));
        push_unique(&mut dirs, base.join("command"));
    }
    dirs
}

fn push_unique(dirs: &mut Vec<PathBuf>, dir: PathBuf) {
    if !dirs.contains(&dir) {
        dirs.push(dir);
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

fn scan_command_dir(dir: &Path, commands: &mut Vec<CommandInfo>) {
    if !dir.is_dir() {
        return;
    }
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in walkdir::WalkDir::new(dir).follow_links(true) {
        match entry {
            Ok(entry) => {
                let is_markdown =
                    entry.path().extension().and_then(|ext| ext.to_str()) == Some("md");
                if entry.file_type().is_file() && is_markdown {
                    files.push(entry.path().to_path_buf());
                }
            }
            Err(err) => {
                tracing::warn!(path = %dir.display(), error = %err, "ignoring command directory entry");
            }
        }
    }
    files.sort();
    for file in files {
        let Some(name) = command_name(dir, &file) else {
            continue;
        };
        let content = match std::fs::read_to_string(&file) {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                tracing::warn!(path = %file.display(), error = %err, "ignoring unreadable command file");
                continue;
            }
        };
        let command = parse_markdown_command(name, &content);
        upsert(commands, command);
    }
}

fn command_name(dir: &Path, file: &Path) -> Option<String> {
    let relative = file.strip_prefix(dir).ok()?;
    let text = relative.to_string_lossy().replace('\\', "/");
    let name = text.strip_suffix(".md")?;
    if name.is_empty() {
        return None;
    }
    Some(name.to_string())
}

fn parse_markdown_command(name: String, content: &str) -> CommandInfo {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let (meta, body) = split_frontmatter(content);
    let subtask = meta.subagent.or(meta.subtask);
    let model = meta
        .model
        .as_deref()
        .and_then(|raw| model_ref_from_string(raw, valid_legacy_variant(meta.variant.as_deref())));
    CommandInfo {
        name,
        description: meta.description,
        template: body.trim().to_string(),
        agent: meta.agent,
        model,
        subtask,
    }
}

#[derive(Default)]
struct Frontmatter {
    description: Option<String>,
    agent: Option<String>,
    model: Option<String>,
    variant: Option<String>,
    subtask: Option<bool>,
    subagent: Option<bool>,
}

fn split_frontmatter(content: &str) -> (Frontmatter, &str) {
    let mut meta = Frontmatter::default();
    let first_end = content
        .find('\n')
        .map(|idx| idx + 1)
        .unwrap_or(content.len());
    let first_line = content[..first_end].trim_end_matches(['\r', '\n']);
    if first_line.trim() != "---" {
        return (meta, content);
    }
    let mut offset = first_end;
    while offset < content.len() {
        let line_end = content[offset..]
            .find('\n')
            .map(|idx| offset + idx + 1)
            .unwrap_or(content.len());
        let line = content[offset..line_end].trim_end_matches(['\r', '\n']);
        offset = line_end;
        if line.trim() == "---" {
            return (meta, &content[offset..]);
        }
        parse_frontmatter_line(line, &mut meta);
    }
    // No closing delimiter: treat the whole file as the template.
    (Frontmatter::default(), content)
}

fn parse_frontmatter_line(line: &str, meta: &mut Frontmatter) {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return;
    }
    let Some((raw_key, raw_value)) = trimmed.split_once(':') else {
        return;
    };
    let key = raw_key.trim();
    if !matches!(
        key,
        "description" | "agent" | "model" | "variant" | "subtask" | "subagent"
    ) {
        return;
    }
    let value = unquote(raw_value.trim());
    if value.is_empty() {
        return;
    }
    match key {
        "description" => meta.description = Some(value),
        "agent" => meta.agent = Some(value),
        "model" => meta.model = Some(value),
        "variant" => meta.variant = Some(value),
        "subtask" => meta.subtask = parse_bool(&value),
        "subagent" => meta.subagent = parse_bool(&value),
        _ => {}
    }
}

fn unquote(value: &str) -> String {
    let bytes = value.as_bytes();
    if bytes.len() >= 2 {
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return value[1..value.len() - 1].to_string();
        }
    }
    value.to_string()
}

fn parse_bool(value: &str) -> Option<bool> {
    if value.eq_ignore_ascii_case("true") {
        return Some(true);
    }
    if value.eq_ignore_ascii_case("false") {
        return Some(false);
    }
    None
}

fn expand_template(template: &str, arguments: &str) -> String {
    let args = parse_arguments(arguments);
    let last_position = last_positional(template);
    let has_arguments_placeholder = template.contains("$ARGUMENTS");
    let mut out = String::with_capacity(template.len() + arguments.len());
    let mut rest = template;
    while let Some(pos) = rest.find('$') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        if let Some(tail) = after.strip_prefix("ARGUMENTS") {
            out.push_str(arguments);
            rest = tail;
            continue;
        }
        let bytes = after.as_bytes();
        if !bytes.is_empty() && (b'1'..=b'9').contains(&bytes[0]) {
            let mut end = 1;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            let position = after[..end].parse::<usize>().unwrap_or(usize::MAX);
            let index = position.saturating_sub(1);
            if let Some(arg) = args.get(index) {
                if position == last_position {
                    out.push_str(&args[index..].join(" "));
                } else {
                    out.push_str(arg);
                }
            }
            rest = &after[end..];
            continue;
        }
        out.push('$');
        rest = after;
    }
    out.push_str(rest);
    let combined =
        if last_position == 0 && !has_arguments_placeholder && !arguments.trim().is_empty() {
            format!("{}\n\n{}", out, arguments)
        } else {
            out
        };
    combined.trim().to_string()
}

fn last_positional(template: &str) -> usize {
    let bytes = template.as_bytes();
    let mut max = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() && (b'1'..=b'9').contains(&bytes[i + 1]) {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if let Ok(position) = template[i + 1..j].parse::<usize>() {
                if position > max {
                    max = position;
                }
            }
            i = j;
            continue;
        }
        i += 1;
    }
    max
}

fn parse_arguments(input: &str) -> Vec<String> {
    let chars: Vec<char> = input.chars().collect();
    let len = chars.len();
    let mut args = Vec::new();
    let mut i = 0;
    while i < len {
        while i < len && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        let ch = chars[i];
        if ch == '"' || ch == '\'' {
            if let Some(rel) = chars[i + 1..].iter().position(|item| *item == ch) {
                let end = i + 1 + rel;
                args.push(chars[i + 1..end].iter().collect());
                i = end + 1;
                continue;
            }
            i += 1;
            continue;
        }
        if ch == '[' {
            if let Some(end) = image_placeholder_end(&chars, i) {
                args.push(chars[i..end].iter().collect());
                i = end;
                continue;
            }
        }
        let start = i;
        // Quotes only group a whole argument when they start it; apostrophes inside a word stay literal
        // (`don't` is one argument, not `don` + `t`).
        while i < len && !chars[i].is_whitespace() {
            i += 1;
        }
        if i > start {
            args.push(chars[start..i].iter().collect());
        } else {
            i += 1;
        }
    }
    args
}

#[cfg(test)]
mod argument_tests {
    use super::parse_arguments;

    #[test]
    fn keeps_apostrophes_inside_positional_arguments() {
        assert_eq!(parse_arguments("it's don't \"two words\" 'quoted arg'"), ["it's", "don't", "two words", "quoted arg"]);
    }
}

fn image_placeholder_end(chars: &[char], start: usize) -> Option<usize> {
    let prefix = ['[', 'I', 'm', 'a', 'g', 'e'];
    if !chars.get(start..)?.starts_with(&prefix) {
        return None;
    }
    let len = chars.len();
    let mut i = start + prefix.len();
    let whitespace_start = i;
    while i < len && chars[i].is_whitespace() {
        i += 1;
    }
    if i == whitespace_start {
        return None;
    }
    let digits_start = i;
    while i < len && chars[i].is_ascii_digit() {
        i += 1;
    }
    if i == digits_start {
        return None;
    }
    if chars.get(i) == Some(&']') {
        return Some(i + 1);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn load_with_globals(
        directory: &Path,
        config: &ConfigService,
        globals: &[PathBuf],
    ) -> Vec<CommandInfo> {
        collect_commands(directory, config, globals)
    }

    #[test]
    fn loads_config_commands_and_emits_wire_shape() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("opencode.json"),
            json!({
                "command": {
                    "hello": "Hello $ARGUMENTS",
                    "review": {
                        "template": "Review $1",
                        "description": "Review code",
                        "agent": "build",
                        "model": "anthropic/claude-sonnet-4-5",
                        "subtask": true
                    },
                    "varianted": {
                        "template": "Variant $ARGUMENTS",
                        "model": {"providerID": "openai", "model": "gpt-5", "variant": "high"}
                    },
                    "invalid-model": {
                        "template": "No model",
                        "model": "not-a-model"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let config = ConfigService::load(dir.path()).unwrap();
        let public_service = CommandsService::load(dir.path(), &config).unwrap();
        assert!(public_service.get("hello").is_some());

        let commands = load_with_globals(dir.path(), &config, &[]);
        let service = CommandsService {
            inner: Arc::new(RwLock::new(commands)),
        };
        let hello = service.get("hello").unwrap();
        assert_eq!(hello.template, "Hello $ARGUMENTS");
        assert_eq!(hello.description, None);
        assert_eq!(hello.agent, None);
        assert_eq!(hello.model, None);
        assert_eq!(hello.subtask, None);

        let review = service.get("review").unwrap();
        assert_eq!(review.description.as_deref(), Some("Review code"));
        assert_eq!(review.agent.as_deref(), Some("build"));
        assert_eq!(
            review.model,
            Some(json!({"providerID": "anthropic", "id": "claude-sonnet-4-5"}))
        );
        assert_eq!(review.subtask, Some(true));

        let varianted = service.get("varianted").unwrap();
        assert_eq!(
            varianted.model,
            Some(json!({"providerID": "openai", "id": "gpt-5", "variant": "high"}))
        );
        assert_eq!(service.get("invalid-model").unwrap().model, None);

        let list = service.list();
        let hello_json = list
            .iter()
            .find(|item| item["name"] == "hello")
            .unwrap()
            .as_object()
            .unwrap();
        let keys: Vec<&str> = hello_json.keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["name", "template"]);
        assert_eq!(hello_json["template"], "Hello $ARGUMENTS");

        let review_json = list.iter().find(|item| item["name"] == "review").unwrap();
        assert_eq!(review_json["name"], "review");
        assert_eq!(review_json["description"], "Review code");
        assert_eq!(review_json["template"], "Review $1");
        assert_eq!(review_json["agent"], "build");
        assert_eq!(
            review_json["model"],
            json!({"providerID": "anthropic", "id": "claude-sonnet-4-5"})
        );
        assert_eq!(review_json["subtask"], true);

        let updated = service
            .reload(dir.path(), &config)
            .map(|_| service.get("hello"))
            .unwrap();
        assert!(updated.is_some());
    }

    #[test]
    fn loads_file_commands_with_frontmatter() {
        let dir = tempfile::tempdir().unwrap();
        let command_dir = dir.path().join(".opencode").join("command");
        std::fs::create_dir_all(&command_dir).unwrap();
        std::fs::write(
            command_dir.join("greet.md"),
            "---\ndescription: \"Say hi\"\nagent: 'plan'\nmodel: openai/gpt-5#high\nsubtask: true\nextra: ignored\n---\n\nHello $ARGUMENTS\n",
        )
        .unwrap();
        let commands_dir = dir.path().join(".opencode").join("commands");
        std::fs::create_dir_all(&commands_dir).unwrap();
        std::fs::write(commands_dir.join("plain.md"), "Just text").unwrap();
        let claude_dir = dir.path().join(".claude").join("commands");
        std::fs::create_dir_all(&claude_dir).unwrap();
        std::fs::write(claude_dir.join("claude-cmd.md"), "Claude body").unwrap();

        let config = ConfigService::load(dir.path()).unwrap();
        let commands = load_with_globals(dir.path(), &config, &[]);
        let greet = commands.iter().find(|item| item.name == "greet").unwrap();
        assert_eq!(greet.description.as_deref(), Some("Say hi"));
        assert_eq!(greet.agent.as_deref(), Some("plan"));
        assert_eq!(greet.template, "Hello $ARGUMENTS");
        assert_eq!(
            greet.model,
            Some(json!({"providerID": "openai", "id": "gpt-5", "variant": "high"}))
        );
        assert_eq!(greet.subtask, Some(true));

        assert!(commands.iter().any(|item| item.name == "plain"
            && item.template == "Just text"
            && item.description.is_none()));
        assert!(
            commands
                .iter()
                .any(|item| item.name == "claude-cmd" && item.template == "Claude body")
        );
    }

    #[test]
    fn project_overrides_global_and_config_overrides_files() {
        let dir = tempfile::tempdir().unwrap();
        let global = tempfile::tempdir().unwrap();
        let global_command_dir = global.path().join("command");
        std::fs::create_dir_all(&global_command_dir).unwrap();
        std::fs::write(global_command_dir.join("shared.md"), "global template").unwrap();
        std::fs::write(global_command_dir.join("only-global.md"), "global only").unwrap();

        let project_dir = dir.path().join(".opencode").join("command");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(project_dir.join("shared.md"), "project template").unwrap();
        std::fs::write(project_dir.join("both.md"), "file version").unwrap();

        std::fs::write(
            dir.path().join("opencode.json"),
            json!({"command": {"both": {"template": "config version"}}}).to_string(),
        )
        .unwrap();
        let config = ConfigService::load(dir.path()).unwrap();
        let commands = load_with_globals(dir.path(), &config, &[global_command_dir]);
        let shared = commands.iter().find(|item| item.name == "shared").unwrap();
        assert_eq!(shared.template, "project template");
        let both = commands.iter().find(|item| item.name == "both").unwrap();
        assert_eq!(both.template, "config version");
        let only_global = commands
            .iter()
            .find(|item| item.name == "only-global")
            .unwrap();
        assert_eq!(only_global.template, "global only");
    }

    #[test]
    fn expand_substitutes_arguments_and_positional_args() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("opencode.json"),
            json!({
                "command": {
                    "all": "All: $ARGUMENTS",
                    "positional": "$1|$2|$3",
                    "rest": "First: $1 / Rest: $2",
                    "no-placeholder": "Do it",
                    "literal": "Run !`echo hi` on $ARGUMENTS and $0 and $foo",
                    "empty": "  Empty  "
                }
            })
            .to_string(),
        )
        .unwrap();
        let config = ConfigService::load(dir.path()).unwrap();
        let service = CommandsService {
            inner: Arc::new(RwLock::new(collect_commands(dir.path(), &config, &[]))),
        };

        assert_eq!(
            service.expand("all", "one two three"),
            Some("All: one two three".to_string())
        );
        assert_eq!(
            service.expand("positional", "one \"two words\" 'three words'"),
            Some("one|two words|three words".to_string())
        );
        assert_eq!(
            service.expand("positional", "[Image 1] two"),
            Some("[Image 1]|two|".to_string())
        );
        assert_eq!(
            service.expand("rest", "alpha beta gamma"),
            Some("First: alpha / Rest: beta gamma".to_string())
        );
        assert_eq!(
            service.expand("no-placeholder", "extra args"),
            Some("Do it\n\nextra args".to_string())
        );
        assert_eq!(
            service.expand("no-placeholder", "   "),
            Some("Do it".to_string())
        );
        assert_eq!(
            service.expand("literal", "hello"),
            Some("Run !`echo hi` on hello and $0 and $foo".to_string())
        );
        assert_eq!(service.expand("empty", ""), Some("Empty".to_string()));
        assert_eq!(service.expand("missing", "x"), None);
    }

    #[test]
    fn reload_picks_up_new_command_files() {
        let dir = tempfile::tempdir().unwrap();
        let command_dir = dir.path().join(".opencode").join("command");
        std::fs::create_dir_all(&command_dir).unwrap();
        std::fs::write(command_dir.join("first.md"), "First body").unwrap();
        let config = ConfigService::load(dir.path()).unwrap();

        // Build from the isolated collector so initial assertions ignore machine-global files;
        // reload still picks up project files.
        let service = CommandsService {
            inner: Arc::new(RwLock::new(collect_commands(dir.path(), &config, &[]))),
        };
        assert!(service.get("first").is_some());
        assert!(service.get("second").is_none());

        std::fs::write(command_dir.join("second.md"), "Second body").unwrap();
        service.reload(dir.path(), &config).unwrap();
        assert_eq!(
            service.get("second").map(|command| command.template),
            Some("Second body".to_string())
        );
        assert!(service.get("first").is_some());
    }
}
