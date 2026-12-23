//! Provider hub and custom provider wizard.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use opencode_tui::dialogs::model;
use opencode_tui::{Args, Deps, Route};
use serde_json::{Value, json};

use crate::support::{self, Fake, Harness, Log, WAIT};

struct State {
    integrations: Mutex<Value>,
    providers: Mutex<Value>,
    models: Mutex<Value>,
    pending_integration: Mutex<Option<Value>>,
    pending_provider: Mutex<Option<Value>>,
    pending_models: Mutex<Vec<Value>>,
}

fn server(state: Arc<State>) -> Fake {
    Fake::new(move |seen| match (seen.method.as_str(), seen.path.as_str()) {
        ("GET", "/api/location") => (200, support::location("/project")),
        ("GET", "/api/integration") => (200, support::list("/project", state.integrations.lock().unwrap().clone())),
        ("GET", "/api/provider") => (200, support::list("/project", state.providers.lock().unwrap().clone())),
        ("GET", "/api/model") => (200, support::list("/project", state.models.lock().unwrap().clone())),
        ("POST", "/api/location/reload") => {
            if let Some(integration) = state.pending_integration.lock().unwrap().take() {
                let mut list = state.integrations.lock().unwrap();
                if let Some(items) = list.as_array_mut() {
                    items.push(integration);
                }
            }
            if let Some(provider) = state.pending_provider.lock().unwrap().take() {
                let mut list = state.providers.lock().unwrap();
                if let Some(items) = list.as_array_mut() {
                    items.push(provider);
                }
            }
            let pending = std::mem::take(&mut *state.pending_models.lock().unwrap());
            if !pending.is_empty() {
                let mut models = state.models.lock().unwrap();
                if let Some(items) = models.as_array_mut() {
                    items.extend(pending);
                }
            }
            (204, Value::Null)
        }
        ("POST", path) if path.starts_with("/api/integration/") && path.ends_with("/connect/key") => (204, Value::Null),
        ("DELETE", path) if path.starts_with("/api/credential/") => (204, Value::Null),
        _ => support::base(seen, "/project"),
    })
}

struct Kit {
    harness: Harness,
    state: Arc<State>,
    log: Log,
    config_dir: PathBuf,
    _home: opencode_util::temp::TempDir,
}

impl std::ops::Deref for Kit {
    type Target = Harness;
    fn deref(&self) -> &Self::Target {
        &self.harness
    }
}

impl Kit {
    fn new(config: Option<&str>) -> Self {
        let home = opencode_util::temp::tempdir().unwrap();
        let config_dir = home.path().join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        if let Some(config) = config {
            std::fs::write(config_dir.join("opencode.jsonc"), config).unwrap();
        }
        let state = Arc::new(State {
            integrations: Mutex::new(json!([])),
            providers: Mutex::new(json!([{
                "id": "opencode", "name": "OpenCode", "activation": "auto", "package": "opencode"
            }])),
            models: Mutex::new(json!([support::model("opencode", "free", "Free Model")])),
            pending_integration: Mutex::new(None),
            pending_provider: Mutex::new(None),
            pending_models: Mutex::new(Vec::new()),
        });
        let fake = server(state.clone());
        let log = fake.log();
        let deps = Deps {
            directory: "/project".into(),
            config: support::config(support::decode(
                r#"{ "theme": { "name": "opencode", "mode": "dark" }, "animations": false }"#,
            )),
            roots: support::roots(support::home_paths(home.path()), "test"),
            route: Route::Home,
            ..support::deps(Arc::new(fake))
        };
        let harness = support::mount_on(support::dark_app(100, 42), deps, Args::default());
        harness.tui.local.config_dir.replace(Some(config_dir.clone()));
        let loaded = harness.app.wait_until(WAIT, || {
            let local = &harness.tui.local;
            local.ready() && local.catalog_ready() && local.integrations().is_some()
        });
        assert!(loaded, "the catalog never loaded:\n{}", harness.app.text());
        Self { harness, state, log, config_dir, _home: home }
    }

    fn open(&self) {
        self.tui.keymap.dispatch("provider.manage", None);
        self.wait_for("Providers");
    }

    fn writes(&self) -> Vec<(String, String, Value)> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| seen.method != "GET")
            .map(|seen| (seen.method.clone(), seen.path.clone(), seen.body.clone()))
            .collect()
    }

    fn wait_for_any(&self, text: &str) -> String {
        let shown = self.app.wait_until(WAIT, || self.app.text().contains(text));
        assert!(shown, "{text:?} never showed:\n{}", self.app.text());
        self.app.text()
    }

    fn backspace(&self, count: usize) {
        for _ in 0..count {
            self.app.press("backspace");
        }
    }
}

fn parse_config(kit: &Kit) -> Value {
    let path = kit.config_dir.join("opencode.jsonc");
    let text = std::fs::read_to_string(path).unwrap();
    opencode_local::jsonc::parse(&text).unwrap()
}

fn config_text(kit: &Kit) -> String {
    std::fs::read_to_string(kit.config_dir.join("opencode.jsonc")).unwrap()
}

fn open_add_custom(kit: &Kit) {
    kit.open();
    kit.app.type_text("add custom provider");
    kit.wait_for("Add custom provider…");
    kit.app.press("return");
    kit.wait_for("Choose a preset");
}

#[test]
fn provider_hub_lists_providers_actions_and_opens_from_the_model_dialog() {
    let kit = Kit::new(Some(
        r#"{
  // keep this comment
  "providers": {
    "my-custom": {
      "name": "My Custom",
      "package": "@opencode/ai/providers/openai-compatible",
      "settings": { "baseURL": "https://custom.example/v1" },
      "models": { "m1": { "name": "m1" }, "m2": { "name": "m2" } }
    }
  }
}
"#,
    ));
    {
        *kit.state.integrations.lock().unwrap() = json!([{
            "id": "openai", "name": "OpenAI", "methods": [{ "type": "key", "label": "API key" }],
            "connections": [{ "type": "credential", "id": "cred_work", "label": "Work", "method": "key" }],
        }]);
        *kit.state.providers.lock().unwrap() = json!([
            { "id": "opencode", "name": "OpenCode", "activation": "auto", "package": "opencode" },
            { "id": "openai", "integrationID": "openai", "name": "OpenAI", "activation": "enabled", "package": "openai" },
        ]);
        *kit.state.models.lock().unwrap() =
            json!([support::model("opencode", "free", "Free Model"), support::model("openai", "gpt-4o", "GPT-4o"),]);
    }
    // Re-read the catalogs after seeding the server state.
    kit.tui.local.sync(&opencode_store::Changes::everything(&kit.tui.data));
    let loaded = kit.app.wait_until(WAIT, || {
        kit.tui.local.integrations().is_some_and(|list| !list.is_empty())
            && kit.tui.local.providers(|providers| providers.iter().any(|p| p.id.0 == "openai"))
            && kit.tui.local.models(|models| models.iter().any(|m| m.id == "gpt-4o"))
    });
    assert!(loaded, "seeded catalogs never loaded:\n{}", kit.app.text());

    let command = kit
        .tui
        .keymap
        .commands()
        .into_iter()
        .find(|command| command.id == "provider.manage")
        .expect("provider.manage is not registered");
    assert_eq!(command.title.as_deref(), Some("Manage providers"));
    assert_eq!(command.group.as_deref(), Some("Integration"));
    assert!(command.palette);
    let slash = command.slash.expect("provider.manage has a slash");
    assert_eq!(slash.name, "providers");
    assert_eq!(slash.aliases, ["provider"]);

    kit.open();
    let screen = kit.wait_for_any("Add provider…");
    assert!(screen.contains("Add custom provider…"), "{screen}");
    assert!(screen.contains("OpenAI"), "{screen}");
    assert!(screen.contains("Work"), "{screen}");
    assert!(screen.contains("My Custom"), "{screen}");
    assert!(screen.contains("custom.example"), "{screen}");
    assert!(screen.contains("Custom providers"), "{screen}");
    assert!(screen.contains("Connected"), "{screen}");
    assert!(screen.contains("Custom"), "{screen}");
    assert!(screen.contains("1 model"), "{screen}");
    assert!(screen.contains("2 models"), "{screen}");
    kit.app.press("escape");
    assert!(!kit.tui.dialogs.is_open());

    // The model picker's provider action opens the provider hub instead of the integration list.
    model::show(&kit.tui.local, None);
    kit.wait_for("Search models");
    kit.app.press("ctrl+a");
    kit.wait_for_any("Add custom provider…");
    assert!(kit.app.text().contains("Providers"), "{}", kit.app.text());
}

#[test]
fn custom_provider_wizard_validates_and_saves_a_provider_with_a_credential() {
    let kit = Kit::new(None);
    *kit.state.pending_integration.lock().unwrap() = Some(json!({
        "id": "my-local", "name": "My Local", "methods": [{ "type": "key", "label": "API key" }], "connections": []
    }));
    *kit.state.pending_provider.lock().unwrap() = Some(json!({
        "id": "my-local", "integrationID": "my-local", "name": "My Local", "activation": "enabled",
        "package": "@opencode/ai/providers/openai-compatible"
    }));
    *kit.state.pending_models.lock().unwrap() =
        vec![support::model("my-local", "llama3.2", "llama3.2"), support::model("my-local", "qwen2.5", "qwen2.5")];
    open_add_custom(&kit);
    for preset in ["OpenAI-compatible", "OpenRouter", "Ollama", "LM Studio", "vLLM", "LiteLLM"] {
        assert!(kit.app.text().contains(preset), "{preset} missing:\n{}", kit.app.text());
    }
    kit.app.press("return");
    kit.wait_for("Provider name");
    kit.backspace("OpenAI-compatible".len());
    kit.app.type_text("My Local");
    kit.app.press("return");

    kit.wait_for("Provider id");
    assert!(kit.wait_for_any("my-local").contains("Step 2 of 5"));
    kit.backspace("my-local".len());
    kit.app.type_text("Bad ID!");
    kit.app.press("return");
    kit.wait_for_any("Use lowercase letters");
    kit.backspace("Bad ID!".len());
    kit.app.type_text("my-local");
    kit.app.press("return");

    kit.wait_for("Base URL");
    kit.app.type_text("ftp://bad");
    kit.app.press("return");
    kit.wait_for_any("must start with http");
    kit.backspace("ftp://bad".len());
    kit.app.type_text("http://localhost:11434/v1");
    kit.app.press("return");

    kit.wait_for("API key");
    kit.app.type_text("sk-super-secret");
    let screen = kit.wait_for_any("•");
    assert!(!screen.contains("sk-super-secret"), "the API key leaked on screen:\n{screen}");
    kit.app.press("return");

    kit.wait_for("Models");
    kit.app.press("return");
    kit.wait_for_any("Enter at least one model ID");
    kit.app.type_text("llama3.2, qwen2.5");
    kit.app.press("return");

    let screen = kit.wait_for_any("Added provider My Local");
    assert!(screen.contains("Open model picker"), "{screen}");

    let config = parse_config(&kit);
    let entry = &config["providers"]["my-local"];
    assert_eq!(entry["name"], "My Local", "{entry}");
    assert_eq!(entry["package"], "@opencode/ai/providers/openai-compatible", "{entry}");
    assert_eq!(entry["settings"]["baseURL"], "http://localhost:11434/v1", "{entry}");
    assert_eq!(entry["models"], json!({ "llama3.2": { "name": "llama3.2" }, "qwen2.5": { "name": "qwen2.5" } }));
    assert!(entry["settings"].get("apiKey").is_none(), "{entry}");
    assert!(!config_text(&kit).contains("sk-super-secret"), "the key was written to config");
    let key_writes: Vec<_> = kit.writes().into_iter().filter(|(_, path, _)| path.ends_with("/connect/key")).collect();
    assert_eq!(key_writes.len(), 1, "{key_writes:?}");
    assert_eq!(key_writes[0].2["key"], "sk-super-secret");
}

#[test]
fn custom_provider_wizard_falls_back_to_config_when_no_integration_appears() {
    let kit = Kit::new(None);
    open_add_custom(&kit);
    kit.app.press("return");
    kit.wait_for("Provider name");
    kit.backspace("OpenAI-compatible".len());
    kit.app.type_text("Local Fallback");
    kit.app.press("return");
    kit.wait_for("Provider id");
    assert!(kit.wait_for_any("local-fallback").contains("local-fallback"));
    kit.app.press("return");
    kit.wait_for("Base URL");
    kit.app.type_text("http://localhost:8000/v1");
    kit.app.press("return");
    kit.wait_for("API key");
    kit.app.type_text("sk-fallback");
    assert!(!kit.wait_for_any("•").contains("sk-fallback"));
    kit.app.press("return");
    kit.wait_for("Models");
    kit.app.type_text("local-model");
    kit.app.press("return");

    kit.wait_for_any("Added provider Local Fallback");
    let config = parse_config(&kit);
    let entry = &config["providers"]["local-fallback"];
    assert_eq!(entry["settings"]["baseURL"], "http://localhost:8000/v1", "{entry}");
    assert_eq!(entry["settings"]["apiKey"], "sk-fallback", "{entry}");
    assert_eq!(entry["models"], json!({ "local-model": { "name": "local-model" } }));
    assert!(kit.writes().iter().all(|(_, path, _)| !path.ends_with("/connect/key")));
}

#[test]
fn custom_provider_edits_and_double_press_delete_preserves_other_providers_and_comments() {
    let kit = Kit::new(Some(
        r#"{
  // keep this comment
  "providers": {
    "edit-me": {
      "name": "Edit Me",
      "package": "@opencode/ai/providers/openai-compatible",
      "settings": { "baseURL": "https://old.example/v1", "apiKey": "sk-old" },
      "models": { "old-model": { "name": "old-model" } }
    },
    "keep-me": {
      "name": "Keep Me",
      "package": "@opencode/ai/providers/openai-compatible",
      "settings": { "baseURL": "https://keep.example/v1" },
      "models": { "keep": { "name": "keep" } }
    }
  }
}
"#,
    ));
    *kit.state.integrations.lock().unwrap() = json!([{
        "id": "edit-me", "name": "Edit Me", "methods": [{ "type": "key", "label": "API key" }],
        "connections": [{ "type": "credential", "id": "cred_edit", "label": "Personal", "method": "key" }],
    }]);
    kit.tui.local.sync(&opencode_store::Changes::everything(&kit.tui.data));
    assert!(kit.app.wait_until(WAIT, || kit.tui.local.integration("edit-me").is_some()));

    kit.open();
    kit.app.type_text("edit me");
    kit.wait_for("Edit Me");
    kit.app.press("return");
    kit.wait_for("Edit provider…");
    kit.app.type_text("edit provider");
    kit.wait_for("Edit provider…");
    kit.app.press("return");
    kit.wait_for("Provider name");
    kit.backspace("Edit Me".len());
    kit.app.type_text("Edited Provider");
    kit.app.press("return");
    kit.wait_for("Base URL");
    kit.backspace("https://old.example/v1".len());
    kit.app.type_text("https://new.example/v1");
    kit.app.press("return");
    kit.wait_for("API key");
    // Empty keeps the existing key.
    kit.app.press("return");
    kit.wait_for("Models");
    kit.backspace("old-model".len());
    kit.app.type_text("new-model, newer-model");
    kit.app.press("return");
    kit.wait_for_any("Updated provider Edited Provider");

    let config = parse_config(&kit);
    let entry = &config["providers"]["edit-me"];
    assert_eq!(entry["name"], "Edited Provider", "{entry}");
    assert_eq!(entry["settings"]["baseURL"], "https://new.example/v1", "{entry}");
    assert_eq!(entry["settings"]["apiKey"], "sk-old", "{entry}");
    assert_eq!(
        entry["models"],
        json!({ "new-model": { "name": "new-model" }, "newer-model": { "name": "newer-model" } })
    );
    assert!(config["providers"].get("keep-me").is_some());
    assert!(config_text(&kit).contains("// keep this comment"));

    // Open the provider again and confirm delete needs a second press.
    kit.open();
    kit.app.type_text("edited provider");
    kit.wait_for("Edited Provider");
    kit.app.press("return");
    kit.wait_for("Delete provider…");
    kit.app.type_text("delete provider");
    kit.wait_for("Delete provider…");
    kit.app.press("return");
    kit.wait_for_any("Press enter again to delete Edited Provider");
    assert!(parse_config(&kit)["providers"].get("edit-me").is_some());
    kit.app.press("return");
    kit.wait_for_any("Removed provider Edited Provider");
    let config = parse_config(&kit);
    assert!(config["providers"].get("edit-me").is_none(), "{config}");
    assert!(config["providers"].get("keep-me").is_some(), "{config}");
    assert!(config_text(&kit).contains("// keep this comment"));
    let removed = kit
        .writes()
        .iter()
        .filter(|(method, path, _)| method == "DELETE" && path.starts_with("/api/credential/"))
        .count();
    assert_eq!(removed, 1, "{:?}", kit.writes());
}

#[test]
fn closing_the_provider_hub_or_wizard_discards_the_draft() {
    let kit = Kit::new(None);
    open_add_custom(&kit);
    kit.app.press("escape");
    assert!(!kit.tui.dialogs.is_open());
    assert!(!kit.config_dir.join("opencode.jsonc").exists());

    open_add_custom(&kit);
    kit.app.press("return");
    kit.wait_for("Provider name");
    kit.app.type_text("Draft");
    kit.app.press("escape");
    assert!(!kit.tui.dialogs.is_open());
    assert!(!kit.config_dir.join("opencode.jsonc").exists());
}
