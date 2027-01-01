//! End-to-end HTTP tests for the experimental background job routes.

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

async fn start() -> TestServer {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let dir = tempfile::tempdir().expect("tempdir");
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

async fn create_session(server: &TestServer, title: &str, parent: Option<&str>) -> String {
    let mut body = json!({ "title": title });
    if let Some(parent) = parent {
        body["parentID"] = json!(parent);
    }
    let created: Value = server
        .client
        .post(format!("{}/api/session", server.base))
        .json(&body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    created["data"]["id"].as_str().unwrap().to_string()
}

fn seed_job(state: &AppState, parent: &str, child: &str, notif: &str, status: &str) {
    let now = opencode_server::util::now_ms();
    let job = json!({
        "id": child,
        "sessionID": parent,
        "childSessionID": child,
        "kind": "subagent",
        "title": "Background task",
        "description": "Background task",
        "agent": "general",
        "status": status,
        "time": { "created": now, "updated": now, "started": now },
        "recovery": {
            "kind": "subagent",
            "parentSessionID": parent,
            "childSessionID": child,
            "agent": "general",
            "description": "Background task",
            "afterSeq": 0
        },
        "notificationID": notif,
        "quiet": false
    });
    state.db().put_job(&job).unwrap();
}

#[tokio::test]
async fn job_list_filters_and_cancel_routes() {
    let server = start().await;
    let parent = create_session(&server, "Parent", None).await;
    let child = create_session(&server, "Child", Some(&parent)).await;
    let grandchild = create_session(&server, "Grandchild", Some(&child)).await;
    let other = create_session(&server, "Other", None).await;

    seed_job(&server.state, &parent, &child, "msg_job_1", "running");
    seed_job(&server.state, &child, &grandchild, "msg_job_2", "completed");
    seed_job(&server.state, &other, &other, "msg_job_3", "running");

    let all: Value = server
        .client
        .get(format!("{}/api/experimental/job", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(all["data"].as_array().unwrap().len(), 3);

    let running: Value = server
        .client
        .get(format!(
            "{}/api/experimental/job?status=running",
            server.base
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(running["data"].as_array().unwrap().len(), 2);

    let direct: Value = server
        .client
        .get(format!(
            "{}/api/experimental/job?sessionID={parent}&status=running",
            server.base
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(direct["data"].as_array().unwrap().len(), 1);
    assert_eq!(direct["data"][0]["id"], json!(child));
    assert_eq!(direct["data"][0]["kind"], json!("subagent"));
    assert!(direct["data"][0]["time"]["started"].as_f64().is_some());

    let descendants: Value = server
        .client
        .get(format!(
            "{}/api/experimental/job?sessionID={parent}&descendants=true",
            server.base
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(descendants["data"].as_array().unwrap().len(), 2);

    let kind_only: Value = server
        .client
        .get(format!("{}/api/experimental/job?kind=shell", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(kind_only["data"].as_array().unwrap().is_empty());

    // Non-quiet cancel marks the job cancelled and delivers the background result to the parent.
    let response = server
        .client
        .post(format!(
            "{}/api/experimental/job/{child}/cancel",
            server.base
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 204);
    let job = server.state.jobs().get_job(&child).unwrap();
    assert_eq!(job["status"], json!("cancelled"));
    let messages: Value = server
        .client
        .get(format!("{}/api/session/{parent}/message", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let report = messages["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["id"] == json!("msg_job_1"))
        .expect("cancellation report in parent");
    assert!(
        report["text"]
            .as_str()
            .unwrap()
            .contains("state=\"cancelled\"")
    );
    assert_eq!(report["metadata"]["source"], json!("subagent"));

    // Quiet cancel sends no notice.
    let response = server
        .client
        .post(format!(
            "{}/api/experimental/job/{other}/cancel?quiet=true",
            server.base
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 204);
    let messages: Value = server
        .client
        .get(format!("{}/api/session/{other}/message", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(messages["data"].as_array().unwrap().is_empty());

    // Unknown job ID is a 404.
    let response = server
        .client
        .post(format!(
            "{}/api/experimental/job/ses_missing/cancel",
            server.base
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 404);
}
