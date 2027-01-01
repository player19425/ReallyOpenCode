//! End-to-end integration catalog, connect-key and credential HTTP/event tests.

use std::time::Duration;

use opencode_server::api;
use opencode_server::{AppState, ServerOptions};
use serde_json::{Value, json};
use tokio::net::TcpListener;

struct TestServer {
    base: String,
    client: reqwest::Client,
    events: tokio::sync::broadcast::Receiver<String>,
    _dir: tempfile::TempDir,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn start() -> TestServer {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("opencode.json"),
        json!({
            "providers": {
                "testint": {
                    "name": "Test Integration",
                    "env": ["TESTINT_API_KEY"],
                    "settings": { "baseURL": "http://localhost:9995/v1" },
                    "models": { "m": { "name": "Test Model" } }
                }
            }
        })
        .to_string(),
    )
    .expect("write config");
    let db = dir.path().join("test.db");
    let options = ServerOptions {
        directory: dir.path().to_path_buf(),
        hostname: "127.0.0.1".to_string(),
        port: 0,
        password: None,
        database: Some(db),
        ephemeral: false,
        version: "test".to_string(),
        stdio: false,
    };
    let state = AppState::new(options).expect("state");
    let events = state.events().subscribe();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let port = listener.local_addr().unwrap().port();
    let app = api::router(state);
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    TestServer {
        base: format!("http://127.0.0.1:{port}"),
        client,
        events,
        _dir: dir,
        handle,
    }
}

impl TestServer {
    async fn get_json(&self, path: &str) -> Value {
        self.client
            .get(format!("{}{path}", self.base))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn drain_events(&mut self) {
        while self.events.try_recv().is_ok() {}
    }

    async fn wait_for_events(&mut self, wanted: &[&str]) -> Vec<Value> {
        let mut found: Vec<Value> = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while found.len() < wanted.len() {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let payload = tokio::time::timeout(remaining, self.events.recv())
                .await
                .expect("timed out waiting for events")
                .expect("event bus closed");
            let event: Value = serde_json::from_str(&payload).expect("event json");
            let event_type = event["type"].as_str().unwrap_or("");
            if wanted.contains(&event_type) && !found.iter().any(|item| item["type"] == event_type)
            {
                found.push(event);
            }
        }
        found
    }
}

#[tokio::test]
async fn integrations_and_credentials_round_trip_with_events() {
    let mut server = start().await;

    // Clear any credentials imported from the developer machine's auth.json.
    let existing = server.get_json("/api/credential").await;
    if let Some(items) = existing["data"].as_array() {
        for item in items {
            if let Some(id) = item["id"].as_str() {
                let response = server
                    .client
                    .delete(format!("{}/api/credential/{id}", server.base))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), 204);
            }
        }
    }
    let cleared = server.get_json("/api/credential").await;
    assert_eq!(cleared["data"], json!([]));
    server.drain_events().await;

    // Integration catalog includes built-ins and the configured custom provider.
    let integrations = server.get_json("/api/integration").await;
    assert!(integrations["location"]["directory"].is_string());
    let list = integrations["data"].as_array().expect("integrations array");
    for id in [
        "opencode",
        "openai",
        "anthropic",
        "google",
        "openrouter",
        "testint",
    ] {
        let item = list
            .iter()
            .find(|item| item["id"] == id)
            .unwrap_or_else(|| panic!("missing integration {id}: {list:?}"));
        let methods = item["methods"].as_array().expect("methods");
        assert!(
            methods.iter().any(|method| method["type"] == "key"),
            "{id} should advertise key method"
        );
        assert!(
            item["connections"].is_array(),
            "{id} connections should be an array"
        );
    }
    let custom = list.iter().find(|item| item["id"] == "testint").unwrap();
    assert_eq!(custom["name"], "Test Integration");
    assert!(custom["methods"].as_array().unwrap().iter().any(|method| {
        method["type"] == "env" && method["names"] == json!(["TESTINT_API_KEY"])
    }));

    let single = server.get_json("/api/integration/testint").await;
    assert_eq!(single["data"]["id"], "testint");
    let missing = server
        .client
        .get(format!("{}/api/integration/does-not-exist", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
    let missing_body: Value = missing.json().await.unwrap();
    assert_eq!(missing_body["_tag"], "IntegrationNotFoundError");
    assert_eq!(missing_body["integrationID"], "does-not-exist");

    // POST /api/integration/{id}/connect/key creates a key credential and emits events.
    server.drain_events().await;
    let connected = server
        .client
        .post(format!(
            "{}/api/integration/testint/connect/key",
            server.base
        ))
        .json(&json!({ "key": "sk-connect", "answer": { "region": "eu" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(connected.status(), 204);
    let events = server
        .wait_for_events(&[
            "credential.updated",
            "credential.switched",
            "integration.updated",
            "provider.updated",
            "model.updated",
        ])
        .await;
    for event in &events {
        match event["type"].as_str().unwrap() {
            "credential.updated" | "credential.switched" => {
                assert_eq!(event["data"]["integrationID"], "testint");
                assert!(event["data"]["credentialID"].is_string());
                assert!(event.get("location").is_none(), "{event}");
            }
            "integration.updated" | "provider.updated" | "model.updated" => {
                assert!(event["location"]["directory"].is_string(), "{event}");
            }
            other => panic!("unexpected event {other}"),
        }
    }

    let credentials = server.get_json("/api/credential").await;
    let entries = credentials["data"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    let first = &entries[0];
    let first_id = first["id"].as_str().unwrap().to_string();
    assert!(first_id.starts_with("cred_"));
    assert_eq!(first["integrationID"], "testint");
    assert_eq!(first["label"], "Test Integration");
    assert_eq!(first["active"], true);
    assert_eq!(first["value"]["type"], "key");
    assert_eq!(first["value"]["key"], "sk-connect");
    assert_eq!(first["value"]["metadata"], json!({ "region": "eu" }));

    let integration = server.get_json("/api/integration/testint").await;
    let connection = &integration["data"]["connections"][0];
    assert_eq!(connection["type"], "credential");
    assert_eq!(connection["id"], first_id);
    assert_eq!(connection["label"], "Test Integration");
    assert_eq!(connection["method"], "key");

    // Provider catalog entries expose integrationID so the TUI can group them.
    let providers = server.get_json("/api/provider").await;
    let test_provider = providers["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|provider| provider["id"] == "testint")
        .expect("configured provider listed");
    assert_eq!(test_provider["integrationID"], "testint");
    assert_eq!(test_provider["activation"], "enabled");

    // POST /api/credential creates a second credential without activating it.
    let created = server
        .client
        .post(format!("{}/api/credential", server.base))
        .json(&json!({
            "id": "cred_second",
            "integrationID": "testint",
            "label": "second",
            "value": { "type": "key", "key": "sk-second" },
            "activate": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200);
    let created_body: Value = created.json().await.unwrap();
    assert_eq!(created_body["data"]["id"], "cred_second");
    assert_eq!(created_body["data"]["active"], false);
    assert_eq!(created_body["data"]["value"]["key"], "sk-second");

    let duplicate = server
        .client
        .post(format!("{}/api/credential", server.base))
        .json(&json!({
            "id": "cred_second",
            "integrationID": "testint",
            "value": { "type": "key", "key": "other" }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(duplicate.status(), 409);
    let duplicate_body: Value = duplicate.json().await.unwrap();
    assert_eq!(duplicate_body["_tag"], "ConflictError");
    assert_eq!(duplicate_body["resource"], "cred_second");

    let invalid = server
        .client
        .post(format!("{}/api/credential", server.base))
        .json(&json!({
            "integrationID": "testint",
            "value": { "type": "key" }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 400);
    let invalid_body: Value = invalid.json().await.unwrap();
    assert_eq!(invalid_body["_tag"], "InvalidRequestError");

    // Credential listing keeps the selected credential last.
    let listed = server.get_json("/api/credential").await;
    let listed = listed["data"].as_array().unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed.last().unwrap()["id"], first_id);
    assert_eq!(listed.last().unwrap()["active"], true);

    // PATCH label.
    let patched = server
        .client
        .patch(format!("{}/api/credential/cred_second", server.base))
        .json(&json!({ "label": "renamed" }))
        .send()
        .await
        .unwrap();
    assert_eq!(patched.status(), 204);
    let listed = server.get_json("/api/credential").await;
    assert!(
        listed["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == "cred_second" && item["label"] == "renamed")
    );

    // Activate switches the selected credential and emits credential.switched.
    server.drain_events().await;
    let activated = server
        .client
        .post(format!(
            "{}/api/credential/cred_second/activate",
            server.base
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(activated.status(), 204);
    let events = server.wait_for_events(&["credential.switched"]).await;
    assert_eq!(events[0]["data"]["integrationID"], "testint");
    assert_eq!(events[0]["data"]["credentialID"], "cred_second");
    let listed = server.get_json("/api/credential").await;
    let active = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["active"] == true)
        .unwrap();
    assert_eq!(active["id"], "cred_second");

    // Removing the active credential promotes the remaining one and emits switched.
    server.drain_events().await;
    let removed = server
        .client
        .delete(format!("{}/api/credential/cred_second", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(removed.status(), 204);
    let events = server
        .wait_for_events(&["credential.updated", "credential.switched"])
        .await;
    let switched = events
        .iter()
        .find(|event| event["type"] == "credential.switched")
        .unwrap();
    assert_eq!(switched["data"]["credentialID"], first_id);
    let listed = server.get_json("/api/credential").await;
    let listed = listed["data"].as_array().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["id"], first_id);
    assert_eq!(listed[0]["active"], true);

    // Removing the last credential emits switched with null.
    server.drain_events().await;
    let removed = server
        .client
        .delete(format!("{}/api/credential/{first_id}", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(removed.status(), 204);
    let events = server
        .wait_for_events(&["credential.updated", "credential.switched"])
        .await;
    let switched = events
        .iter()
        .find(|event| event["type"] == "credential.switched")
        .unwrap();
    assert!(switched["data"]["credentialID"].is_null());

    // Unknown integration connect key is a 404; missing key is a 400.
    let missing = server
        .client
        .post(format!(
            "{}/api/integration/unknown/connect/key",
            server.base
        ))
        .json(&json!({ "key": "x" }))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
    let missing_body: Value = missing.json().await.unwrap();
    assert_eq!(missing_body["_tag"], "IntegrationNotFoundError");
    let bad_key = server
        .client
        .post(format!(
            "{}/api/integration/testint/connect/key",
            server.base
        ))
        .json(&json!({ "label": "x" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_key.status(), 400);
    let bad_key_body: Value = bad_key.json().await.unwrap();
    assert_eq!(bad_key_body["_tag"], "InvalidRequestError");
}
