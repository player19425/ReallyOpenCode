//! End-to-end HTTP tests for the native server: real listener, real SQLite file, no external model calls.

use std::path::PathBuf;

use opencode_server::api;
use opencode_server::{AppState, ServerOptions};
use serde_json::{Value, json};
use tokio::net::TcpListener;

struct TestServer {
    base: String,
    client: reqwest::Client,
    _dir: tempfile::TempDir,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn start(password: Option<&str>) -> TestServer {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("test.db");
    let options = ServerOptions {
        directory: dir.path().to_path_buf(),
        hostname: "127.0.0.1".to_string(),
        port: 0,
        password: password.map(str::to_string),
        database: Some(db),
        ephemeral: false,
        version: "test".to_string(),
        stdio: false,
    };
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let state = AppState::new(options).expect("state");
    let app = api::router(state);
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    TestServer {
        base: format!("http://127.0.0.1:{port}"),
        client,
        _dir: dir,
        handle,
    }
}

fn auth(user: &str, pass: &str) -> String {
    use base64::Engine;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
    )
}

#[tokio::test]
async fn info_agents_models_and_location() {
    let server = start(None).await;
    let info: Value = server
        .client
        .get(format!("{}/api/info", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(info["version"], "test");
    assert_eq!(info["paths"]["tmp"].is_string(), true);

    let agents: Value = server
        .client
        .get(format!("{}/api/agent", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ids: Vec<&str> = agents["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["id"].as_str())
        .collect();
    assert!(ids.contains(&"build"));
    assert!(ids.contains(&"plan"));

    let location: Value = server
        .client
        .get(format!("{}/api/location", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(location["directory"].as_str().unwrap().len() > 0);
    assert!(
        location["project"]["id"]
            .as_str()
            .unwrap()
            .starts_with("proj_")
    );

    // Models endpoint must answer a location-wrapped list even with no configured providers.
    let models: Value = server
        .client
        .get(format!("{}/api/model", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(models["data"].is_array());
}

#[tokio::test]
async fn session_lifecycle_and_prompt_without_resume() {
    let server = start(None).await;

    // Create
    let created: Value = server
        .client
        .post(format!("{}/api/session", server.base))
        .json(&json!({ "title": "Native test" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let session = &created["data"];
    let id = session["id"].as_str().expect("session id").to_string();
    assert!(id.starts_with("ses_"));
    assert_eq!(session["title"], "Native test");
    assert!(session["location"]["directory"].is_string());
    assert!(session["time"]["created"].as_f64().is_some());

    // Get
    let fetched: Value = server
        .client
        .get(format!("{}/api/session/{id}", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(fetched["data"]["id"], id);

    // List
    let listed: Value = server
        .client
        .get(format!("{}/api/session?search=Native", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed["data"].as_array().unwrap().len(), 1);

    // Prompt with resume=false admits without running the model.
    let prompt: Value = server
        .client
        .post(format!("{}/api/session/{id}/prompt", server.base))
        .json(&json!({ "text": "Hello native", "resume": false }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(prompt["data"]["type"], "user");
    assert_eq!(prompt["data"]["payload"]["text"], "Hello native");

    // resume=false keeps the item pending in the inbox.
    let inbox: Value = server
        .client
        .get(format!("{}/api/session/{id}/inbox", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        inbox["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["payload"]["text"] == "Hello native")
    );

    // A prompt with resume enabled delivers the user message before the runner starts (the runner itself fails
    // gracefully without provider credentials in tests).
    let prompt2: Value = server
        .client
        .post(format!("{}/api/session/{id}/prompt", server.base))
        .json(&json!({ "text": "Run please" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(prompt2["data"]["payload"]["text"], "Run please");

    let messages: Value = server
        .client
        .get(format!("{}/api/session/{id}/message", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let msgs = messages["data"].as_array().unwrap();
    assert!(
        msgs.iter()
            .any(|m| m["type"] == "user" && m["text"] == "Run please")
    );

    // Interrupt is a safe no-op for an idle session.
    let interrupt: Value = server
        .client
        .post(format!("{}/api/session/{id}/interrupt", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(interrupt["interrupted"].is_boolean());

    // Rename
    let response = server
        .client
        .patch(format!("{}/api/session/{id}", server.base))
        .json(&json!({ "title": "Renamed" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    let fetched: Value = server
        .client
        .get(format!("{}/api/session/{id}", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(fetched["data"]["title"], "Renamed");

    // Delete
    let response = server
        .client
        .delete(format!("{}/api/session/{id}", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 204);
    let missing = server
        .client
        .get(format!("{}/api/session/{id}", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
}

#[tokio::test]
async fn basic_auth_is_enforced_when_password_is_set() {
    let server = start(Some("secret")).await;
    let unauthorized = server
        .client
        .get(format!("{}/api/info", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), 401);

    let authorized = server
        .client
        .get(format!("{}/api/info", server.base))
        .header("authorization", auth("opencode", "secret"))
        .send()
        .await
        .unwrap();
    assert_eq!(authorized.status(), 200);

    // auth_token query parameter carries base64 credentials too.
    use base64::Engine;
    let token = base64::engine::general_purpose::STANDARD.encode("opencode:secret");
    let via_query = server
        .client
        .get(format!("{}/api/info?auth_token={token}", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(via_query.status(), 200);
}

#[tokio::test]
async fn fs_list_find_read_round_trip() {
    let server = start(None).await;
    let dir = server._dir.path();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();

    let listed: Value = server
        .client
        .get(format!("{}/api/fs/list", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let entries = listed["data"].as_array().unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e["path"] == "src" && e["type"] == "directory")
    );

    let found: Value = server
        .client
        .get(format!("{}/api/fs/find?query=main", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        found["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["path"] == "src/main.rs")
    );

    let text = server
        .client
        .get(format!("{}/api/fs/read/src/main.rs", server.base))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(text, "fn main() {}\n");

    let traversal = server
        .client
        .get(format!("{}/api/fs/read/..%2F..%2FCargo.toml", server.base))
        .send()
        .await
        .unwrap();
    assert!(traversal.status().is_client_error());
}

#[tokio::test]
async fn environment_upload_drives_shell_and_tui_fallback_routes_report_declared_errors() {
    let server = start(None).await;

    let created: Value = server
        .client
        .post(format!("{}/api/session", server.base))
        .json(&json!({ "title": "Env test" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["data"]["id"].as_str().unwrap().to_string();

    // The TUI's local/standalone prompt flow uploads the terminal environment before sending.
    let uploaded = server
        .client
        .put(format!("{}/api/session/{id}/environment", server.base))
        .json(&json!({ "variables": { "OPENCODE_API_TEST": "api-value" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(uploaded.status(), 204);
    assert!(uploaded.bytes().await.unwrap().is_empty());

    // Unknown sessions keep the declared SessionNotFoundError for the client.
    let missing = server
        .client
        .put(format!("{}/api/session/ses_missing/environment", server.base))
        .json(&json!({ "variables": {} }))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
    let missing: Value = missing.json().await.unwrap();
    assert_eq!(missing["_tag"], "SessionNotFoundError");
    assert_eq!(missing["sessionID"], "ses_missing");

    let invalid = server
        .client
        .put(format!("{}/api/session/{id}/environment", server.base))
        .json(&json!({ "variables": { "BAD": 3 } }))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 400);

    // TUI new-session commit also switches the model before prompting.
    let switched = server
        .client
        .post(format!("{}/api/session/{id}/model", server.base))
        .json(&json!({ "model": { "providerID": "fake", "id": "m" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(switched.status(), 204);

    #[cfg(windows)]
    let command = "Write-Output \"$env:OPENCODE_API_TEST $env:OPENCODE_SESSION_ID\"";
    #[cfg(not(windows))]
    let command = "printf '%s %s' \"$OPENCODE_API_TEST\" \"$OPENCODE_SESSION_ID\"";
    let shell = server
        .client
        .post(format!("{}/api/session/{id}/shell", server.base))
        .json(&json!({ "command": command }))
        .send()
        .await
        .unwrap();
    assert_eq!(shell.status(), 204);

    let messages: Value = server
        .client
        .get(format!(
            "{}/api/session/{id}/message?limit=20&order=desc",
            server.base
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let shell_message = messages["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["type"] == "shell")
        .expect("shell message stored");
    let output = shell_message["output"]["output"].as_str().unwrap();
    assert!(output.contains("api-value"), "output was: {output}");
    assert!(output.contains(&id), "output was: {output}");

    // Missing media is a declared FileNotFoundError, not the generic fallback 404.
    let media = server
        .client
        .get(format!("{}/api/experimental/media/abc123", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(media.status(), 404);
    let media: Value = media.json().await.unwrap();
    assert_eq!(media["_tag"], "FileNotFoundError");

    // Form reply/cancel on a nonexistent form lets the TUI settle it (id must match).
    let reply = server
        .client
        .post(format!(
            "{}/api/session/{id}/form/frm_missing/reply",
            server.base
        ))
        .json(&json!({ "answer": {} }))
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), 404);
    let reply: Value = reply.json().await.unwrap();
    assert_eq!(reply["_tag"], "FormNotFoundError");
    assert_eq!(reply["id"], "frm_missing");
    let cancel = server
        .client
        .delete(format!(
            "{}/api/session/{id}/form/frm_missing",
            server.base
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(cancel.status(), 404);
    let cancel: Value = cancel.json().await.unwrap();
    assert_eq!(cancel["_tag"], "FormNotFoundError");
    assert_eq!(cancel["id"], "frm_missing");
}

#[tokio::test]
async fn message_list_defaults_to_newest_first_and_follows_cursors() {
    let server = start(None).await;
    let created: Value = server
        .client
        .post(format!("{}/api/session", server.base))
        .json(&json!({ "title": "Paging" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["data"]["id"].as_str().unwrap().to_string();

    for model in ["m1", "m2", "m3"] {
        let response = server
            .client
            .post(format!("{}/api/session/{id}/model", server.base))
            .json(&json!({ "model": { "providerID": "fake", "id": model } }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 204);
    }

    // No `order` matches OpenCode: the newest page first, with a cursor to older messages.
    let head: Value = server
        .client
        .get(format!("{}/api/session/{id}/message?limit=2", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let head_items = head["data"].as_array().unwrap();
    assert_eq!(head_items.len(), 2);
    assert_eq!(head_items[0]["type"], "model-switched");
    assert_eq!(head_items[0]["model"]["id"], "m3");
    assert_eq!(head_items[1]["model"]["id"], "m2");
    let next = head["cursor"]["next"].as_str().expect("older cursor");
    let older: Value = server
        .client
        .get(format!(
            "{}/api/session/{id}/message?limit=2&cursor={}",
            server.base,
            urlencode(next)
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let older_items = older["data"].as_array().unwrap();
    assert_eq!(older_items.len(), 1);
    assert_eq!(older_items[0]["model"]["id"], "m1");
    assert!(older["cursor"].get("next").is_none());
    assert!(older["cursor"].get("previous").is_some());

    // Explicit ascending order lists the other way and its older cursor lives on `previous`.
    let asc: Value = server
        .client
        .get(format!(
            "{}/api/session/{id}/message?limit=2&order=asc",
            server.base
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let asc_items = asc["data"].as_array().unwrap();
    assert_eq!(asc_items[0]["model"]["id"], "m1");
    assert_eq!(asc_items[1]["model"]["id"], "m2");
    assert!(asc["cursor"].get("next").is_some());

    // Type filtering keeps the cursor contract.
    let users: Value = server
        .client
        .get(format!("{}/api/session/{id}/message?type=user", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(users["data"].as_array().unwrap().is_empty());
    assert_eq!(users["cursor"], json!({}));
}

#[tokio::test]
async fn catalogs_answer_the_requested_location() {
    let server = start(None).await;
    let requested = "C:/Users/test/legacy-project";
    let query = format!("location[directory]={}", urlencode(requested));
    for path in ["/api/agent", "/api/model", "/api/provider", "/api/command", "/api/skill"] {
        let body: Value = server
            .client
            .get(format!("{}{path}?{query}", server.base))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["location"]["directory"], requested, "{path}");
    }
    let info: Value = server
        .client
        .get(format!("{}/api/location?{query}", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(info["directory"], requested);
    assert!(info["project"]["id"].is_string());
    // Without a location query the server still answers with its own directory.
    let body: Value = server
        .client
        .get(format!("{}/api/agent", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(body["location"]["directory"], requested);
}

fn urlencode(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

#[allow(dead_code)]
fn _pathbuf() -> PathBuf {
    PathBuf::new()
}
