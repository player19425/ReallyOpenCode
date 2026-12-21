//! Model Context Protocol client: connects configured MCP servers and registers their tools.
//!
//! Local servers speak newline-delimited JSON-RPC 2.0 over stdio; remote servers use the Streamable HTTP
//! transport (JSON or SSE responses). Connections start in the background so configuration never blocks startup.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex as AsyncMutex;

use crate::config::ConfigService;
use crate::tools::{
    MAX_OUTPUT_BYTES, Tool, ToolContext, ToolError, ToolFuture, ToolOutput, ToolRegistry,
    sanitize_schema, truncate_utf8,
};

const PROTOCOL_VERSION: &str = "2025-06-18";
const CLIENT_NAME: &str = "opencode";
const CLIENT_VERSION: &str = "0.1.0";
const MAX_TOOL_NAME_LEN: usize = 64;
const MAX_LIST_PAGES: usize = 50;
const MAX_HTTP_BODY_BYTES: usize = 16 * 1024 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
const CATALOG_TIMEOUT: Duration = Duration::from_secs(20);
const CALL_TIMEOUT: Duration = Duration::from_secs(120);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Owns background MCP connections and exposes configured server statuses for `GET /api/mcp`.
#[derive(Clone)]
pub struct McpManager {
    inner: Arc<Inner>,
}

struct Inner {
    /// Latest wire status object (`Mcp.Status`) by server name.
    statuses: Mutex<HashMap<String, Value>>,
    /// Configuration order, used to return statuses deterministically.
    order: Vec<String>,
    /// Live handles kept alive so background connections (and stdio processes) outlive their startup task.
    connections: Mutex<HashMap<String, Arc<ServerHandle>>>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Model-facing tool names already claimed by MCP servers.
    #[allow(dead_code)]
    used_names: Arc<Mutex<HashSet<String>>>,
}

impl McpManager {
    /// Reads `config.mcp_config()`, connects enabled servers in the background, and registers each discovered
    /// remote tool into `tools`.
    pub fn start(config: ConfigService, tools: ToolRegistry) -> Self {
        let mcp_config = config.mcp_config();
        let directory = config.directory();
        let order: Vec<String> = mcp_config.keys().cloned().collect();
        let used_names = Arc::new(Mutex::new(HashSet::new()));
        let manager = Self {
            inner: Arc::new(Inner {
                statuses: Mutex::new(HashMap::new()),
                order,
                connections: Mutex::new(HashMap::new()),
                tasks: Mutex::new(Vec::new()),
                used_names: used_names.clone(),
            }),
        };

        for (name, raw) in mcp_config {
            match parse_server_config(&raw) {
                Ok(None) => {
                    set_status(
                        &manager.inner.statuses,
                        &name,
                        json!({ "status": "disabled" }),
                    );
                }
                Err(error) => {
                    tracing::warn!(server = %name, error = %error, "invalid MCP server configuration");
                    set_status(
                        &manager.inner.statuses,
                        &name,
                        json!({ "status": "failed", "error": error }),
                    );
                }
                Ok(Some(server_config)) => {
                    set_status(
                        &manager.inner.statuses,
                        &name,
                        json!({ "status": "pending" }),
                    );
                    let inner = manager.inner.clone();
                    let tools = tools.clone();
                    let directory = directory.clone();
                    let used_names = used_names.clone();
                    let server_name = name.clone();
                    let task = tokio::spawn(async move {
                        match connect_and_register(
                            &server_name,
                            server_config,
                            &directory,
                            &tools,
                            used_names.as_ref(),
                        )
                        .await
                        {
                            Ok(handle) => {
                                lock_or_recover(&inner.connections)
                                    .insert(server_name.clone(), handle);
                                set_status(
                                    &inner.statuses,
                                    &server_name,
                                    json!({ "status": "connected" }),
                                );
                            }
                            Err(error) => {
                                tracing::warn!(
                                    server = %server_name,
                                    error = %error,
                                    "MCP server failed to connect"
                                );
                                set_status(
                                    &inner.statuses,
                                    &server_name,
                                    json!({ "status": "failed", "error": error }),
                                );
                            }
                        }
                    });
                    lock_or_recover(&manager.inner.tasks).push(task);
                }
            }
        }

        manager
    }

    /// Wire status objects for `GET /api/mcp` (`data` array entries), shaped as `Mcp.Server`.
    pub fn statuses(&self) -> Vec<Value> {
        let statuses = lock_or_recover(&self.inner.statuses);
        self.inner
            .order
            .iter()
            .map(|name| {
                let status = statuses
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| json!({ "status": "pending" }));
                json!({ "name": name, "status": status })
            })
            .collect()
    }

    /// Close all transports and abort background tasks (best-effort).
    pub fn shutdown(&self) {
        {
            let mut tasks = lock_or_recover(&self.inner.tasks);
            for task in tasks.drain(..) {
                task.abort();
            }
        }
        let handles: Vec<Arc<ServerHandle>> = {
            let mut connections = lock_or_recover(&self.inner.connections);
            connections.drain().map(|(_, handle)| handle).collect()
        };
        for handle in handles {
            handle.mark_closed();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    handle.close().await;
                });
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct LocalConfig {
    command: Vec<String>,
    environment: Vec<(String, String)>,
    cwd: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RemoteConfig {
    url: String,
    headers: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ServerConfig {
    Local(LocalConfig),
    Remote(RemoteConfig),
}

/// Parses one `mcp.<name>` config entry. `Ok(None)` means disabled.
fn parse_server_config(value: &Value) -> Result<Option<ServerConfig>, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "MCP server config must be an object".to_string())?;
    let enabled_false = object.get("enabled").and_then(Value::as_bool) == Some(false);
    let disabled_true = object.get("disabled").and_then(Value::as_bool) == Some(true);
    if enabled_false || disabled_true {
        return Ok(None);
    }
    let kind = match object.get("type") {
        Some(Value::String(kind)) => kind.as_str(),
        Some(Value::Null) | None => {
            if object.contains_key("command") {
                "local"
            } else if object.contains_key("url") {
                "remote"
            } else {
                return Err("MCP server config must define `command` or `url`".to_string());
            }
        }
        Some(_) => return Err("`type` must be a string".to_string()),
    };
    match kind {
        "local" => parse_local_config(object).map(|config| Some(ServerConfig::Local(config))),
        "remote" => parse_remote_config(object).map(|config| Some(ServerConfig::Remote(config))),
        other => Err(format!("unsupported MCP server type `{other}`")),
    }
}

fn parse_local_config(object: &Map<String, Value>) -> Result<LocalConfig, String> {
    let command = match object.get("command") {
        Some(Value::Array(items)) => {
            let mut command = Vec::with_capacity(items.len());
            for item in items {
                match item.as_str() {
                    Some(part) => command.push(part.to_string()),
                    None => return Err("`command` array must contain only strings".to_string()),
                }
            }
            command
        }
        Some(Value::String(text)) => text.split_whitespace().map(str::to_string).collect(),
        Some(_) => return Err("`command` must be a string or an array of strings".to_string()),
        None => return Err("local MCP server config is missing `command`".to_string()),
    };
    if command.is_empty() || command[0].trim().is_empty() {
        return Err("`command` must not be empty".to_string());
    }
    let environment = parse_string_map(object.get("environment"), "environment")?;
    let cwd = match object.get("cwd") {
        Some(Value::String(cwd)) if !cwd.is_empty() => Some(cwd.clone()),
        Some(Value::Null) | None => None,
        Some(_) => return Err("`cwd` must be a string".to_string()),
    };
    Ok(LocalConfig {
        command,
        environment,
        cwd,
    })
}

fn parse_remote_config(object: &Map<String, Value>) -> Result<RemoteConfig, String> {
    let url = match object.get("url") {
        Some(Value::String(url)) if !url.trim().is_empty() => url.clone(),
        Some(Value::String(_)) | None => {
            return Err("remote MCP server config is missing `url`".to_string());
        }
        Some(_) => return Err("`url` must be a string".to_string()),
    };
    let headers = parse_string_map(object.get("headers"), "headers")?;
    Ok(RemoteConfig { url, headers })
}

fn parse_string_map(value: Option<&Value>, field: &str) -> Result<Vec<(String, String)>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let object = value
        .as_object()
        .ok_or_else(|| format!("`{field}` must be an object of strings"))?;
    let mut entries = Vec::with_capacity(object.len());
    for (key, item) in object {
        match item.as_str() {
            Some(text) => entries.push((key.clone(), text.to_string())),
            None => return Err(format!("`{field}.{key}` must be a string")),
        }
    }
    Ok(entries)
}

// ---------------------------------------------------------------------------
// Connections and transports
// ---------------------------------------------------------------------------

struct ServerHandle {
    transport: Transport,
    closed: AtomicBool,
}

enum Transport {
    Stdio(Arc<AsyncMutex<StdioConn>>),
    Http(Arc<HttpTransport>),
}

impl ServerHandle {
    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, String> {
        if self.closed.load(Ordering::SeqCst) {
            return Err("MCP server connection is closed".to_string());
        }
        match &self.transport {
            Transport::Stdio(connection) => {
                let mut guard = connection.lock().await;
                if self.closed.load(Ordering::SeqCst) {
                    return Err("MCP server connection is closed".to_string());
                }
                guard.request(method, params, timeout).await
            }
            Transport::Http(http) => http.request(method, params, timeout).await,
        }
    }

    async fn notify(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<(), String> {
        if self.closed.load(Ordering::SeqCst) {
            return Err("MCP server connection is closed".to_string());
        }
        match &self.transport {
            Transport::Stdio(connection) => {
                let mut guard = connection.lock().await;
                if self.closed.load(Ordering::SeqCst) {
                    return Err("MCP server connection is closed".to_string());
                }
                guard.notify(method, params, timeout).await
            }
            Transport::Http(http) => http.notify(method, params, timeout).await,
        }
    }

    fn mark_closed(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    async fn close(&self) {
        self.mark_closed();
        match &self.transport {
            Transport::Stdio(connection) => {
                let mut guard = connection.lock().await;
                guard.close().await;
            }
            Transport::Http(http) => http.close().await,
        }
    }
}

async fn open_handle(
    server_name: &str,
    config: &ServerConfig,
    directory: &Path,
) -> Result<ServerHandle, String> {
    let transport = match config {
        ServerConfig::Local(local) => {
            let connection = spawn_stdio(server_name, local, directory).await?;
            Transport::Stdio(Arc::new(AsyncMutex::new(connection)))
        }
        ServerConfig::Remote(remote) => Transport::Http(Arc::new(HttpTransport::new(remote)?)),
    };
    Ok(ServerHandle {
        transport,
        closed: AtomicBool::new(false),
    })
}

async fn connect_and_register(
    server_name: &str,
    config: ServerConfig,
    directory: &Path,
    tools: &ToolRegistry,
    used_names: &Mutex<HashSet<String>>,
) -> Result<Arc<ServerHandle>, String> {
    let handle = Arc::new(open_handle(server_name, &config, directory).await?);

    let initialize_params = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": {},
        "clientInfo": {
            "name": CLIENT_NAME,
            "version": CLIENT_VERSION
        }
    });
    handle
        .request("initialize", Some(initialize_params), HANDSHAKE_TIMEOUT)
        .await
        .map_err(|error| format!("initialize failed: {error}"))?;
    handle
        .notify("notifications/initialized", None, HANDSHAKE_TIMEOUT)
        .await
        .map_err(|error| format!("initialized notification failed: {error}"))?;

    let mut cursor: Option<String> = None;
    let mut pages = 0usize;
    let mut seen_tools = HashSet::new();
    let mut registered = 0usize;

    loop {
        if pages >= MAX_LIST_PAGES {
            tracing::warn!(
                server = %server_name,
                pages,
                "MCP tools/list page limit reached"
            );
            break;
        }
        pages += 1;
        let params = match &cursor {
            Some(cursor) => json!({ "cursor": cursor }),
            None => json!({}),
        };
        let result = handle
            .request("tools/list", Some(params), CATALOG_TIMEOUT)
            .await
            .map_err(|error| format!("tools/list failed: {error}"))?;
        let page = parse_tools_page(&result)
            .map_err(|error| format!("invalid tools/list response: {error}"))?;

        for ListedTool {
            name: tool_name,
            description,
            input_schema,
        } in page.tools
        {
            if !seen_tools.insert(tool_name.clone()) {
                continue;
            }
            let base = sanitize_tool_name(server_name, &tool_name);
            let exposed = {
                let mut used = lock_or_recover(used_names);
                unique_tool_name(&base, &mut used)
            };
            let description = match description {
                Some(text) if !text.trim().is_empty() => text,
                _ => format!("MCP tool {tool_name}"),
            };
            let schema = build_input_schema(input_schema.as_ref());
            tools.register(Arc::new(McpTool {
                handle: handle.clone(),
                server_name: server_name.to_string(),
                tool_name,
                exposed_name: exposed,
                description,
                schema,
            }));
            registered += 1;
        }

        let Some(next) = page.next_cursor else {
            break;
        };
        if next.is_empty() || cursor.as_deref() == Some(next.as_str()) {
            break;
        }
        cursor = Some(next);
    }

    tracing::info!(server = %server_name, tools = registered, "MCP server connected");
    Ok(handle)
}

// ---------------------------------------------------------------------------
// Stdio transport
// ---------------------------------------------------------------------------

struct StdioConn {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl StdioConn {
    async fn request(
        &mut self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let mut object = Map::new();
        object.insert("jsonrpc".to_string(), json!("2.0"));
        object.insert("id".to_string(), json!(id));
        object.insert("method".to_string(), json!(method));
        if let Some(params) = params {
            object.insert("params".to_string(), params);
        }
        let message = Value::Object(object);
        let operation = async {
            self.write_message(&message).await?;
            self.read_response(id).await
        };
        match tokio::time::timeout(timeout, operation).await {
            Ok(result) => result,
            Err(_) => Err(format!(
                "MCP request `{method}` timed out after {}s",
                timeout.as_secs()
            )),
        }
    }

    async fn notify(
        &mut self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<(), String> {
        let mut object = Map::new();
        object.insert("jsonrpc".to_string(), json!("2.0"));
        object.insert("method".to_string(), json!(method));
        if let Some(params) = params {
            object.insert("params".to_string(), params);
        }
        let message = Value::Object(object);
        match tokio::time::timeout(timeout, self.write_message(&message)).await {
            Ok(result) => result,
            Err(_) => Err(format!(
                "MCP notification `{method}` timed out after {}s",
                timeout.as_secs()
            )),
        }
    }

    async fn write_message(&mut self, message: &Value) -> Result<(), String> {
        let mut line = serde_json::to_string(message)
            .map_err(|error| format!("failed to encode JSON-RPC message: {error}"))?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|error| format!("failed to write to MCP server: {error}"))?;
        self.stdin
            .flush()
            .await
            .map_err(|error| format!("failed to flush MCP server input: {error}"))?;
        Ok(())
    }

    async fn read_response(&mut self, expected_id: u64) -> Result<Value, String> {
        loop {
            let mut line = String::new();
            let read = self
                .stdout
                .read_line(&mut line)
                .await
                .map_err(|error| format!("failed to read from MCP server: {error}"))?;
            if read == 0 {
                return Err(self.closed_message());
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let message: Value = match serde_json::from_str(trimmed) {
                Ok(value) => value,
                Err(error) => {
                    tracing::debug!(error = %error, "ignoring non-JSON line from MCP server");
                    continue;
                }
            };
            if let Some(outcome) = match_json_rpc_response(&message, expected_id) {
                return outcome;
            }
        }
    }

    fn closed_message(&mut self) -> String {
        match self.child.try_wait() {
            Ok(Some(status)) => format!("MCP server process exited ({status})"),
            Ok(None) => "MCP server closed stdout".to_string(),
            Err(error) => format!("MCP server closed stdout ({error})"),
        }
    }

    async fn close(&mut self) {
        let kill = self.child.kill();
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, kill).await;
    }
}

async fn spawn_stdio(
    server_name: &str,
    config: &LocalConfig,
    directory: &Path,
) -> Result<StdioConn, String> {
    let Some((program, args)) = config.command.split_first() else {
        return Err("local MCP server command is empty".to_string());
    };
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(resolve_cwd(directory, config.cwd.as_deref()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .envs(
            config
                .environment
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        );
    let mut child = command
        .spawn()
        .map_err(|error| format!("failed to spawn `{program}`: {error}"))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "MCP process stdin was not piped".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "MCP process stdout was not piped".to_string())?;
    tracing::debug!(server = %server_name, program = %program, "spawned MCP server process");
    Ok(StdioConn {
        child,
        stdin,
        stdout: BufReader::new(stdout),
        next_id: 1,
    })
}

fn resolve_cwd(directory: &Path, cwd: Option<&str>) -> PathBuf {
    match cwd {
        None => directory.to_path_buf(),
        Some(raw) if raw.trim().is_empty() => directory.to_path_buf(),
        Some(raw) => {
            let expanded = match raw.strip_prefix("~/") {
                Some(rest) => home_dir()
                    .map(|home| home.join(rest))
                    .unwrap_or_else(|| PathBuf::from(raw)),
                None => PathBuf::from(raw),
            };
            if expanded.is_absolute() {
                expanded
            } else {
                directory.join(expanded)
            }
        }
    }
}

fn home_dir() -> Option<PathBuf> {
    let primary = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(primary)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            if cfg!(windows) {
                std::env::var_os("HOME")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
            } else {
                None
            }
        })
}

// ---------------------------------------------------------------------------
// HTTP transport (Streamable HTTP)
// ---------------------------------------------------------------------------

struct HttpTransport {
    url: String,
    headers: Vec<(String, String)>,
    session_id: Mutex<Option<String>>,
    next_id: AtomicU64,
    client: reqwest::Client,
    closed: AtomicBool,
}

impl HttpTransport {
    fn new(config: &RemoteConfig) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .user_agent("opencode/0.1.0")
            .build()
            .map_err(|error| format!("failed to create HTTP client: {error}"))?;
        Ok(Self {
            url: config.url.clone(),
            headers: config.headers.clone(),
            session_id: Mutex::new(None),
            next_id: AtomicU64::new(1),
            client,
            closed: AtomicBool::new(false),
        })
    }

    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, String> {
        if self.closed.load(Ordering::SeqCst) {
            return Err("MCP server connection is closed".to_string());
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let mut object = Map::new();
        object.insert("jsonrpc".to_string(), json!("2.0"));
        object.insert("id".to_string(), json!(id));
        object.insert("method".to_string(), json!(method));
        if let Some(params) = params {
            object.insert("params".to_string(), params);
        }
        let message = Value::Object(object);
        match tokio::time::timeout(timeout, self.post_message(&message, Some(id))).await {
            Ok(Ok(Some(result))) => Ok(result),
            Ok(Ok(None)) => Err("MCP server returned an empty response".to_string()),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(format!(
                "MCP request `{method}` timed out after {}s",
                timeout.as_secs()
            )),
        }
    }

    async fn notify(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<(), String> {
        if self.closed.load(Ordering::SeqCst) {
            return Err("MCP server connection is closed".to_string());
        }
        let mut object = Map::new();
        object.insert("jsonrpc".to_string(), json!("2.0"));
        object.insert("method".to_string(), json!(method));
        if let Some(params) = params {
            object.insert("params".to_string(), params);
        }
        let message = Value::Object(object);
        match tokio::time::timeout(timeout, self.post_message(&message, None)).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(format!(
                "MCP notification `{method}` timed out after {}s",
                timeout.as_secs()
            )),
        }
    }

    fn base_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in &self.headers {
            let header_name = match HeaderName::from_bytes(name.as_bytes()) {
                Ok(name) => name,
                Err(_) => continue,
            };
            let header_value = match HeaderValue::from_str(value) {
                Ok(value) => value,
                Err(_) => continue,
            };
            headers.insert(header_name, header_value);
        }
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        if let Some(session) = lock_or_recover(&self.session_id).clone() {
            if let Ok(value) = HeaderValue::from_str(&session) {
                headers.insert(HeaderName::from_static("mcp-session-id"), value);
            }
        }
        headers
    }

    async fn post_message(
        &self,
        message: &Value,
        expected_id: Option<u64>,
    ) -> Result<Option<Value>, String> {
        let body = serde_json::to_string(message)
            .map_err(|error| format!("failed to encode JSON-RPC message: {error}"))?;
        let response = self
            .client
            .post(&self.url)
            .headers(self.base_headers())
            .body(body)
            .send()
            .await
            .map_err(|error| format!("HTTP request failed: {error}"))?;

        if let Some(session) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
        {
            if !session.is_empty() {
                *lock_or_recover(&self.session_id) = Some(session);
            }
        }

        let status = response.status();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !status.is_success() {
            let text = read_body(response).await.unwrap_or_default();
            let preview = truncate_utf8(text.trim(), 400);
            if preview.is_empty() {
                return Err(format!("MCP HTTP request failed ({status})"));
            }
            return Err(format!("MCP HTTP request failed ({status}): {preview}"));
        }

        let Some(expected_id) = expected_id else {
            return Ok(None);
        };
        if content_type.contains("text/event-stream") {
            read_sse_response(response, expected_id).await.map(Some)
        } else {
            let text = read_body(response).await?;
            if text.trim().is_empty() {
                return Err("MCP server returned an empty response body".to_string());
            }
            let value: Value = serde_json::from_str(&text)
                .map_err(|error| format!("invalid JSON from MCP server: {error}"))?;
            match match_json_rpc_response(&value, expected_id) {
                Some(outcome) => outcome.map(Some),
                None => Err("MCP server returned a response with an unexpected id".to_string()),
            }
        }
    }

    async fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let Some(session) = lock_or_recover(&self.session_id).clone() else {
            return;
        };
        let Some(session_value) = HeaderValue::from_str(&session).ok() else {
            return;
        };
        let mut headers = self.base_headers();
        headers.insert(HeaderName::from_static("mcp-session-id"), session_value);
        let request = self.client.delete(&self.url).headers(headers).send();
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, request).await;
    }
}

async fn read_body(response: reqwest::Response) -> Result<String, String> {
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| format!("failed to read MCP HTTP response: {error}"))?;
        let remaining = MAX_HTTP_BODY_BYTES.saturating_sub(body.len());
        if chunk.len() > remaining {
            body.extend_from_slice(&chunk[..remaining]);
            break;
        }
        body.extend_from_slice(&chunk);
        if body.len() >= MAX_HTTP_BODY_BYTES {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

async fn read_sse_response(response: reqwest::Response, expected_id: u64) -> Result<Value, String> {
    let mut parser = SseParser::new();
    let mut pending: Vec<u8> = Vec::new();
    let mut total = 0usize;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| format!("failed to read MCP SSE response: {error}"))?;
        total += chunk.len();
        if total > MAX_HTTP_BODY_BYTES {
            return Err("MCP SSE response exceeded size limit".to_string());
        }
        pending.extend_from_slice(&chunk);
        while let Some(index) = pending.iter().position(|byte| *byte == b'\n') {
            let mut line_bytes: Vec<u8> = pending.drain(..=index).collect();
            line_bytes.pop();
            let line = String::from_utf8_lossy(&line_bytes);
            if let Some(message) = parser.push_line(line.as_ref()) {
                if let Some(outcome) = match_json_rpc_response(&message, expected_id) {
                    return outcome;
                }
            }
        }
    }
    if !pending.is_empty() {
        let line = String::from_utf8_lossy(&pending);
        if let Some(message) = parser.push_line(line.as_ref()) {
            if let Some(outcome) = match_json_rpc_response(&message, expected_id) {
                return outcome;
            }
        }
    }
    if let Some(message) = parser.finish() {
        if let Some(outcome) = match_json_rpc_response(&message, expected_id) {
            return outcome;
        }
    }
    Err("MCP SSE response did not include a matching JSON-RPC response".to_string())
}

struct SseParser {
    data_lines: Vec<String>,
}

impl SseParser {
    fn new() -> Self {
        Self {
            data_lines: Vec::new(),
        }
    }

    /// Feed one line (without its trailing newline). Returns a message when a blank line completes an event.
    fn push_line(&mut self, line: &str) -> Option<Value> {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            return self.flush();
        }
        if line.starts_with(':') {
            return None;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            let data = rest.strip_prefix(' ').unwrap_or(rest);
            self.data_lines.push(data.to_string());
        }
        None
    }

    fn finish(&mut self) -> Option<Value> {
        self.flush()
    }

    fn flush(&mut self) -> Option<Value> {
        if self.data_lines.is_empty() {
            return None;
        }
        let payload = self.data_lines.join("\n");
        self.data_lines.clear();
        serde_json::from_str::<Value>(&payload).ok()
    }
}

// ---------------------------------------------------------------------------
// JSON-RPC message helpers
// ---------------------------------------------------------------------------

fn json_rpc_id_matches(value: &Value, expected: u64) -> bool {
    match value {
        Value::Number(number) => number.as_u64() == Some(expected),
        Value::String(text) => text.parse::<u64>().ok() == Some(expected),
        _ => false,
    }
}

/// Returns the outcome when `message` is the JSON-RPC response for `expected_id`; `None` for notifications
/// and responses to other requests.
fn match_json_rpc_response(message: &Value, expected_id: u64) -> Option<Result<Value, String>> {
    let object = message.as_object()?;
    let id = object.get("id")?;
    if !json_rpc_id_matches(id, expected_id) {
        return None;
    }
    if let Some(error) = object.get("error") {
        return Some(Err(format_json_rpc_error(error)));
    }
    match object.get("result") {
        Some(result) => Some(Ok(result.clone())),
        None => Some(Err("JSON-RPC response is missing `result`".to_string())),
    }
}

fn format_json_rpc_error(error: &Value) -> String {
    let Some(object) = error.as_object() else {
        return format!("JSON-RPC error: {error}");
    };
    let message = object
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown error");
    match object.get("code").and_then(Value::as_i64) {
        Some(code) => format!("JSON-RPC error {code}: {message}"),
        None => format!("JSON-RPC error: {message}"),
    }
}

// ---------------------------------------------------------------------------
// Tool discovery and models
// ---------------------------------------------------------------------------

struct ListedTool {
    name: String,
    description: Option<String>,
    input_schema: Option<Value>,
}

struct ToolsPage {
    tools: Vec<ListedTool>,
    next_cursor: Option<String>,
}

fn parse_tools_page(result: &Value) -> Result<ToolsPage, String> {
    let object = result
        .as_object()
        .ok_or_else(|| "tools/list result is not an object".to_string())?;
    let tools = match object.get("tools") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.iter().filter_map(parse_listed_tool).collect(),
        Some(_) => return Err("`tools` is not an array".to_string()),
    };
    let next_cursor = object
        .get("nextCursor")
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok(ToolsPage { tools, next_cursor })
}

fn parse_listed_tool(value: &Value) -> Option<ListedTool> {
    let object = value.as_object()?;
    let name = object.get("name").and_then(Value::as_str)?;
    if name.is_empty() {
        return None;
    }
    let description = object
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_string);
    let input_schema = object.get("inputSchema").cloned();
    Some(ListedTool {
        name: name.to_string(),
        description,
        input_schema,
    })
}

fn build_input_schema(input_schema: Option<&Value>) -> Value {
    let mut schema = match input_schema {
        Some(Value::Object(object)) => sanitize_schema(Value::Object(object.clone())),
        _ => sanitize_schema(json!({})),
    };
    if let Value::Object(object) = &mut schema {
        if object.get("type").and_then(Value::as_str) != Some("object") {
            object.insert("type".to_string(), json!("object"));
        }
    }
    schema
}

fn sanitize_tool_name(server: &str, tool: &str) -> String {
    let raw = format!("{server}_{tool}");
    let sanitized: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let usable = if sanitized.is_empty() {
        "mcp_tool".to_string()
    } else {
        sanitized
    };
    truncate_ascii(&usable, MAX_TOOL_NAME_LEN)
}

fn truncate_ascii(value: &str, max_len: usize) -> String {
    if value.len() <= max_len {
        value.to_string()
    } else {
        value.chars().take(max_len).collect()
    }
}

fn unique_tool_name(base: &str, used: &mut HashSet<String>) -> String {
    if used.insert(base.to_string()) {
        return base.to_string();
    }
    for counter in 2..=10_000usize {
        let suffix = format!("_{counter}");
        let max_base = MAX_TOOL_NAME_LEN.saturating_sub(suffix.len());
        let candidate = format!("{}{}", truncate_ascii(base, max_base), suffix);
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    let fallback = format!(
        "{}_x",
        truncate_ascii(base, MAX_TOOL_NAME_LEN.saturating_sub(2))
    );
    used.insert(fallback.clone());
    fallback
}

// ---------------------------------------------------------------------------
// Tool implementation
// ---------------------------------------------------------------------------

struct McpTool {
    handle: Arc<ServerHandle>,
    server_name: String,
    tool_name: String,
    exposed_name: String,
    description: String,
    schema: Value,
}

impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.exposed_name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn schema(&self) -> Value {
        self.schema.clone()
    }

    fn execute<'a>(&'a self, input: Value, _ctx: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            let arguments = if input.is_object() {
                input
            } else if input.is_null() {
                json!({})
            } else {
                return Err(ToolError::new("MCP tool input must be a JSON object"));
            };
            let params = json!({
                "name": self.tool_name,
                "arguments": arguments,
            });
            let result = self
                .handle
                .request("tools/call", Some(params), CALL_TIMEOUT)
                .await
                .map_err(|error| {
                    ToolError::new(format!("MCP tool `{}` failed: {error}", self.exposed_name))
                })?;
            convert_tool_result(&result, &self.server_name, &self.tool_name)
        })
    }
}

fn convert_tool_result(result: &Value, server: &str, tool: &str) -> Result<ToolOutput, ToolError> {
    let object = result
        .as_object()
        .ok_or_else(|| ToolError::new("MCP tools/call result is not an object"))?;
    let is_error = object
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut parts = Vec::new();
    if let Some(Value::Array(items)) = object.get("content") {
        for item in items {
            if let Some(text) = summarize_content_item(item) {
                parts.push(text);
            }
        }
    }
    let structured = object
        .get("structuredContent")
        .filter(|value| !value.is_null());
    let mut text = parts.join("\n");
    if text.is_empty() {
        if let Some(structured) = structured {
            text = serde_json::to_string(structured)
                .unwrap_or_else(|_| "(structured content)".to_string());
        } else if is_error {
            text = "MCP tool returned an error".to_string();
        } else {
            text = "(empty result)".to_string();
        }
    }
    let bounded = truncate_utf8(&text, MAX_OUTPUT_BYTES);
    if is_error {
        return Err(ToolError::new(bounded));
    }
    let mut metadata = Map::new();
    metadata.insert("server".to_string(), json!(server));
    metadata.insert("tool".to_string(), json!(tool));
    metadata.insert("isError".to_string(), json!(is_error));
    if let Some(structured) = structured {
        metadata.insert("structuredContent".to_string(), Value::clone(structured));
    }
    Ok(ToolOutput::text(bounded).with_metadata(Value::Object(metadata)))
}

fn summarize_content_item(item: &Value) -> Option<String> {
    let object = item.as_object()?;
    let kind = object.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "text" => Some(
            object
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
        "image" => {
            let mime = object
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("image");
            let encoded_len = object
                .get("data")
                .and_then(Value::as_str)
                .map(|data| data.len())
                .unwrap_or(0);
            Some(format!("[image: {mime}, {encoded_len} base64 characters]"))
        }
        "resource" => {
            let resource = object.get("resource").and_then(Value::as_object);
            let uri = resource
                .and_then(|inner| inner.get("uri"))
                .and_then(Value::as_str)
                .or_else(|| object.get("uri").and_then(Value::as_str))
                .unwrap_or("resource");
            let mime = resource
                .and_then(|inner| inner.get("mimeType"))
                .and_then(Value::as_str)
                .or_else(|| object.get("mimeType").and_then(Value::as_str));
            let detail = if resource
                .and_then(|inner| inner.get("text"))
                .and_then(Value::as_str)
                .is_some()
            {
                "text"
            } else if resource
                .and_then(|inner| inner.get("blob"))
                .and_then(Value::as_str)
                .is_some()
            {
                "blob"
            } else {
                "resource"
            };
            let mime_part = mime.map(|mime| format!(", {mime}")).unwrap_or_default();
            Some(format!("[resource {uri} ({detail}{mime_part})]"))
        }
        "resource_link" => {
            let uri = object
                .get("uri")
                .and_then(Value::as_str)
                .unwrap_or("resource link");
            Some(format!("[resource link: {uri}]"))
        }
        other => Some(format!("[{other} content]")),
    }
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn set_status(statuses: &Mutex<HashMap<String, Value>>, name: &str, status: Value) {
    lock_or_recover(statuses).insert(name.to_string(), status);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_local_and_remote_configs() {
        let local = parse_server_config(&json!({
            "type": "local",
            "command": ["npx", "-y", "@modelcontextprotocol/server-everything"],
            "environment": { "TOKEN": "abc" },
            "cwd": "sub"
        }))
        .unwrap();
        match local {
            Some(ServerConfig::Local(config)) => {
                assert_eq!(config.command[0], "npx");
                assert_eq!(config.command.len(), 3);
                assert_eq!(
                    config.environment,
                    vec![("TOKEN".to_string(), "abc".to_string())]
                );
                assert_eq!(config.cwd.as_deref(), Some("sub"));
            }
            other => panic!("expected local config, got {other:?}"),
        }

        let string_command = parse_server_config(&json!({
            "command": "node server.js"
        }))
        .unwrap();
        match string_command {
            Some(ServerConfig::Local(config)) => {
                assert_eq!(
                    config.command,
                    vec!["node".to_string(), "server.js".to_string()]
                );
            }
            other => panic!("expected inferred local config, got {other:?}"),
        }

        let remote = parse_server_config(&json!({
            "url": "https://example.test/mcp",
            "headers": { "Authorization": "Bearer token" }
        }))
        .unwrap();
        match remote {
            Some(ServerConfig::Remote(config)) => {
                assert_eq!(config.url, "https://example.test/mcp");
                assert_eq!(
                    config.headers,
                    vec![("Authorization".to_string(), "Bearer token".to_string())]
                );
            }
            other => panic!("expected inferred remote config, got {other:?}"),
        }
    }

    #[test]
    fn skips_disabled_and_rejects_invalid_configs() {
        assert!(
            parse_server_config(&json!({
                "type": "local",
                "command": ["server"],
                "enabled": false
            }))
            .unwrap()
            .is_none()
        );
        assert!(
            parse_server_config(&json!({
                "type": "remote",
                "url": "https://example.test",
                "disabled": true
            }))
            .unwrap()
            .is_none()
        );
        assert!(parse_server_config(&json!([])).is_err());
        assert!(parse_server_config(&json!({ "type": "remote" })).is_err());
        assert!(parse_server_config(&json!({ "type": "local", "command": [] })).is_err());
        assert!(parse_server_config(&json!({ "type": "other", "url": "x" })).is_err());
    }

    #[test]
    fn sanitizes_and_truncates_tool_names() {
        let name = sanitize_tool_name("My Server!", "tool.with spaces");
        assert_eq!(name, "My_Server__tool_with_spaces");
        assert!(
            name.chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        );
        let long = sanitize_tool_name(&"s".repeat(80), &"t".repeat(80));
        assert!(long.len() <= MAX_TOOL_NAME_LEN);
    }

    #[test]
    fn makes_tool_names_unique_within_length_limit() {
        let mut used = HashSet::new();
        let base = sanitize_tool_name("srv", "tool");
        assert_eq!(unique_tool_name(&base, &mut used), "srv_tool");
        assert_eq!(unique_tool_name(&base, &mut used), "srv_tool_2");
        assert_eq!(unique_tool_name(&base, &mut used), "srv_tool_3");

        let long_base = sanitize_tool_name(&"a".repeat(80), "b");
        let first = unique_tool_name(&long_base, &mut used);
        let second = unique_tool_name(&long_base, &mut used);
        assert_ne!(first, second);
        assert!(second.len() <= MAX_TOOL_NAME_LEN);
    }

    #[test]
    fn matches_json_rpc_responses_by_id() {
        let response = json!({ "jsonrpc": "2.0", "id": 7, "result": { "ok": true } });
        match match_json_rpc_response(&response, 7) {
            Some(Ok(value)) => assert_eq!(value["ok"], true),
            other => panic!("expected result, got {other:?}"),
        }
        let string_id = json!({ "jsonrpc": "2.0", "id": "7", "result": {} });
        assert!(matches!(
            match_json_rpc_response(&string_id, 7),
            Some(Ok(_))
        ));
        assert!(match_json_rpc_response(&response, 8).is_none());
        let notification =
            json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" });
        assert!(match_json_rpc_response(&notification, 7).is_none());
        let error = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "error": { "code": -32601, "message": "Method not found" }
        });
        match match_json_rpc_response(&error, 7) {
            Some(Err(message)) => {
                assert!(message.contains("-32601"));
                assert!(message.contains("Method not found"));
            }
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[test]
    fn parses_sse_events_until_matching_response() {
        let body = concat!(
            ": keep-alive\n\n",
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n",
            "data: {\"jsonrpc\":\"2.0\",\n",
            "data: \"id\":3,\"result\":{\"tools\":[]}}\n\n"
        );
        let mut parser = SseParser::new();
        let mut found = None;
        for line in body.lines() {
            if let Some(message) = parser.push_line(line) {
                if let Some(outcome) = match_json_rpc_response(&message, 3) {
                    found = Some(outcome);
                    break;
                }
            }
        }
        if found.is_none() {
            if let Some(message) = parser.finish() {
                found = match_json_rpc_response(&message, 3);
            }
        }
        match found {
            Some(Ok(value)) => assert_eq!(value["tools"], json!([])),
            other => panic!("expected SSE result, got {other:?}"),
        }

        let mut parser = SseParser::new();
        let mut matched = false;
        for line in body.lines() {
            if let Some(message) = parser.push_line(line) {
                if match_json_rpc_response(&message, 99).is_some() {
                    matched = true;
                }
            }
        }
        if let Some(message) = parser.finish() {
            if match_json_rpc_response(&message, 99).is_some() {
                matched = true;
            }
        }
        assert!(!matched);
    }

    #[test]
    fn parses_tools_pages() {
        let page = parse_tools_page(&json!({
            "tools": [
                { "name": "echo", "description": "Echo", "inputSchema": { "type": "object" } },
                { "bad": true }
            ],
            "nextCursor": "next"
        }))
        .unwrap();
        assert_eq!(page.tools.len(), 1);
        assert_eq!(page.tools[0].name, "echo");
        assert_eq!(page.tools[0].description.as_deref(), Some("Echo"));
        assert_eq!(page.next_cursor.as_deref(), Some("next"));
    }

    #[test]
    fn builds_object_input_schemas() {
        let empty = build_input_schema(None);
        assert_eq!(empty["type"], "object");
        let existing = build_input_schema(Some(&json!({
            "properties": { "q": { "type": "string" } }
        })));
        assert_eq!(existing["type"], "object");
        assert_eq!(existing["properties"]["q"]["type"], "string");
        let forced = build_input_schema(Some(&json!({ "type": "string" })));
        assert_eq!(forced["type"], "object");
    }

    #[test]
    fn converts_tool_results_to_tool_output() {
        let result = json!({
            "content": [
                { "type": "text", "text": "hello" },
                { "type": "image", "mimeType": "image/png", "data": "abc" }
            ],
            "structuredContent": { "value": 1 }
        });
        let output = convert_tool_result(&result, "srv", "echo").unwrap();
        assert_eq!(
            output.content,
            "hello\n[image: image/png, 3 base64 characters]"
        );
        let metadata = output.metadata.unwrap();
        assert_eq!(metadata["server"], "srv");
        assert_eq!(metadata["tool"], "echo");
        assert_eq!(metadata["isError"], json!(false));
        assert_eq!(metadata["structuredContent"]["value"], 1);

        let error_result = json!({
            "isError": true,
            "content": [{ "type": "text", "text": "boom" }]
        });
        match convert_tool_result(&error_result, "srv", "fail") {
            Err(error) => assert_eq!(error.message, "boom"),
            Ok(_) => panic!("expected tool error"),
        }
    }
}
