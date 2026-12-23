//! End-to-end config entries and Config.Patch HTTP tests with an isolated global config dir.

use std::time::Duration;

use opencode_server::api;
use opencode_server::{AppState, ServerOptions};
use serde_json::{Value, json};
use tokio::net::TcpListener;

struct EnvGuard {
    key: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl EnvGuard {
    fn set(key: &'static str, value: &std::path::Path) -> Self {
        let previous = std::env::var_os(key);
        // SAFETY: this test binary contains a single test; no other thread reads this variable.
        unsafe { std::env::set_var(key, value) };
        Self { key, previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => unsafe { std::env::set_var(self.key, value) },
            None => unsafe { std::env::remove_var(self.key) },
        }
    }
}

async fn collect_events(
    mut rx: tokio::sync::broadcast::Receiver<String>,
    wanted: &[&str],
) -> Vec<Value> {
    let mut found: Vec<Value> = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while found.len() < wanted.len() {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let payload = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for events")
            .expect("event bus closed");
        let event: Value = serde_json::from_str(&payload).expect("event json");
        let event_type = event["type"].as_str().unwrap_or("");
        if wanted.contains(&event_type) && !found.iter().any(|item| item["type"] == event_type) {
            found.push(event);
        }
    }
    found
}

#[tokio::test]
async fn config_get_patch_preserves_jsonc_comments_and_reloads() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let root = tempfile::tempdir().expect("root");
    let project = root.path().join("project");
    let global = root.path().join("global");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&global).unwrap();
    let global_file = global.join("opencode.jsonc");
    std::fs::write(
        &global_file,
        r#"{
  // global comment preserved across patches
  "$schema": "https://opencode.ai/config.json",
  "providers": {
    "canonical": { "name": "Canonical" } // inline comment
  }
}
"#,
    )
    .unwrap();
    let project_file = project.join("opencode.jsonc");
    std::fs::write(
        &project_file,
        r#"{
  // project comment
  "providers": {
    "project-provider": {
      "name": "Project Provider",
      "settings": { "baseURL": "http://localhost:9996/v1" },
      "models": { "m": { "name": "M" } }
    }
  }
}
"#,
    )
    .unwrap();

    let _guard = EnvGuard::set("OPENCODE_CONFIG_DIR", &global);
    unsafe {
        std::env::remove_var("OPENCODE_CONFIG");
        std::env::remove_var("OPENCODE_CONFIG_CONTENT");
    }

    let db = root.path().join("test.db");
    let options = ServerOptions {
        directory: project.clone(),
        hostname: "127.0.0.1".to_string(),
        port: 0,
        password: None,
        database: Some(db),
        ephemeral: false,
        version: "test".to_string(),
        stdio: false,
    };
    let state = AppState::new(options).expect("state");
    let mut events = state.events().subscribe();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let port = listener.local_addr().unwrap().port();
    let app = api::router(state.clone());
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = format!("http://127.0.0.1:{port}");

    // GET /api/config returns document + directory entries from lowest to highest priority.
    let entries: Value = client
        .get(format!("{base}/api/config"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let entries = entries.as_array().expect("config entries array");
    assert!(entries.iter().any(|entry| entry["type"] == "directory"));
    let global_doc = entries
        .iter()
        .find(|entry| {
            entry["type"] == "document"
                && entry["path"]
                    .as_str()
                    .is_some_and(|path| path.ends_with("opencode.jsonc"))
                && entry["info"]["providers"]["canonical"]["name"] == "Canonical"
        })
        .expect("global config document");
    assert_eq!(
        global_doc["path"],
        json!(
            std::fs::canonicalize(&global_file)
                .unwrap()
                .to_string_lossy()
                .trim_start_matches(r"\\?\")
        )
    );
    let project_doc = entries
        .iter()
        .find(|entry| {
            entry["type"] == "document"
                && entry["info"]["providers"]["project-provider"]["name"] == "Project Provider"
        })
        .expect("project config document");
    assert_eq!(
        project_doc["info"]["providers"]["project-provider"]["settings"]["baseURL"],
        "http://localhost:9996/v1"
    );
    // Project documents come after global ones.
    let global_index = entries
        .iter()
        .position(|entry| entry == global_doc)
        .unwrap();
    let project_index = entries
        .iter()
        .position(|entry| entry == project_doc)
        .unwrap();
    assert!(project_index > global_index);

    // PATCH applies to the highest-precedence global file and preserves comments.
    while events.try_recv().is_ok() {}
    let patch = json!({
        "shell": "/bin/zsh",
        "agents": { "build": { "model": "openai/gpt-4.1-mini" } },
        "experimental": { "mcp_apps": true }
    });
    let response = client
        .patch(format!("{base}/api/experimental/config"))
        .json(&patch)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    let text = std::fs::read_to_string(&global_file).unwrap();
    assert!(
        text.contains("// global comment preserved across patches"),
        "{text}"
    );
    assert!(text.contains("// inline comment"), "{text}");
    let written: Value = serde_json::from_str(&opencode_server::config::strip_jsonc(&text))
        .expect("patched JSONC parses");
    assert_eq!(written["shell"], "/bin/zsh");
    assert_eq!(written["agents"]["build"]["model"], "openai/gpt-4.1-mini");
    assert_eq!(written["experimental"]["mcp_apps"], true);
    let collected = collect_events(
        events,
        &[
            "config.updated",
            "agent.updated",
            "provider.updated",
            "model.updated",
            "integration.updated",
        ],
    )
    .await;
    let mut events = state.events().subscribe();
    for event in &collected {
        assert_eq!(event["data"], json!({}));
        assert!(
            event["location"]["directory"].is_string(),
            "catalog event should carry location: {event}"
        );
    }

    // Invalid patches are rejected with the declared invalid-request error.
    let invalid = client
        .patch(format!("{base}/api/experimental/config"))
        .json(&json!({ "shell": 42 }))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 400);
    let invalid_body: Value = invalid.json().await.unwrap();
    assert_eq!(invalid_body["_tag"], "InvalidRequestError");

    // Files changed externally are picked up lazily by the config handler.
    let mut project_value: Value = serde_json::from_str(&opencode_server::config::strip_jsonc(
        &std::fs::read_to_string(&project_file).unwrap(),
    ))
    .unwrap();
    project_value["shell"] = json!("reloaded-shell");
    std::fs::write(
        &project_file,
        serde_json::to_string_pretty(&project_value).unwrap(),
    )
    .unwrap();
    while events.try_recv().is_ok() {}
    let entries: Value = client
        .get(format!("{base}/api/config"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let refreshed_project = entries
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["info"]["providers"]["project-provider"].is_object())
        .unwrap();
    assert_eq!(refreshed_project["info"]["shell"], "reloaded-shell");
    let reload_event = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("timed out waiting for config.updated")
        .expect("event bus closed");
    let reload_event: Value = serde_json::from_str(&reload_event).unwrap();
    assert_eq!(reload_event["type"], "config.updated");

    handle.abort();
}
