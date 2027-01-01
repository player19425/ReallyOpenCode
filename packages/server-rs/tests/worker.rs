//! HTTP tests for the PC worker bridge endpoints.

use std::time::Duration;

use base64::Engine;
use opencode_server::api;
use opencode_server::{AppState, ServerOptions};
use serde_json::{Value, json};
use tokio::net::TcpListener;

struct TestServer {
    base: String,
    client: reqwest::Client,
    state: AppState,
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
    let app = api::router(state.clone());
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
        state,
        _dir: dir,
        handle,
    }
}

fn auth(pass: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("opencode:{pass}"))
    )
}

#[tokio::test]
async fn worker_routes_require_auth_when_password_is_set() {
    let server = start(Some("secret")).await;
    let unauthorized = server
        .client
        .get(format!("{}/api/experimental/worker", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), 401);

    let poll_unauthorized = server
        .client
        .post(format!("{}/api/experimental/worker/poll", server.base))
        .json(&json!({
            "workerID": "pc-1",
            "roots": [{"remoteRoot": "/srv/pc"}],
            "tools": ["read"],
            "waitMs": 0
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(poll_unauthorized.status(), 401);

    let result_unauthorized = server
        .client
        .post(format!("{}/api/experimental/worker/result", server.base))
        .json(&json!({"workerID": "pc-1", "callID": "x", "ok": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(result_unauthorized.status(), 401);

    let authorized = server
        .client
        .get(format!("{}/api/experimental/worker", server.base))
        .header("authorization", auth("secret"))
        .send()
        .await
        .unwrap();
    assert_eq!(authorized.status(), 200);
    let body: Value = authorized.json().await.unwrap();
    assert_eq!(body["data"], json!([]));
}

#[tokio::test]
async fn poll_dispatch_result_http_roundtrip_and_list() {
    let server = start(None).await;
    let poll_body = json!({
        "workerID": "pc-1",
        "name": "Gaming PC",
        "roots": [{"remoteRoot": "/srv/pc/proj/"}],
        "tools": ["read", "write", "bash"],
        "waitMs": 5000
    });
    let poll_client = server.client.clone();
    let poll_url = format!("{}/api/experimental/worker/poll", server.base);
    let poll = tokio::spawn(async move {
        let response = poll_client
            .post(poll_url)
            .json(&poll_body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body: Value = response.json().await.unwrap();
        body["call"].clone()
    });
    tokio::time::sleep(Duration::from_millis(60)).await;

    let workers: Value = server
        .client
        .get(format!("{}/api/experimental/worker", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(workers["data"][0]["workerID"], "pc-1");
    assert_eq!(workers["data"][0]["name"], "Gaming PC");
    assert_eq!(workers["data"][0]["online"], true);
    assert_eq!(workers["data"][0]["roots"], json!(["/srv/pc/proj/"]));
    assert_eq!(
        workers["data"][0]["tools"],
        json!(["read", "write", "bash"])
    );

    let registry = server.state.workers().clone();
    let dispatch_registry = registry.clone();
    let dispatch = tokio::spawn(async move {
        let target = match dispatch_registry.route("/srv/pc/proj/src", "read") {
            opencode_server::worker::Route::Worker(target) => target,
            other => panic!("expected worker route, got {other:?}"),
        };
        dispatch_registry
            .dispatch(
                &target,
                "read",
                json!({"path": "src/main.rs"}),
                "/srv/pc/proj/src",
            )
            .await
    });

    let call = poll.await.unwrap();
    assert_eq!(call["tool"], "read");
    assert_eq!(call["directory"], "/srv/pc/proj/src");
    assert_eq!(call["input"]["path"], "src/main.rs");
    let call_id = call["id"].as_str().unwrap().to_string();

    // Unknown call is 404.
    let unknown = server
        .client
        .post(format!("{}/api/experimental/worker/result", server.base))
        .json(&json!({
            "workerID": "pc-1",
            "callID": "missing",
            "ok": true,
            "output": "x"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 404);

    // Wrong worker is rejected without consuming the call.
    let wrong = server
        .client
        .post(format!("{}/api/experimental/worker/result", server.base))
        .json(&json!({
            "workerID": "pc-other",
            "callID": call_id,
            "ok": true,
            "output": "x"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 403);

    let completed = server
        .client
        .post(format!("{}/api/experimental/worker/result", server.base))
        .json(&json!({
            "workerID": "pc-1",
            "callID": call_id,
            "ok": true,
            "output": "fn main() {}",
            "metadata": {"lines": 1}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(completed.status(), 200);
    let result = dispatch.await.unwrap().expect("dispatch result");
    assert!(result.ok);
    assert_eq!(result.output.as_deref(), Some("fn main() {}"));
    assert_eq!(result.metadata, Some(json!({"lines": 1})));

    // Poll ended without another poll: worker is listed offline and routing fails clearly.
    let workers: Value = server
        .client
        .get(format!("{}/api/experimental/worker", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(workers["data"][0]["online"], false);
    match registry.route("/srv/pc/proj/src", "read") {
        opencode_server::worker::Route::Unavailable { message } => {
            assert!(message.contains("offline/unavailable"), "{message}");
        }
        other => panic!("expected unavailable, got {other:?}"),
    }
}

#[tokio::test]
async fn poll_validates_body_and_returns_null_on_timeout() {
    let server = start(None).await;
    let bad = server
        .client
        .post(format!("{}/api/experimental/worker/poll", server.base))
        .json(&json!({"workerID": "", "roots": [{"remoteRoot": "/x"}], "waitMs": 0}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 400);

    let no_roots = server
        .client
        .post(format!("{}/api/experimental/worker/poll", server.base))
        .json(&json!({"workerID": "pc-1", "roots": [], "waitMs": 0}))
        .send()
        .await
        .unwrap();
    assert_eq!(no_roots.status(), 400);

    let timeout = server
        .client
        .post(format!("{}/api/experimental/worker/poll", server.base))
        .json(&json!({
            "workerID": "pc-1",
            "roots": [{"remoteRoot": "/srv/pc"}],
            "tools": ["read"],
            "waitMs": 50
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(timeout.status(), 200);
    let body: Value = timeout.json().await.unwrap();
    assert!(body["call"].is_null());
}

#[tokio::test]
async fn worker_list_reports_capacity_and_delete_disconnects() {
    let server = start(None).await;
    let base = server.base.clone();
    let client = server.client.clone();
    let poll = tokio::spawn(async move {
        client
            .post(format!("{base}/api/experimental/worker/poll"))
            .json(&json!({
                "workerID": "pc-cap",
                "name": "Cap PC",
                "roots": [{"remoteRoot": "/srv/cap"}],
                "tools": ["read"],
                "waitMs": 5000,
                "concurrency": 3,
                "version": "0.3.1",
                "os": "linux",
                "arch": "x86_64"
            }))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    });
    tokio::time::sleep(Duration::from_millis(60)).await;
    let workers: Value = server
        .client
        .get(format!("{}/api/experimental/worker", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let worker = &workers["data"][0];
    assert_eq!(worker["workerID"], "pc-cap");
    assert_eq!(worker["availableSlots"], 1);
    assert_eq!(worker["concurrency"], 3);
    assert_eq!(worker["version"], "0.3.1");
    assert_eq!(worker["platform"], "linux/x86_64");
    assert!(worker["connectedAt"].as_f64().unwrap() > 0.0);

    let removed = server
        .client
        .delete(format!("{}/api/experimental/worker/pc-cap", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(removed.status(), 200);
    let body = poll.await.unwrap();
    assert!(body["call"].is_null());
    let after: Value = server
        .client
        .get(format!("{}/api/experimental/worker", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after["data"].as_array().unwrap().len(), 0);
    let missing = server
        .client
        .delete(format!("{}/api/experimental/worker/pc-cap", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
}
