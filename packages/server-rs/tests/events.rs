//! Integration tests for `GET /api/event` (SSE), session events over HTTP and the permission flow.

use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use opencode_server::config::ConfigService;
use opencode_server::events::EventBus;
use opencode_server::permission::{Decision, PermissionService};
use opencode_server::{AppState, ServerOptions, api};
use serde_json::{Value, json};
use tokio::net::TcpListener;

const READ_TIMEOUT: Duration = Duration::from_secs(5);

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

/// Minimal SSE reader that accumulates bytes, splits complete frames on blank lines and parses
/// each `data:` payload as JSON.
struct SseStream {
    stream: Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>,
    buffer: String,
}

impl SseStream {
    fn new(response: reqwest::Response) -> Self {
        Self {
            stream: Box::pin(response.bytes_stream()),
            buffer: String::new(),
        }
    }

    async fn next_event(&mut self, timeout: Duration) -> Option<Value> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            while let Some(frame) = self.take_frame() {
                if let Some(data) = frame_data(&frame) {
                    return Some(serde_json::from_str(&data).expect("valid JSON event frame"));
                }
            }
            let remaining = deadline.checked_duration_since(tokio::time::Instant::now())?;
            let chunk = match tokio::time::timeout(remaining, self.stream.next()).await {
                Ok(Some(Ok(bytes))) => bytes,
                Ok(Some(Err(error))) => panic!("event stream error: {error}"),
                Ok(None) => return None,
                Err(_) => return None,
            };
            self.buffer.push_str(&String::from_utf8_lossy(&chunk));
        }
    }

    fn take_frame(&mut self) -> Option<String> {
        let bytes = self.buffer.as_bytes();
        let mut found = None;
        for i in 0..bytes.len() {
            if bytes[i] != b'\n' {
                continue;
            }
            let end = if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i + 2
            } else if i + 2 < bytes.len() && bytes[i + 1] == b'\r' && bytes[i + 2] == b'\n' {
                i + 3
            } else {
                continue;
            };
            let frame_end = if i > 0 && bytes[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            found = Some((frame_end, end));
            break;
        }
        let (frame_end, end) = found?;
        let frame = self.buffer[..frame_end].to_string();
        self.buffer.drain(..end);
        Some(frame)
    }
}

fn frame_data(frame: &str) -> Option<String> {
    let mut parts = Vec::new();
    for line in frame.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(rest) = line.strip_prefix("data:") {
            parts.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

async fn open_event_stream(
    client: &reqwest::Client,
    url: &str,
    authorization: Option<&str>,
) -> SseStream {
    let mut request = client.get(url);
    if let Some(value) = authorization {
        request = request.header("authorization", value);
    }
    let response = tokio::time::timeout(READ_TIMEOUT, request.send())
        .await
        .expect("event stream headers timed out")
        .expect("event stream request");
    assert_eq!(response.status(), 200);
    SseStream::new(response)
}

async fn wait_for_type(stream: &mut SseStream, event_type: &str) -> Value {
    tokio::time::timeout(READ_TIMEOUT, async {
        loop {
            let event = stream
                .next_event(Duration::from_secs(60))
                .await
                .expect("event stream closed before expected event");
            if event["type"] == json!(event_type) {
                return event;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {event_type}"))
}

async fn create_session(client: &reqwest::Client, base: &str, title: &str) -> String {
    let created: Value = client
        .post(format!("{base}/api/session"))
        .json(&json!({ "title": title }))
        .send()
        .await
        .expect("create session")
        .json()
        .await
        .expect("create session json");
    created["data"]["id"]
        .as_str()
        .expect("session id")
        .to_string()
}

#[tokio::test]
async fn event_stream_starts_with_server_connected_and_filters_types() {
    let server = start(None).await;
    let response = tokio::time::timeout(
        READ_TIMEOUT,
        server
            .client
            .get(format!("{}/api/event?types=session.created", server.base))
            .send(),
    )
    .await
    .expect("event stream headers timed out")
    .expect("event stream request");
    assert_eq!(response.status(), 200);
    let mut stream = SseStream::new(response);

    let connected = tokio::time::timeout(READ_TIMEOUT, stream.next_event(READ_TIMEOUT))
        .await
        .expect("server.connected timed out")
        .expect("server.connected frame");
    assert_eq!(connected["type"], json!("server.connected"));
    let stream_id = connected["data"]["stream"]
        .as_str()
        .expect("stream id is a string");
    assert!(!stream_id.is_empty());

    let session_id = create_session(&server.client, &server.base, "SSE test").await;

    // The subscription is already active (first frame was read), so the durable event arrives.
    let created = wait_for_type(&mut stream, "session.created").await;
    assert!(
        created.to_string().contains(&session_id),
        "session.created should mention {session_id}: {created}"
    );
    assert_eq!(created["data"]["sessionID"], json!(session_id));

    // Prompting emits session.inbox.enqueued, which is filtered out by types=session.created.
    let prompt = server
        .client
        .post(format!("{}/api/session/{session_id}/prompt", server.base))
        .json(&json!({ "text": "Filtered out", "resume": false }))
        .send()
        .await
        .expect("prompt");
    assert_eq!(prompt.status(), 200);

    let unexpected = stream.next_event(Duration::from_millis(750)).await;
    assert!(
        unexpected.is_none(),
        "filtered event should not be delivered: {unexpected:?}"
    );
}

#[tokio::test]
async fn sse_without_filter_receives_inbox_events() {
    let server = start(None).await;
    let mut stream =
        open_event_stream(&server.client, &format!("{}/api/event", server.base), None).await;

    let connected = tokio::time::timeout(READ_TIMEOUT, stream.next_event(READ_TIMEOUT))
        .await
        .expect("server.connected timed out")
        .expect("server.connected frame");
    assert_eq!(connected["type"], json!("server.connected"));

    let session_id = create_session(&server.client, &server.base, "Events test").await;

    let prompt: Value = server
        .client
        .post(format!("{}/api/session/{session_id}/prompt", server.base))
        .json(&json!({ "text": "Hello events", "resume": false }))
        .send()
        .await
        .expect("prompt")
        .json()
        .await
        .expect("prompt json");
    let inbox_id = prompt["data"]["id"]
        .as_str()
        .expect("prompt item id")
        .to_string();

    let enqueued = wait_for_type(&mut stream, "session.inbox.enqueued").await;
    assert_eq!(enqueued["data"]["sessionID"], json!(session_id));
    assert_eq!(enqueued["data"]["inboxID"], json!(inbox_id));
    assert_eq!(
        enqueued["data"]["item"]["payload"]["text"],
        json!("Hello events")
    );
    assert!(
        enqueued.to_string().contains("Hello events"),
        "enqueued payload should contain prompt text: {enqueued}"
    );
}

#[tokio::test]
async fn auth_required_for_event_stream_when_password_set() {
    let server = start(Some("pw")).await;

    let unauthorized = server
        .client
        .get(format!("{}/api/event", server.base))
        .send()
        .await
        .expect("unauthenticated request");
    assert_eq!(unauthorized.status(), 401);

    let mut stream = open_event_stream(
        &server.client,
        &format!("{}/api/event", server.base),
        Some(&auth("opencode", "pw")),
    )
    .await;

    let connected = tokio::time::timeout(READ_TIMEOUT, stream.next_event(READ_TIMEOUT))
        .await
        .expect("server.connected timed out")
        .expect("server.connected frame");
    assert_eq!(connected["type"], json!("server.connected"));
    assert!(
        connected["data"]["stream"]
            .as_str()
            .map(|s| !s.is_empty())
            .unwrap_or(false)
    );
    // Dropping the reader/response closes the stream without hanging the test server.
    drop(stream);
}

#[tokio::test]
async fn permission_service_end_to_end_via_http_is_not_exposed_directly() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("opencode.json"),
        r#"{"permission":{"bash":"ask"}}"#,
    )
    .expect("write config");
    let config = ConfigService::load(dir.path()).expect("load config");
    let events = EventBus::new();
    let service = PermissionService::new(config, events.clone());
    let mut subscriber = events.subscribe();

    // 1. bash is configured as "ask": authorize waits until a reply.
    let first = {
        let service = service.clone();
        tokio::spawn(async move {
            service
                .authorize("ses_test", "build", "bash", &["ls".to_string()], None)
                .await
        })
    };

    let asked = tokio::time::timeout(READ_TIMEOUT, async {
        loop {
            let payload = subscriber.recv().await.expect("event bus closed");
            let event: Value = serde_json::from_str(&payload).expect("event json");
            if event["type"] == json!("permission.asked") {
                return event;
            }
        }
    })
    .await
    .expect("permission.asked timed out");

    let request_id = asked["data"]["id"]
        .as_str()
        .expect("permission request id")
        .to_string();
    assert!(request_id.starts_with("per_"));
    assert_eq!(asked["data"]["sessionID"], json!("ses_test"));
    assert_eq!(asked["data"]["action"], json!("shell"));
    assert_eq!(asked["data"]["resources"], json!(["ls"]));
    assert_eq!(service.pending(Some("ses_test")).len(), 1);

    service
        .reply("ses_test", &request_id, "once", false)
        .expect("reply once");
    let reply_event = tokio::time::timeout(READ_TIMEOUT, async {
        loop {
            let payload = subscriber.recv().await.expect("event bus closed");
            let event: Value = serde_json::from_str(&payload).expect("event json");
            if event["type"] == json!("permission.replied") {
                return event;
            }
        }
    })
    .await
    .expect("permission.replied timed out");
    assert_eq!(reply_event["data"]["requestID"], json!(request_id));
    assert_eq!(reply_event["data"]["reply"], json!("once"));

    let decision = tokio::time::timeout(READ_TIMEOUT, first)
        .await
        .expect("authorize timed out")
        .expect("authorize task panicked");
    assert_eq!(decision, Decision::Allow);
    assert!(service.pending(Some("ses_test")).is_empty());

    // 2. "read" defaults to allow and settles without a pending request or event.
    while subscriber.try_recv().is_ok() {}
    let read_decision = tokio::time::timeout(
        READ_TIMEOUT,
        service.authorize(
            "ses_test",
            "build",
            "read",
            &["src/main.rs".to_string()],
            None,
        ),
    )
    .await
    .expect("read authorize timed out");
    assert_eq!(read_decision, Decision::Allow);
    assert!(service.pending(Some("ses_test")).is_empty());
    assert!(
        subscriber.try_recv().is_err(),
        "read allow should not emit permission events"
    );

    // 3. Rejecting a bash request yields Deny.
    let third = {
        let service = service.clone();
        tokio::spawn(async move {
            service
                .authorize("ses_test", "build", "bash", &["ls".to_string()], None)
                .await
        })
    };
    let asked_again = tokio::time::timeout(READ_TIMEOUT, async {
        loop {
            let payload = subscriber.recv().await.expect("event bus closed");
            let event: Value = serde_json::from_str(&payload).expect("event json");
            if event["type"] == json!("permission.asked") {
                return event;
            }
        }
    })
    .await
    .expect("second permission.asked timed out");
    let second_id = asked_again["data"]["id"]
        .as_str()
        .expect("permission request id")
        .to_string();

    service
        .reply("ses_test", &second_id, "reject", false)
        .expect("reply reject");
    let denied = tokio::time::timeout(READ_TIMEOUT, third)
        .await
        .expect("authorize timed out")
        .expect("authorize task panicked");
    assert_eq!(denied, Decision::Deny);
    assert!(service.pending(Some("ses_test")).is_empty());
}
