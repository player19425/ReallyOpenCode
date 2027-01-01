//! `opencode worker`: an outbound PC worker that long-polls a server for tool calls and executes them locally
//! under a configured local directory mapped from a server directory (`--remote-root`).

pub mod tools;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use opencode_api::client::{Auth, Call, Client};
use opencode_api::transport::Reqwest;
use opencode_local::paths::Paths;
use opencode_local::servers::{self, ProfileKind};
use opencode_util::{err, error};
use serde::Deserialize;
use serde_json::{Value, json};

use self::tools::{PathMapper, ToolOutput};

/// Tools this worker advertises and can execute.
pub const WORKER_TOOLS: &[&str] = &["bash", "edit", "glob", "grep", "list", "read", "write"];
pub const DEFAULT_POLL_WAIT_MS: u64 = 20_000;

#[derive(Debug, Clone)]
pub struct WorkerOptions {
    pub server: String,
    pub local_root: PathBuf,
    pub remote_root: String,
    pub name: String,
    pub password: Option<String>,
    pub once: bool,
    pub wait_ms: u64,
    pub concurrency: u32,
    pub worker_id: String,
}

/// Stable, per-machine worker ID so a relaunched worker replaces its old entry instead of leaving stale offline copies.
/// The hostname keeps two PCs sharing paths on different machines from colliding.
pub fn stable_worker_id(server: &str, local_root: &std::path::Path, remote_root: &str) -> String {
    let canonical = std::fs::canonicalize(local_root).unwrap_or_else(|_| local_root.to_path_buf());
    let host = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "pc".into());
    let key = format!(
        "{}\0{}\0{}\0{}",
        host.trim().to_ascii_lowercase(),
        server.trim().to_ascii_lowercase(),
        canonical.to_string_lossy().to_ascii_lowercase(),
        remote_root.trim().trim_end_matches('/')
    );
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("worker-{hash:016x}")
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IncomingCall {
    id: String,
    tool: String,
    #[serde(default)]
    input: Value,
    directory: String,
    #[serde(default)]
    #[allow(dead_code)]
    timeout_ms: Option<u64>,
}

/// Resolves `--server` (profile name/id or URL), starts an SSH tunnel for SSH profiles, and returns the URL
/// to reach plus the credential to use.
pub fn resolve_connection(server: &str, password: Option<String>) -> error::Result<(String, Option<String>)> {
    let paths = Paths::from_env()?;
    let resolved = servers::resolve_arg(&paths, server)
        .map_err(|cause| err!("Failed to resolve server \"{server}\": {cause}"))?
        .ok_or_else(|| err!("Server profile not found or invalid URL: {server}"))?;
    let (url, credential, profile) = resolved;
    let password = password.filter(|value| !value.is_empty()).or(credential).or_else(environment_password);
    let url = if profile.kind == ProfileKind::SshDevice {
        return Err(err!(
            "Server profile \"{}\" is an SSH device (no OpenCode server); choose a server profile for a worker",
            profile.name
        ));
    } else if profile.kind == ProfileKind::Ssh {
        let tunnel = opencode_service::tunnel::ensure_tunnel(&paths, &profile)
            .map_err(|cause| err!("SSH tunnel for \"{}\" failed: {cause}", profile.name))?;
        crate::commands::ssh::local_url(&url, tunnel.local_port)?
    } else {
        url
    };
    Ok((url, password))
}

fn environment_password() -> Option<String> {
    ["OPENCODE_SERVER_PASSWORD", "OPENCODE_PASSWORD"]
        .into_iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
}

pub fn build_client(url: &str, password: Option<&str>) -> error::Result<Client> {
    let mut client = Client::with_transport(url, Arc::new(Reqwest::default()))
        .map_err(|cause| err!("Invalid server URL: {cause}"))?
        .header("accept", "application/json");
    if let Some(password) = password.filter(|value| !value.is_empty()) {
        client = client.auth(Auth::password(password));
    }
    Ok(client)
}

fn post_call(path: &str, body: &Value) -> Result<Call, String> {
    let mut call = Call::new("POST", path.to_string(), 200, &[400, 401, 403, 404]);
    call.json(body).map_err(|cause| format!("failed to encode request: {cause}"))?;
    Ok(call)
}

pub fn poll_body(options: &WorkerOptions) -> Value {
    let mut body = json!({
        "workerID": options.worker_id,
        "roots": [{ "remoteRoot": options.remote_root }],
        "tools": WORKER_TOOLS,
        "waitMs": options.wait_ms,
        "concurrency": options.concurrency.max(1),
        "version": crate::help::VERSION,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
    });
    if !options.name.trim().is_empty() {
        if let Some(obj) = body.as_object_mut() {
            obj.insert("name".into(), json!(options.name));
        }
    }
    body
}

/// Runs the worker until Ctrl+C (or one poll with `--once`).
pub async fn run_worker(options: WorkerOptions) -> error::Result<()> {
    let (url, password) = resolve_connection(&options.server, options.password.clone())?;
    let mapper = PathMapper::new(&options.local_root, &options.remote_root).map_err(|message| err!("{message}"))?;
    let client = build_client(&url, password.as_deref())?;
    eprintln!(
        "worker: {} connected to {} (local {} <-> remote {}, concurrency {})",
        options.worker_id,
        url,
        mapper.local_root().display(),
        mapper.remote_root(),
        options.concurrency.max(1)
    );
    run_loop(&client, &options, &mapper).await
}

async fn run_loop(client: &Client, options: &WorkerOptions, mapper: &PathMapper) -> error::Result<()> {
    if options.once {
        poll_and_handle(client, options, mapper).await.map_err(|message| err!("{message}"))?;
        return Ok(());
    }
    let mut tasks = tokio::task::JoinSet::new();
    for slot in 0..options.concurrency.max(1) {
        let client = client.clone();
        let options = options.clone();
        let mapper = mapper.clone();
        tasks.spawn(async move {
            let mut backoff = Duration::from_millis(250);
            loop {
                match poll_and_handle(&client, &options, &mapper).await {
                    Ok(_) => backoff = Duration::from_millis(250),
                    Err(message) => {
                        eprintln!("worker[{slot}]: {message}; retrying in {}ms", backoff.as_millis());
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(Duration::from_secs(5));
                    }
                }
            }
        });
    }
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            eprintln!("worker: shutting down");
            tasks.abort_all();
            Ok(())
        }
        outcome = tasks.join_next() => {
            tasks.abort_all();
            match outcome {
                Some(Err(error)) if error.is_panic() => Err(err!("worker task panicked: {error}")),
                _ => Ok(()),
            }
        }
    }
}

/// One long-poll round trip: handles at most one call and posts its result. Returns whether a call ran.
pub async fn poll_and_handle(client: &Client, options: &WorkerOptions, mapper: &PathMapper) -> Result<bool, String> {
    let poll = post_call("/api/experimental/worker/poll", &poll_body(options))?;
    let response = client.reply(poll).await.map_err(|cause| format!("poll failed: {cause}"))?;
    let Some(call_value) = response.get("call").filter(|value| !value.is_null()) else {
        return Ok(false);
    };
    let incoming: IncomingCall =
        serde_json::from_value(call_value.clone()).map_err(|cause| format!("invalid worker call payload: {cause}"))?;
    eprintln!("worker: executing {} (call {}) in {}", incoming.tool, incoming.id, incoming.directory);
    let outcome = tools::execute(mapper, &incoming.tool, &incoming.input, &incoming.directory).await;
    let result = match outcome {
        Ok(ToolOutput { content, metadata }) => {
            let mut body = json!({
                "workerID": options.worker_id,
                "callID": incoming.id,
                "ok": true,
                "output": content,
            });
            if let Some(metadata) = metadata {
                if let Some(obj) = body.as_object_mut() {
                    obj.insert("metadata".into(), metadata);
                }
            }
            body
        }
        Err(message) => json!({
            "workerID": options.worker_id,
            "callID": incoming.id,
            "ok": false,
            "error": message,
        }),
    };
    let result_call = post_call("/api/experimental/worker/result", &result)?;
    client.reply(result_call).await.map_err(|cause| format!("result post failed: {}", api_error_text(&cause)))?;
    Ok(true)
}

fn api_error_text(error: &opencode_api::error::Error) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use futures_util::stream::iter;
    use opencode_api::transport::{BodyStream, BoxFuture, Request, Response, Transport};
    use serde_json::json;

    #[derive(Default)]
    struct FakeWorkerServer {
        pending_calls: Mutex<Vec<Value>>,
        results: Mutex<Vec<Value>>,
        polls: Mutex<Vec<Value>>,
        fail_polls: Mutex<u32>,
    }

    impl FakeWorkerServer {
        fn respond(body: Value) -> Response {
            let bytes = serde_json::to_vec(&body).unwrap();
            let stream: BodyStream = Box::pin(iter([Ok(bytes.into())]));
            Response { status: 200, headers: vec![("content-type".into(), "application/json".into())], body: stream }
        }
    }

    impl Transport for FakeWorkerServer {
        fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, String>> {
            let path = request.url.path().to_string();
            let body = request.body.as_ref().and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok());
            let mut fail_polls = self.fail_polls.lock().unwrap();
            if *fail_polls > 0 {
                *fail_polls -= 1;
                return Box::pin(async { Err("connection refused".to_string()) });
            }
            drop(fail_polls);
            if path.ends_with("/api/experimental/worker/poll") {
                let poll = body.unwrap();
                self.polls.lock().unwrap().push(poll);
                let call = self.pending_calls.lock().unwrap().pop();
                let response = json!({ "call": call });
                return Box::pin(async move { Ok(Self::respond(response)) });
            }
            if path.ends_with("/api/experimental/worker/result") {
                self.results.lock().unwrap().push(body.unwrap());
                return Box::pin(async { Ok(Self::respond(json!({"ok": true}))) });
            }
            Box::pin(async move { Err(format!("unexpected path: {path}")) })
        }
    }

    fn options(dir: &std::path::Path) -> WorkerOptions {
        WorkerOptions {
            server: "http://127.0.0.1:9999".into(),
            local_root: dir.to_path_buf(),
            remote_root: "/srv/pc".into(),
            name: String::new(),
            password: None,
            once: true,
            wait_ms: 10,
            concurrency: 1,
            worker_id: "worker-test".into(),
        }
    }

    #[test]
    fn poll_body_has_roots_tools_and_identity() {
        let options = WorkerOptions {
            server: "pc".into(),
            local_root: PathBuf::from("/tmp"),
            remote_root: "/srv/pc".into(),
            name: "Desk".into(),
            password: None,
            once: true,
            wait_ms: 1234,
            concurrency: 3,
            worker_id: "worker-1".into(),
        };
        let body = poll_body(&options);
        assert_eq!(body["workerID"], "worker-1");
        assert_eq!(body["name"], "Desk");
        assert_eq!(body["roots"], json!([{"remoteRoot": "/srv/pc"}]));
        assert_eq!(body["tools"], json!(WORKER_TOOLS));
        assert_eq!(body["waitMs"], 1234);
        assert_eq!(body["concurrency"], 3);
        assert!(body["version"].is_string());
        assert!(body["os"].is_string());
    }

    #[test]
    fn stable_worker_id_is_deterministic_per_mapping() {
        let dir = opencode_util::temp::tempdir().unwrap();
        let first = stable_worker_id("http://127.0.0.1:1", dir.path(), "/srv/pc");
        let second = stable_worker_id("http://127.0.0.1:1", dir.path(), "/srv/pc");
        let other = stable_worker_id("http://127.0.0.1:1", dir.path(), "/srv/other");
        assert_eq!(first, second);
        assert_ne!(first, other);
        assert!(first.starts_with("worker-"));
    }

    #[tokio::test]
    async fn loop_polls_executes_and_posts_result() {
        let dir = opencode_util::temp::tempdir().unwrap();
        let mapper = PathMapper::new(dir.path(), "/srv/pc").unwrap();
        let server = Arc::new(FakeWorkerServer::default());
        server.pending_calls.lock().unwrap().push(json!({
            "id": "call-1",
            "tool": "write",
            "input": {"path": "from-worker.txt", "content": "written by worker"},
            "directory": "/srv/pc",
            "timeoutMs": 60000
        }));
        let transport: Arc<dyn Transport> = server.clone();
        let client = Client::with_transport("http://127.0.0.1:9999", transport).unwrap();
        let opts = options(dir.path());
        run_loop(&client, &opts, &mapper).await.unwrap();

        assert_eq!(std::fs::read_to_string(dir.path().join("from-worker.txt")).unwrap(), "written by worker");
        let polls = server.polls.lock().unwrap().clone();
        assert_eq!(polls.len(), 1);
        assert_eq!(polls[0]["workerID"], "worker-test");
        assert_eq!(polls[0]["roots"][0]["remoteRoot"], "/srv/pc");
        assert_eq!(polls[0]["tools"], json!(WORKER_TOOLS));
        let results = server.results.lock().unwrap().clone();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["workerID"], "worker-test");
        assert_eq!(results[0]["callID"], "call-1");
        assert_eq!(results[0]["ok"], true);
        assert_eq!(results[0]["output"], "Wrote file successfully.");
        assert_eq!(results[0]["metadata"]["path"], "/srv/pc/from-worker.txt");
    }

    #[tokio::test]
    async fn failed_tool_call_posts_error_result() {
        let dir = opencode_util::temp::tempdir().unwrap();
        let mapper = PathMapper::new(dir.path(), "/srv/pc").unwrap();
        let server = Arc::new(FakeWorkerServer::default());
        server.pending_calls.lock().unwrap().push(json!({
            "id": "call-2",
            "tool": "read",
            "input": {"path": "missing.txt"},
            "directory": "/srv/pc"
        }));
        let transport: Arc<dyn Transport> = server.clone();
        let client = Client::with_transport("http://127.0.0.1:9999", transport).unwrap();
        let opts = options(dir.path());
        let handled = poll_and_handle(&client, &opts, &mapper).await.unwrap();
        assert!(handled);
        let results = server.results.lock().unwrap().clone();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["ok"], false);
        assert!(results[0]["error"].as_str().unwrap().contains("File not found"));
    }

    #[tokio::test]
    async fn poll_error_is_returned_in_once_mode() {
        let dir = opencode_util::temp::tempdir().unwrap();
        let mapper = PathMapper::new(dir.path(), "/srv/pc").unwrap();
        let server = Arc::new(FakeWorkerServer::default());
        *server.fail_polls.lock().unwrap() = 1;
        let transport: Arc<dyn Transport> = server.clone();
        let client = Client::with_transport("http://127.0.0.1:9999", transport).unwrap();
        let opts = options(dir.path());
        let error = run_loop(&client, &opts, &mapper).await.unwrap_err();
        assert!(error.to_string().contains("poll failed"));

        // Cleared: one idle poll succeeds and posts nothing.
        let handled = poll_and_handle(&client, &opts, &mapper).await.unwrap();
        assert!(!handled);
        assert!(server.results.lock().unwrap().is_empty());
    }
}
