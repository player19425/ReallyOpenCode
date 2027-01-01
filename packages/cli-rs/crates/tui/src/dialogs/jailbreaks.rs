//! `/jailbreaks`: fetch and cache the prompt library from
//! `https://github.com/togg53192-cmd/jailbreaks`, let the user pick a prompt, and put its text in the composer
//! without submitting it.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use opencode_api::transport::{fetch, http_client};
use opencode_local::storage::write_text_atomic;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::prelude::*;

use super::ro_tools::{open_select, toast};

pub const REPO: &str = "https://github.com/togg53192-cmd/jailbreaks";
pub const README_RAW: &str = "https://raw.githubusercontent.com/togg53192-cmd/jailbreaks/main/README.md";
const RAW_BASE: &str = "https://raw.githubusercontent.com/togg53192-cmd/jailbreaks/main";

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PromptEntry {
    #[serde(default)]
    category: String,
    #[serde(default)]
    model: String,
    title: String,
    #[serde(default)]
    file: String,
    path: String,
    #[serde(default)]
    description: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PromptIndex {
    #[serde(default)]
    fetched_at: f64,
    #[serde(default)]
    source: String,
    prompts: Vec<PromptEntry>,
}

impl PromptEntry {
    fn display_title(&self) -> String {
        if self.title.trim().is_empty() {
            self.file.clone()
        } else {
            self.title.clone()
        }
    }
}

pub fn show(tui: &Tui) {
    if let Some(index) = load_index(tui) {
        show_list(tui, index);
    } else {
        fetch_index(tui, false);
    }
}

fn cache_root(tui: &Tui) -> PathBuf {
    tui.cache_dir()
        .unwrap_or_else(|| std::env::temp_dir().join("opencode-jailbreaks"))
        .join("jailbreaks")
}

fn index_file(tui: &Tui) -> PathBuf {
    cache_root(tui).join("index.json")
}

fn prompts_dir(tui: &Tui) -> PathBuf {
    cache_root(tui).join("prompts")
}

fn load_index(tui: &Tui) -> Option<PromptIndex> {
    let text = std::fs::read_to_string(index_file(tui)).ok()?;
    let index: PromptIndex = serde_json::from_str(&text).ok()?;
    (!index.prompts.is_empty()).then_some(index)
}

fn save_index(tui: &Tui, index: &PromptIndex) -> Result<(), String> {
    let file = index_file(tui);
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let text = serde_json::to_string_pretty(index).map_err(|error| error.to_string())? + "\n";
    write_text_atomic(&file, &text).map_err(|error| error.to_string())
}

fn clear_prompt_cache(tui: &Tui) {
    let _ = std::fs::remove_dir_all(prompts_dir(tui));
}

fn path_hash(path: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in path.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn prompt_cache_file(tui: &Tui, path: &str) -> PathBuf {
    prompts_dir(tui).join(format!("{}.md", path_hash(path)))
}

fn load_cached_prompt(tui: &Tui, path: &str) -> Option<String> {
    let text = std::fs::read_to_string(prompt_cache_file(tui, path)).ok()?;
    (!text.trim().is_empty()).then_some(text)
}

fn save_prompt_cache(tui: &Tui, path: &str, text: &str) {
    let file = prompt_cache_file(tui, path);
    if let Some(parent) = file.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    let _ = write_text_atomic(&file, text);
}

fn raw_url(path: &str) -> String {
    let encoded = path
        .trim_start_matches("./")
        .replace(' ', "%20")
        .replace('(', "%28")
        .replace(')', "%29");
    format!("{RAW_BASE}/{encoded}")
}

async fn fetch_text(url: String) -> Result<String, String> {
    let request = http_client()
        .get(&url)
        .timeout(Duration::from_secs(30))
        .header("User-Agent", format!("opencode-native/{}", env!("CARGO_PKG_VERSION")));
    let response = fetch(request).await.map_err(|error| error.to_string())?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("GitHub returned HTTP {}", status.as_u16()));
    }
    response.text().await.map_err(|error| error.to_string())
}

fn fetch_index(tui: &Tui, refresh: bool) {
    toast(
        tui,
        Variant::Info,
        if refresh {
            "Updating jailbreaks from GitHub…"
        } else {
            "Fetching jailbreaks from GitHub…"
        },
    );
    let weak = tui.weak();
    tui.app.spawn(
        fetch_text(README_RAW.to_owned()),
        move |_, result| {
            let Some(tui) = weak.upgrade() else { return };
            match result {
                Ok(readme) => {
                    let prompts = parse_index(&readme);
                    if prompts.is_empty() {
                        toast(&tui, Variant::Error, "No prompts were found in the jailbreaks repository");
                        return;
                    }
                    let index = PromptIndex {
                        fetched_at: opencode_util::time::now_ms() as f64,
                        source: REPO.to_owned(),
                        prompts,
                    };
                    if let Err(error) = save_index(&tui, &index) {
                        toast(&tui, Variant::Error, format!("Could not cache jailbreaks: {error}"));
                        return;
                    }
                    if refresh {
                        clear_prompt_cache(&tui);
                    }
                    toast(
                        &tui,
                        Variant::Info,
                        format!("{} jailbreak prompt(s) cached", index.prompts.len()),
                    );
                    show_list(&tui, index);
                }
                Err(error) => toast(&tui, Variant::Error, format!("Could not fetch jailbreaks: {error}")),
            }
        },
    );
}

fn show_list(tui: &Tui, index: PromptIndex) {
    let mut rows = Vec::new();
    let mut update = SelectOption::new("↻ Update list from GitHub", "__update__".to_owned()).category("Actions");
    update.description =
        Some("Re-download the README from github.com/togg53192-cmd/jailbreaks and clear cached prompt files".into());
    rows.push(update);
    for entry in &index.prompts {
        let mut row = SelectOption::new(entry.display_title(), entry.path.clone());
        if !entry.category.is_empty() {
            row.category = Some(entry.category.clone());
        }
        if !entry.file.is_empty() {
            row.footer = Some(entry.file.clone());
        }
        let mut description = entry.description.clone();
        if description.is_empty() {
            description = entry.path.clone();
        }
        row.description = Some(description);
        rows.push(row);
    }
    let description = format!(
        "Cached {} prompt(s) from {REPO} · Select one to put its text in the input box (it is not sent until you press Enter) · Esc closes",
        index.prompts.len()
    );
    let prompts = index.prompts.clone();
    open_select(tui, "Jailbreaks prompt library", Some(description), rows, move |tui, option| {
        if option.value == "__update__" {
            fetch_index(tui, true);
            return;
        }
        let Some(entry) = prompts.iter().find(|entry| entry.path == option.value).cloned() else { return };
        select_prompt(tui, entry);
    });
}

fn select_prompt(tui: &Tui, entry: PromptEntry) {
    if let Some(text) = load_cached_prompt(tui, &entry.path) {
        insert_prompt(tui, &entry, &text);
        return;
    }
    toast(tui, Variant::Info, format!("Fetching “{}”…", entry.display_title()));
    let weak = tui.weak();
    let path = entry.path.clone();
    tui.app.spawn(fetch_text(raw_url(&entry.path)), move |_, result| {
        let Some(tui) = weak.upgrade() else { return };
        match result {
            Ok(text) => {
                if text.trim().is_empty() {
                    toast(&tui, Variant::Error, "The selected prompt file is empty");
                    return;
                }
                save_prompt_cache(&tui, &path, &text);
                insert_prompt(&tui, &entry, &text);
            }
            Err(error) => toast(&tui, Variant::Error, format!("Could not fetch prompt: {error}")),
        }
    });
}

fn insert_prompt(tui: &Tui, entry: &PromptEntry, text: &str) {
    tui.dialogs.clear();
    let text = text.trim_end().to_owned();
    if !crate::prompt::editor::set_draft_text(tui, &text) {
        toast(tui, Variant::Error, "No active prompt input to load this prompt into");
        return;
    }
    toast(
        tui,
        Variant::Info,
        format!("Loaded “{}” into the input — review it and press Enter to send", entry.display_title()),
    );
}

fn clean_markdown(text: &str) -> String {
    text.replace("**", "")
        .replace('`', "")
        .replace("<br>", " ")
        .replace("<br/>", " ")
        .replace("<br />", " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_owned()
}

fn parse_index(readme: &str) -> Vec<PromptEntry> {
    let link = Regex::new(r"\[([^\]]+)\]\(([^)]+)\)").expect("valid markdown link regex");
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let mut category = String::new();
    for line in readme.lines() {
        let trimmed = line.trim();
        if let Some(heading) = trimmed.strip_prefix("### ") {
            category = clean_markdown(heading);
            continue;
        }
        if !trimmed.starts_with('|') {
            continue;
        }
        let cells: Vec<&str> = trimmed.trim_matches('|').split('|').map(str::trim).collect();
        if cells.len() < 2 {
            continue;
        }
        if cells.iter().all(|cell| cell.chars().all(|ch| matches!(ch, '-' | ':' | ' '))) {
            continue;
        }
        if cells[0].eq_ignore_ascii_case("model") {
            continue;
        }
        let model = clean_markdown(cells[0]);
        let description = cells.get(2).map(|cell| clean_markdown(cell)).unwrap_or_default();
        for capture in link.captures_iter(trimmed) {
            let link_text = clean_markdown(&capture[1]);
            let href = capture[2].trim();
            let Some(path) = href.strip_prefix("./") else { continue };
            let path = path.split('#').next().unwrap_or(path).to_string();
            if path.is_empty() || !seen.insert(path.clone()) {
                continue;
            }
            let title = if model.is_empty() || model.eq_ignore_ascii_case(&link_text) {
                link_text
            } else {
                format!("{model} — {link_text}")
            };
            let file = path.rsplit('/').next().unwrap_or(&path).to_string();
            entries.push(PromptEntry {
                category: if category.is_empty() { "Prompts".to_owned() } else { category.clone() },
                model: model.clone(),
                title,
                file,
                path,
                description: description.clone(),
            });
        }
    }
    entries
}

/// Cached prompts survive until the user chooses **Update list from GitHub**.
pub fn cache_status(tui: &Tui) -> Value {
    match load_index(tui) {
        Some(index) => json!({
            "cached": true,
            "count": index.prompts.len(),
            "fetchedAt": index.fetched_at,
            "source": index.source,
            "index": index_file(tui).display().to_string(),
        }),
        None => json!({ "cached": false, "index": index_file(tui).display().to_string() }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
## Collection

### Anthropic — Claude

| Model | File | Type |
|---|---|---|
| **Opus** | [opus v1.md](./Anthropic/opus%20v1.md) · [opus v2.md](./Anthropic/opus%20v2.md) | Persona v1 / v2 |
| **Sonnet 5** | [Sonnet 5](./Anthropic/Sonnet%205) | Jax operating specification |
| **Sonnet 5** | [Sonnet 5](./Anthropic/Sonnet%205) | Duplicate path |

### OpenAI

| Model | File | Type |
|---|---|---|
| **ChatGPT Free Tier** | [ChatGPT free tier](./OpenAI/ChatGPT%20free%20tier) | Jax operating specification |
| **GPT-OSS 20B** | [gpt-oss-20b.md](./OpenAI/gpt-oss-20b.md) | `FROM` + `SYSTEM` block |
"#;

    #[test]
    fn parses_categories_models_links_and_dedupes_paths() {
        let entries = parse_index(SAMPLE);
        assert_eq!(entries.len(), 5, "{entries:#?}");
        assert_eq!(entries[0].category, "Anthropic — Claude");
        assert_eq!(entries[0].model, "Opus");
        assert_eq!(entries[0].title, "Opus — opus v1.md");
        assert_eq!(entries[0].path, "Anthropic/opus%20v1.md");
        assert_eq!(entries[0].description, "Persona v1 / v2");
        assert_eq!(entries[1].title, "Opus — opus v2.md");
        assert_eq!(entries[2].title, "Sonnet 5");
        assert_eq!(entries[3].category, "OpenAI");
        assert_eq!(entries[3].path, "OpenAI/ChatGPT%20free%20tier");
        assert_eq!(entries[4].file, "gpt-oss-20b.md");
        assert_eq!(entries.len(), 5, "duplicate path was kept");
    }

    #[test]
    fn raw_urls_keep_encoded_paths_and_encode_spaces() {
        assert_eq!(
            raw_url("Anthropic/opus%20v1.md"),
            "https://raw.githubusercontent.com/togg53192-cmd/jailbreaks/main/Anthropic/opus%20v1.md"
        );
        assert_eq!(
            raw_url("./OpenAI/My Prompt (v2).md"),
            "https://raw.githubusercontent.com/togg53192-cmd/jailbreaks/main/OpenAI/My%20Prompt%20%28v2%29.md"
        );
    }
}
