//! Model Context Protocol client: connects configured MCP servers and registers their tools.
//!
//! Local servers speak newline-delimited JSON-RPC 2.0 over stdio; remote servers use the Streamable HTTP
//! transport (JSON or SSE responses). Connections start in the background so configuration never blocks startup.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex as AsyncMutex, oneshot};

use crate::config::ConfigService;
use crate::events::EventBus;
use crate::ssh_device::SshExecutor;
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
const MAX_CONNECT_ATTEMPTS: usize = 5;
const RECONNECT_ATTEMPTS: usize = 3;
const RETRY_BASE_DELAY: Duration = Duration::from_millis(250);
const RETRY_MAX_DELAY: Duration = Duration::from_secs(4);

fn call_timeout() -> Duration {
    std::env::var("OPENCODE_MCP_CALL_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|millis| *millis > 0)
        .map(Duration::from_millis)
        .unwrap_or(CALL_TIMEOUT)
}

fn format_timeout(timeout: Duration) -> String {
    if timeout.as_secs() > 0 {
        format!("{}s", timeout.as_secs())
    } else {
        format!("{}ms", timeout.as_millis())
    }
}

/// Owns background MCP connections and exposes configured server statuses for `GET /api/mcp`.
#[derive(Clone)]
pub struct McpManager {
    inner: Arc<Inner>,
}

struct Inner {
    /// Latest wire status object (`Mcp.Status`) by server name.
    statuses: Arc<Mutex<HashMap<String, Value>>>,
    /// Configuration order, used to return statuses deterministically.
    order: Mutex<Vec<String>>,
    /// Live connection slots kept alive so background connections (and stdio processes) outlive their startup task.
    connections: Mutex<HashMap<String, Arc<ServerSlot>>>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Model-facing tool names already claimed by MCP servers.
    #[allow(dead_code)]
    used_names: Arc<Mutex<HashSet<String>>>,
    /// Event bus and location used to publish `mcp.status.changed` so clients refresh their MCP list live.
    events: EventBus,
    location: Value,
    /// Native SSH device, when active. With MCP mode `remote`, configured servers run on that device over the same
    /// persistent SSH session (stdio or outbound HTTP only; nothing listens publicly).
    ssh: Option<Arc<SshExecutor>>,
}

/// Whether MCP servers/requests should run on the SSH device instead of this PC (`reallyopencode.mcp.ssh_mode`).
fn ssh_mcp_remote(config: &ConfigService) -> bool {
    if let Ok(value) = std::env::var("OPENCODE_SSH_MCP_MODE") {
        let mode = value.trim().to_ascii_lowercase();
        if mode == "remote" {
            return true;
        }
        if mode == "local" {
            return false;
        }
    }
    config
        .get("reallyopencode")
        .and_then(|root| {
            root.pointer("/mcp/ssh_mode")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .is_some_and(|mode| mode.eq_ignore_ascii_case("remote"))
}

impl McpManager {
    /// Reads `config.mcp_config()`, connects enabled servers in the background, and registers each discovered
    /// remote tool into `tools`.
    pub fn start(
        config: ConfigService,
        tools: ToolRegistry,
        events: EventBus,
        location: Value,
        ssh: Option<Arc<SshExecutor>>,
    ) -> Self {
        let used_names = Arc::new(Mutex::new(HashSet::new()));
        let manager = Self {
            inner: Arc::new(Inner {
                statuses: Arc::new(Mutex::new(HashMap::new())),
                order: Mutex::new(Vec::new()),
                connections: Mutex::new(HashMap::new()),
                tasks: Mutex::new(Vec::new()),
                used_names,
                events,
                location,
                ssh,
            }),
        };
        manager.reload(&config, &tools);
        manager
    }

    /// Close existing connections and reconnect from the current config snapshot.
    pub fn reload(&self, config: &ConfigService, tools: &ToolRegistry) {
        self.shutdown();
        lock_or_recover(&self.inner.statuses).clear();
        let mcp_config = config.mcp_config();
        let directory = config.directory();
        let remote = self.inner.ssh.is_some() && ssh_mcp_remote(config);
        if remote {
            tracing::info!(
                "MCP mode for the SSH device is remote: servers run on the device over the persistent SSH session"
            );
        }
        let order: Vec<String> = mcp_config.keys().cloned().collect();
        *lock_or_recover(&self.inner.order) = order;
        for (name, raw) in mcp_config {
            match parse_server_config(&raw) {
                Ok(None) => {
                    set_status(
                        &self.inner.statuses,
                        &self.inner.events,
                        &self.inner.location,
                        &name,
                        json!({ "status": "disabled" }),
                    );
                }
                Err(error) => {
                    tracing::warn!(server = %name, error = %error, "invalid MCP server configuration");
                    set_status(
                        &self.inner.statuses,
                        &self.inner.events,
                        &self.inner.location,
                        &name,
                        json!({ "status": "failed", "error": error }),
                    );
                }
                Ok(Some(server_config)) => {
                    set_status(
                        &self.inner.statuses,
                        &self.inner.events,
                        &self.inner.location,
                        &name,
                        json!({ "status": "pending" }),
                    );
                    let slot = Arc::new(ServerSlot::new(
                        name.clone(),
                        server_config,
                        directory.clone(),
                        tools.clone(),
                        self.inner.used_names.clone(),
                        self.inner.statuses.clone(),
                        self.inner.events.clone(),
                        self.inner.location.clone(),
                        self.inner.ssh.clone(),
                        remote,
                    ));
                    lock_or_recover(&self.inner.connections).insert(name.clone(), slot.clone());
                    let task = tokio::spawn(async move {
                        supervise_connection(slot).await;
                    });
                    lock_or_recover(&self.inner.tasks).push(task);
                }
            }
        }
    }

    /// Wire status objects for `GET /api/mcp` (`data` array entries), shaped as `Mcp.Server`.
    pub fn statuses(&self) -> Vec<Value> {
        let statuses = lock_or_recover(&self.inner.statuses);
        lock_or_recover(&self.inner.order)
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
        let slots: Vec<Arc<ServerSlot>> = {
            let mut connections = lock_or_recover(&self.inner.connections);
            connections.drain().map(|(_, slot)| slot).collect()
        };
        for slot in slots {
            slot.shutdown();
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
    Stdio(Arc<StdioTransport>),
    Http(Arc<HttpTransport>),
    SshStdio(Arc<SshStdioTransport>),
    SshHttp(Arc<SshHttpTransport>),
}

impl Transport {
    fn is_closed(&self) -> bool {
        match self {
            Transport::Stdio(connection) => connection.is_closed(),
            Transport::Http(http) => http.is_closed(),
            Transport::SshStdio(connection) => connection.is_closed(),
            Transport::SshHttp(http) => http.is_closed(),
        }
    }

    fn mark_closed(&self) {
        match self {
            Transport::Stdio(connection) => connection.mark_closed(),
            Transport::Http(http) => http.mark_closed(),
            Transport::SshStdio(connection) => connection.mark_closed(),
            Transport::SshHttp(http) => http.mark_closed(),
        }
    }
}

impl ServerHandle {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || self.transport.is_closed()
    }

    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, String> {
        if self.is_closed() {
            return Err("MCP server connection is closed".to_string());
        }
        let operation = async {
            match &self.transport {
                Transport::Stdio(connection) => connection.request(method, params, timeout).await,
                Transport::Http(http) => http.request(method, params, timeout).await,
                Transport::SshStdio(connection) => connection.request(method, params, timeout).await,
                Transport::SshHttp(http) => http.request(method, params, timeout).await,
            }
        };
        match tokio::time::timeout(timeout, operation).await {
            Ok(result) => result,
            Err(_) => Err(format!(
                "MCP request `{method}` timed out after {}",
                format_timeout(timeout)
            )),
        }
    }

    async fn notify(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<(), String> {
        if self.is_closed() {
            return Err("MCP server connection is closed".to_string());
        }
        let operation = async {
            match &self.transport {
                Transport::Stdio(connection) => connection.notify(method, params, timeout).await,
                Transport::Http(http) => http.notify(method, params, timeout).await,
                Transport::SshStdio(connection) => connection.notify(method, params, timeout).await,
                Transport::SshHttp(http) => http.notify(method, params, timeout).await,
            }
        };
        match tokio::time::timeout(timeout, operation).await {
            Ok(result) => result,
            Err(_) => Err(format!(
                "MCP notification `{method}` timed out after {}",
                format_timeout(timeout)
            )),
        }
    }

    fn mark_closed(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.transport.mark_closed();
    }

    async fn close(&self) {
        self.mark_closed();
        match &self.transport {
            Transport::Stdio(connection) => connection.close().await,
            Transport::Http(http) => http.close().await,
            Transport::SshStdio(connection) => connection.close().await,
            Transport::SshHttp(http) => http.close().await,
        }
    }
}

async fn open_handle(
    server_name: &str,
    config: &ServerConfig,
    directory: &Path,
    ssh: Option<&Arc<SshExecutor>>,
    remote_device: bool,
) -> Result<ServerHandle, String> {
    let transport = match (config, ssh.filter(|_| remote_device)) {
        (ServerConfig::Local(local), Some(ssh)) => {
            // Default working directory is the SSH device's workspace root, never the local PC path.
            let remote_root = PathBuf::from(ssh.config().root.replace('\\', "/"));
            Transport::SshStdio(Arc::new(
                SshStdioTransport::open(ssh.clone(), server_name, local, &remote_root).await?,
            ))
        }
        (ServerConfig::Remote(remote), Some(ssh)) => {
            Transport::SshHttp(Arc::new(SshHttpTransport::new(ssh.clone(), remote)))
        }
        (ServerConfig::Local(local), None) => {
            let connection = spawn_stdio(server_name, local, directory).await?;
            Transport::Stdio(Arc::new(connection))
        }
        (ServerConfig::Remote(remote), None) => Transport::Http(Arc::new(HttpTransport::new(remote)?)),
    };
    Ok(ServerHandle {
        transport,
        closed: AtomicBool::new(false),
    })
}

async fn initialize_handle(handle: &ServerHandle) -> Result<(), String> {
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
    Ok(())
}

/// One configured MCP server. Owns reconnection state so registered tools can survive transport loss.
struct ServerSlot {
    name: String,
    config: ServerConfig,
    directory: PathBuf,
    tools: ToolRegistry,
    used_names: Arc<Mutex<HashSet<String>>>,
    statuses: Arc<Mutex<HashMap<String, Value>>>,
    events: EventBus,
    location: Value,
    ssh: Option<Arc<SshExecutor>>,
    remote_device: bool,
    current: Mutex<Option<Arc<ServerHandle>>>,
    connect_lock: AsyncMutex<()>,
    shutting_down: AtomicBool,
}

impl ServerSlot {
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        config: ServerConfig,
        directory: PathBuf,
        tools: ToolRegistry,
        used_names: Arc<Mutex<HashSet<String>>>,
        statuses: Arc<Mutex<HashMap<String, Value>>>,
        events: EventBus,
        location: Value,
        ssh: Option<Arc<SshExecutor>>,
        remote_device: bool,
    ) -> Self {
        Self {
            name,
            config,
            directory,
            tools,
            used_names,
            statuses,
            events,
            location,
            ssh,
            remote_device,
            current: Mutex::new(None),
            connect_lock: AsyncMutex::new(()),
            shutting_down: AtomicBool::new(false),
        }
    }

    fn current_handle(&self) -> Option<Arc<ServerHandle>> {
        lock_or_recover(&self.current)
            .clone()
            .filter(|handle| !handle.is_closed())
    }

    async fn establish(&self) -> Result<Arc<ServerHandle>, String> {
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err("MCP server connection is closed".to_string());
        }
        let handle = Arc::new(
            open_handle(
                &self.name,
                &self.config,
                &self.directory,
                self.ssh.as_ref(),
                self.remote_device,
            )
            .await?,
        );
        if let Err(error) = initialize_handle(&handle).await {
            handle.close().await;
            return Err(error);
        }
        Ok(handle)
    }

    async fn connect_and_register(self: &Arc<Self>) -> Result<(), String> {
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err("MCP server connection is closed".to_string());
        }
        let _guard = self.connect_lock.lock().await;
        if self.current_handle().is_some() {
            return Ok(());
        }
        let handle = self.establish().await?;
        let listed = match self.list_all_tools(&handle).await {
            Ok(listed) => listed,
            Err(error) => {
                handle.close().await;
                return Err(error);
            }
        };
        self.register_tools(listed);
        *lock_or_recover(&self.current) = Some(handle);
        set_status(
            &self.statuses,
            &self.events,
            &self.location,
            &self.name,
            json!({ "status": "connected" }),
        );
        Ok(())
    }

    async fn list_all_tools(&self, handle: &ServerHandle) -> Result<Vec<ListedTool>, String> {
        let mut cursor: Option<String> = None;
        let mut pages = 0usize;
        let mut seen_tools = HashSet::new();
        let mut listed = Vec::new();
        loop {
            if pages >= MAX_LIST_PAGES {
                tracing::warn!(
                    server = %self.name,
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
            for tool in page.tools {
                if seen_tools.insert(tool.name.clone()) {
                    listed.push(tool);
                }
            }
            let Some(next) = page.next_cursor else {
                break;
            };
            if next.is_empty() || cursor.as_deref() == Some(next.as_str()) {
                break;
            }
            cursor = Some(next);
        }
        Ok(listed)
    }

    fn register_tools(self: &Arc<Self>, listed: Vec<ListedTool>) {
        let mut registered = 0usize;
        for ListedTool {
            name: tool_name,
            description,
            input_schema,
        } in listed
        {
            let base = sanitize_tool_name(&self.name, &tool_name);
            let exposed = {
                let mut used = lock_or_recover(&self.used_names);
                unique_tool_name(&base, &mut used)
            };
            let description = match description {
                Some(text) if !text.trim().is_empty() => text,
                _ => format!("MCP tool {tool_name}"),
            };
            let schema = build_input_schema(input_schema.as_ref());
            self.tools.register(Arc::new(McpTool {
                slot: self.clone(),
                server_name: self.name.clone(),
                tool_name,
                exposed_name: exposed,
                description,
                schema,
            }));
            registered += 1;
        }
        tracing::info!(server = %self.name, tools = registered, "MCP server connected");
    }

    async fn acquire_handle(&self) -> Result<Arc<ServerHandle>, String> {
        if let Some(handle) = self.current_handle() {
            return Ok(handle);
        }
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err("MCP server connection is closed".to_string());
        }
        let stale = lock_or_recover(&self.current).take();
        if let Some(stale) = stale {
            stale.close().await;
        }
        let _guard = self.connect_lock.lock().await;
        if let Some(handle) = self.current_handle() {
            return Ok(handle);
        }
        let mut last_error = "MCP server connection is closed".to_string();
        for attempt in 1..=RECONNECT_ATTEMPTS {
            if self.shutting_down.load(Ordering::SeqCst) {
                return Err(last_error);
            }
            match self.establish().await {
                Ok(handle) => {
                    *lock_or_recover(&self.current) = Some(handle.clone());
                    set_status(
                        &self.statuses,
                        &self.events,
                        &self.location,
                        &self.name,
                        json!({ "status": "connected" }),
                    );
                    tracing::info!(server = %self.name, attempt, "MCP server reconnected");
                    return Ok(handle);
                }
                Err(error) => {
                    last_error = error;
                    if attempt < RECONNECT_ATTEMPTS {
                        let delay = RETRY_BASE_DELAY
                            .saturating_mul(1u32 << (attempt - 1).min(8))
                            .min(RETRY_MAX_DELAY);
                        tokio::time::sleep(delay).await;
                    }
                }
            }
        }
        set_status(
            &self.statuses,
            &self.events,
            &self.location,
            &self.name,
            json!({ "status": "failed", "error": last_error }),
        );
        Err(last_error)
    }

    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, String> {
        let operation = async {
            let handle = self.acquire_handle().await?;
            handle.request(method, params, timeout).await
        };
        match tokio::time::timeout(timeout, operation).await {
            Ok(result) => result,
            Err(_) => Err(format!(
                "MCP request `{method}` timed out after {}",
                format_timeout(timeout)
            )),
        }
    }

    fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        let handle = lock_or_recover(&self.current).take();
        let Some(handle) = handle else {
            return;
        };
        handle.mark_closed();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = tokio::time::timeout(CLOSE_TIMEOUT, handle.close()).await;
            });
        }
    }
}

async fn supervise_connection(slot: Arc<ServerSlot>) {
    let mut delay = RETRY_BASE_DELAY;
    for attempt in 1..=MAX_CONNECT_ATTEMPTS {
        match slot.connect_and_register().await {
            Ok(()) => return,
            Err(error) => {
                set_status(
                    &slot.statuses,
                    &slot.events,
                    &slot.location,
                    &slot.name,
                    json!({ "status": "failed", "error": error }),
                );
                if attempt >= MAX_CONNECT_ATTEMPTS {
                    tracing::warn!(
                        server = %slot.name,
                        attempt,
                        error = %error,
                        "MCP server failed to connect; giving up"
                    );
                    return;
                }
                tracing::warn!(
                    server = %slot.name,
                    attempt,
                    error = %error,
                    "MCP server failed to connect; retrying"
                );
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(RETRY_MAX_DELAY);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Stdio transport
// ---------------------------------------------------------------------------

type PendingMap = Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>;

struct StdioShared {
    pending: PendingMap,
    closed: AtomicBool,
    reason: Mutex<Option<String>>,
    child: Mutex<Option<Child>>,
    reader_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl StdioShared {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn fail_all(&self, reason: &str, mark_closed: bool) {
        if mark_closed {
            self.closed.store(true, Ordering::SeqCst);
        }
        {
            let mut stored = lock_or_recover(&self.reason);
            if stored.is_none() {
                *stored = Some(reason.to_string());
            }
        }
        let senders: Vec<oneshot::Sender<Result<Value, String>>> = {
            let mut pending = lock_or_recover(&self.pending);
            pending.drain().map(|(_, sender)| sender).collect()
        };
        for sender in senders {
            let _ = sender.send(Err(reason.to_string()));
        }
    }

    fn closed_message(&self) -> String {
        match &*lock_or_recover(&self.reason) {
            Some(reason) => reason.clone(),
            None => "MCP server connection is closed".to_string(),
        }
    }
}

impl Drop for StdioShared {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(mut child) = self.child.lock() {
            if let Some(child) = child.as_mut() {
                let _ = child.start_kill();
            }
        }
        if let Ok(mut task) = self.reader_task.lock() {
            if let Some(task) = task.take() {
                task.abort();
            }
        }
    }
}

struct PendingGuard<'a> {
    shared: &'a StdioShared,
    id: u64,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        lock_or_recover(&self.shared.pending).remove(&self.id);
    }
}

struct StdioTransport {
    stdin: AsyncMutex<ChildStdin>,
    next_id: AtomicU64,
    shared: Arc<StdioShared>,
}

impl StdioTransport {
    fn is_closed(&self) -> bool {
        self.shared.is_closed()
    }

    fn mark_closed(&self) {
        self.shared
            .fail_all("MCP server connection is closed", true);
        if let Ok(mut child) = self.shared.child.lock() {
            if let Some(child) = child.as_mut() {
                let _ = child.start_kill();
            }
        }
    }

    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, String> {
        if self.shared.is_closed() {
            return Err(self.shared.closed_message());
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
        let (sender, receiver) = oneshot::channel();
        lock_or_recover(&self.shared.pending).insert(id, sender);
        let _guard = PendingGuard {
            shared: &self.shared,
            id,
        };
        let operation = async {
            {
                let mut stdin = self.stdin.lock().await;
                if self.shared.is_closed() {
                    return Err(self.shared.closed_message());
                }
                if let Err(error) = write_message(&mut stdin, &message).await {
                    let reason = format!("failed to write to MCP server: {error}");
                    self.shared.fail_all(&reason, true);
                    return Err(reason);
                }
            }
            match receiver.await {
                Ok(result) => result,
                Err(_) => Err(self.shared.closed_message()),
            }
        };
        match tokio::time::timeout(timeout, operation).await {
            Ok(result) => result,
            Err(_) => Err(format!(
                "MCP request `{method}` timed out after {}",
                format_timeout(timeout)
            )),
        }
    }

    async fn notify(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<(), String> {
        if self.shared.is_closed() {
            return Err(self.shared.closed_message());
        }
        let mut object = Map::new();
        object.insert("jsonrpc".to_string(), json!("2.0"));
        object.insert("method".to_string(), json!(method));
        if let Some(params) = params {
            object.insert("params".to_string(), params);
        }
        let message = Value::Object(object);
        let operation = async {
            let mut stdin = self.stdin.lock().await;
            if self.shared.is_closed() {
                return Err(self.shared.closed_message());
            }
            if let Err(error) = write_message(&mut stdin, &message).await {
                let reason = format!("failed to write to MCP server: {error}");
                self.shared.fail_all(&reason, true);
                return Err(reason);
            }
            Ok(())
        };
        match tokio::time::timeout(timeout, operation).await {
            Ok(result) => result,
            Err(_) => Err(format!(
                "MCP notification `{method}` timed out after {}",
                format_timeout(timeout)
            )),
        }
    }

    async fn close(&self) {
        self.shared
            .fail_all("MCP server connection is closed", true);
        let child = lock_or_recover(&self.shared.child).take();
        if let Some(mut child) = child {
            let kill = child.kill();
            if tokio::time::timeout(CLOSE_TIMEOUT, kill).await.is_err() {
                tracing::debug!("timed out waiting for MCP server process to exit");
            }
        }
        let task = lock_or_recover(&self.shared.reader_task).take();
        if let Some(task) = task {
            task.abort();
        }
    }
}

async fn write_message(stdin: &mut ChildStdin, message: &Value) -> Result<(), String> {
    let mut line = serde_json::to_string(message)
        .map_err(|error| format!("failed to encode JSON-RPC message: {error}"))?;
    line.push('\n');
    stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|error| format!("{error}"))?;
    stdin
        .flush()
        .await
        .map_err(|error| format!("failed to flush MCP server input: {error}"))?;
    Ok(())
}

fn spawn_stdio_reader(shared: &Arc<StdioShared>, stdout: ChildStdout) {
    let weak: Weak<StdioShared> = Arc::downgrade(shared);
    let task = tokio::spawn(async move {
        let mut stdout = BufReader::new(stdout);
        let reason = loop {
            let mut line = String::new();
            match stdout.read_line(&mut line).await {
                Ok(0) => break "MCP server closed stdout".to_string(),
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let message: Value = match serde_json::from_str(trimmed) {
                        Ok(value) => value,
                        Err(error) => {
                            tracing::debug!(
                                error = %error,
                                "ignoring non-JSON line from MCP server"
                            );
                            continue;
                        }
                    };
                    let Some(shared) = weak.upgrade() else {
                        return;
                    };
                    dispatch_stdio_message(&shared, &message);
                }
                Err(error) => break format!("failed to read from MCP server: {error}"),
            }
        };
        let Some(shared) = weak.upgrade() else {
            return;
        };
        let reason = match lock_or_recover(&shared.child).as_mut() {
            Some(child) => match child.try_wait() {
                Ok(Some(status)) => format!("MCP server process exited ({status})"),
                _ => reason,
            },
            None => reason,
        };
        shared.fail_all(&reason, true);
    });
    *lock_or_recover(&shared.reader_task) = Some(task);
}

fn dispatch_stdio_message(shared: &StdioShared, message: &Value) {
    let Some(object) = message.as_object() else {
        return;
    };
    if object.contains_key("method") {
        return;
    }
    let Some(id_value) = object.get("id") else {
        return;
    };
    let id = match id_value {
        Value::Number(number) => match number.as_u64() {
            Some(id) => id,
            None => return,
        },
        Value::String(text) => match text.parse::<u64>() {
            Ok(id) => id,
            Err(_) => return,
        },
        _ => return,
    };
    let Some(outcome) = match_json_rpc_response(message, id) else {
        return;
    };
    let sender = lock_or_recover(&shared.pending).remove(&id);
    if let Some(sender) = sender {
        let _ = sender.send(outcome);
    }
}

async fn spawn_stdio(
    server_name: &str,
    config: &LocalConfig,
    directory: &Path,
) -> Result<StdioTransport, String> {
    let Some((program, args)) = config.command.split_first() else {
        return Err("local MCP server command is empty".to_string());
    };
    let mut command = Command::new(program);
    crate::util::hide_console(&mut command);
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
    let shared = Arc::new(StdioShared {
        pending: Mutex::new(HashMap::new()),
        closed: AtomicBool::new(false),
        reason: Mutex::new(None),
        child: Mutex::new(Some(child)),
        reader_task: Mutex::new(None),
    });
    spawn_stdio_reader(&shared, stdout);
    Ok(StdioTransport {
        stdin: AsyncMutex::new(stdin),
        next_id: AtomicU64::new(1),
        shared,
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

/// Stdio MCP server running on the SSH device. JSON-RPC lines are relayed through the persistent SSH helper
/// (`_mcp_send`/`_mcp_poll`); no port is opened on the device.
struct SshStdioTransport {
    ssh: Arc<SshExecutor>,
    remote_id: String,
    closed: AtomicBool,
    next_id: AtomicU64,
    /// One request at a time keeps response matching and remote polling simple and deterministic.
    lock: AsyncMutex<()>,
}

impl SshStdioTransport {
    async fn open(
        ssh: Arc<SshExecutor>,
        server_name: &str,
        config: &LocalConfig,
        directory: &Path,
    ) -> Result<Self, String> {
        let environment: Map<String, Value> = config
            .environment
            .iter()
            .map(|(key, value)| (key.clone(), json!(value)))
            .collect();
        let cwd = config
            .cwd
            .clone()
            .unwrap_or_else(|| directory.to_string_lossy().into_owned());
        let input = json!({
            "name": server_name,
            "command": config.command,
            "environment": environment,
            "cwd": cwd,
        });
        let response = ssh.remote_op("_mcp_start", input, 30_000).await?;
        let remote_id = response
            .pointer("/data/id")
            .and_then(Value::as_str)
            .ok_or_else(|| "SSH device did not return an MCP server id".to_string())?
            .to_owned();
        Ok(Self {
            ssh,
            remote_id,
            closed: AtomicBool::new(false),
            next_id: AtomicU64::new(1),
            lock: AsyncMutex::new(()),
        })
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn mark_closed(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    async fn send(&self, line: &str, timeout: Duration) -> Result<(), String> {
        let timeout_ms = timeout.as_millis().min(600_000) as u64;
        let input = json!({ "id": self.remote_id, "line": line });
        let response = self.ssh.remote_op("_mcp_send", input, timeout_ms.max(5_000)).await?;
        if response.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(())
        } else {
            Err("SSH device did not accept the MCP message".to_string())
        }
    }

    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, String> {
        let _guard = self.lock.lock().await;
        if self.is_closed() {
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
        let line = serde_json::to_string(&Value::Object(object))
            .map_err(|error| format!("failed to encode JSON-RPC message: {error}"))?;
        let deadline = tokio::time::Instant::now() + timeout;
        self.send(&line, timeout.min(Duration::from_secs(30))).await.map_err(|error| {
            self.mark_closed();
            error
        })?;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(format!(
                    "MCP request `{method}` timed out after {}",
                    format_timeout(timeout)
                ));
            }
            let remaining = deadline.saturating_duration_since(now);
            let poll_timeout = remaining.min(Duration::from_secs(30)).max(Duration::from_millis(1_000));
            let input = json!({ "id": self.remote_id });
            let response = match self
                .ssh
                .remote_op("_mcp_poll", input, poll_timeout.as_millis() as u64)
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    self.mark_closed();
                    return Err(error);
                }
            };
            let data = response.get("data").cloned().unwrap_or(Value::Null);
            let mut matched = None;
            let mut count = 0usize;
            if let Some(messages) = data.get("messages").and_then(Value::as_array) {
                count = messages.len();
                for message in messages {
                    if let Some(outcome) = match_json_rpc_response(message, id) {
                        matched = Some(outcome);
                        break;
                    }
                }
            }
            if let Some(outcome) = matched {
                return outcome;
            }
            if data.get("exited").and_then(Value::as_bool) == Some(true) && count == 0 {
                self.mark_closed();
                let stderr = data.get("stderr").and_then(Value::as_str).unwrap_or("").trim();
                let detail = if stderr.is_empty() {
                    String::new()
                } else {
                    format!(": {stderr}")
                };
                return Err(format!("MCP server on the SSH device exited{detail}"));
            }
            let wait = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .min(Duration::from_millis(15));
            tokio::time::sleep(wait).await;
        }
    }

    async fn notify(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<(), String> {
        let _guard = self.lock.lock().await;
        if self.is_closed() {
            return Err("MCP server connection is closed".to_string());
        }
        let mut object = Map::new();
        object.insert("jsonrpc".to_string(), json!("2.0"));
        object.insert("method".to_string(), json!(method));
        if let Some(params) = params {
            object.insert("params".to_string(), params);
        }
        let line = serde_json::to_string(&Value::Object(object))
            .map_err(|error| format!("failed to encode JSON-RPC message: {error}"))?;
        self.send(&line, timeout.min(Duration::from_secs(30))).await
    }

    async fn close(&self) {
        self.mark_closed();
        let input = json!({ "id": self.remote_id });
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, self.ssh.remote_op("_mcp_close", input, 2_000)).await;
    }
}

/// Remote MCP server reached over Streamable HTTP. Requests are sent from the SSH device itself (outbound only).
struct SshHttpTransport {
    ssh: Arc<SshExecutor>,
    url: String,
    headers: Vec<(String, String)>,
    session_id: Mutex<Option<String>>,
    closed: AtomicBool,
    next_id: AtomicU64,
    lock: AsyncMutex<()>,
}

impl SshHttpTransport {
    fn new(ssh: Arc<SshExecutor>, config: &RemoteConfig) -> Self {
        Self {
            ssh,
            url: config.url.clone(),
            headers: config.headers.clone(),
            session_id: Mutex::new(None),
            closed: AtomicBool::new(false),
            next_id: AtomicU64::new(1),
            lock: AsyncMutex::new(()),
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn mark_closed(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    async fn post(
        &self,
        method: &str,
        message: Option<&Value>,
        expected_id: Option<u64>,
        timeout: Duration,
    ) -> Result<Value, String> {
        let body = match message {
            Some(message) => Some(
                serde_json::to_string(message)
                    .map_err(|error| format!("failed to encode JSON-RPC message: {error}"))?,
            ),
            None => None,
        };
        let headers: Map<String, Value> = self
            .headers
            .iter()
            .map(|(key, value)| (key.clone(), json!(value)))
            .collect();
        let session = lock_or_recover(&self.session_id).clone();
        let timeout_ms = timeout.as_millis().clamp(1_000, 600_000) as u64;
        let input = json!({
            "url": self.url,
            "headers": headers,
            "method": method,
            "body": body,
            "expectedId": expected_id,
            "sessionId": session,
            "timeoutMs": timeout_ms,
        });
        let response = self
            .ssh
            .remote_op("_mcp_http", input, timeout_ms.saturating_add(5_000))
            .await?;
        if let Some(new_session) = response
            .pointer("/data/sessionId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            *lock_or_recover(&self.session_id) = Some(new_session.to_owned());
        }
        Ok(response)
    }

    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, String> {
        let _guard = self.lock.lock().await;
        if self.is_closed() {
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
        let response = self.post("POST", Some(&message), Some(id), timeout).await?;
        let incoming = response
            .pointer("/data/response")
            .cloned()
            .ok_or_else(|| "MCP server returned an empty response".to_string())?;
        match match_json_rpc_response(&incoming, id) {
            Some(outcome) => outcome,
            None => Err("MCP server returned a response with an unexpected id".to_string()),
        }
    }

    async fn notify(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<(), String> {
        let _guard = self.lock.lock().await;
        if self.is_closed() {
            return Err("MCP server connection is closed".to_string());
        }
        let mut object = Map::new();
        object.insert("jsonrpc".to_string(), json!("2.0"));
        object.insert("method".to_string(), json!(method));
        if let Some(params) = params {
            object.insert("params".to_string(), params);
        }
        let message = Value::Object(object);
        self.post("POST", Some(&message), None, timeout).await?;
        Ok(())
    }

    async fn close(&self) {
        self.mark_closed();
        let session = lock_or_recover(&self.session_id).take();
        if session.is_some() {
            let _ = tokio::time::timeout(
                CLOSE_TIMEOUT,
                self.post("DELETE", None, None, Duration::from_secs(2)),
            )
            .await;
        }
    }
}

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

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn mark_closed(&self) {
        self.closed.store(true, Ordering::SeqCst);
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
    slot: Arc<ServerSlot>,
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
                .slot
                .request("tools/call", Some(params), call_timeout())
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

fn set_status(
    statuses: &Mutex<HashMap<String, Value>>,
    events: &EventBus,
    location: &Value,
    name: &str,
    status: Value,
) {
    lock_or_recover(statuses).insert(name.to_string(), status);
    events.emit_full(
        "mcp.status.changed",
        json!({ "server": name }),
        Some(location.clone()),
        None,
    );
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

    #[test]
    fn stdio_fixture() {
        if std::env::var_os("OPENCODE_MCP_TEST_FIXTURE").is_none() {
            return;
        }
        use std::io::{BufRead, Write};

        if let Ok(marker) = std::env::var("OPENCODE_MCP_TEST_INIT_FAIL_ONCE") {
            if !Path::new(&marker).exists() {
                let _ = std::fs::write(&marker, b"1");
                std::process::exit(2);
            }
        }
        let partial_fail = std::env::var_os("OPENCODE_MCP_TEST_LIST_PARTIAL_FAIL").is_some();
        let stdin = std::io::stdin();
        let mut stdout = std::io::stdout();
        // Terminate any prefix line emitted by the libtest harness before JSON-RPC lines.
        let _ = writeln!(stdout);
        let _ = stdout.flush();

        for line in stdin.lock().lines() {
            let Ok(line) = line else {
                break;
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(message) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let method = message.get("method").and_then(Value::as_str).unwrap_or("");
            let id = message.get("id").cloned();
            match method {
                "initialize" => {
                    if let Some(id) = id {
                        let response = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": PROTOCOL_VERSION,
                                "capabilities": {},
                                "serverInfo": { "name": "fixture", "version": "0.1.0" }
                            }
                        });
                        let _ = writeln!(stdout, "{}", serde_json::to_string(&response).unwrap());
                        let _ = stdout.flush();
                    }
                }
                "notifications/initialized" => {}
                "tools/list" => {
                    let cursor = message
                        .get("params")
                        .and_then(|params| params.get("cursor"))
                        .and_then(Value::as_str);
                    if let Some(id) = id {
                        let response = if partial_fail && cursor == Some("page2") {
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": { "code": -32000, "message": "page2 failed" }
                            })
                        } else if partial_fail && cursor.is_none() {
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "tools": [{
                                        "name": "echo",
                                        "description": "Echo",
                                        "inputSchema": { "type": "object" }
                                    }],
                                    "nextCursor": "page2"
                                }
                            })
                        } else {
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "tools": [{
                                        "name": "echo",
                                        "description": "Echo",
                                        "inputSchema": { "type": "object" }
                                    }]
                                }
                            })
                        };
                        let _ = writeln!(stdout, "{}", serde_json::to_string(&response).unwrap());
                        let _ = stdout.flush();
                    }
                }
                "tools/call" => {
                    let name = message
                        .get("params")
                        .and_then(|params| params.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if name == "crash" {
                        let _ = stdout.flush();
                        std::process::exit(2);
                    }
                    if name == "hang" {
                        continue;
                    }
                    if let Some(id) = id {
                        let text = message
                            .get("params")
                            .and_then(|params| params.get("arguments"))
                            .and_then(|arguments| arguments.get("message"))
                            .and_then(Value::as_str)
                            .unwrap_or("ok");
                        let response = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": format!("echo:{text}") }]
                            }
                        });
                        let _ = writeln!(stdout, "{}", serde_json::to_string(&response).unwrap());
                        let _ = stdout.flush();
                    }
                }
                _ => {
                    if let Some(id) = id {
                        let response = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32601, "message": "Method not found" }
                        });
                        let _ = writeln!(stdout, "{}", serde_json::to_string(&response).unwrap());
                        let _ = stdout.flush();
                    }
                }
            }
        }
    }

    fn fixture_local(extra: Vec<(&str, String)>) -> LocalConfig {
        let exe = std::env::current_exe().expect("current test executable");
        let mut environment = vec![("OPENCODE_MCP_TEST_FIXTURE".to_string(), "1".to_string())];
        for (key, value) in extra {
            environment.push((key.to_string(), value));
        }
        LocalConfig {
            command: vec![
                exe.to_string_lossy().into_owned(),
                "mcp::tests::stdio_fixture".to_string(),
                "--exact".to_string(),
                "--nocapture".to_string(),
            ],
            environment,
            cwd: None,
        }
    }

    fn fixture_slot(local: LocalConfig) -> Arc<ServerSlot> {
        Arc::new(ServerSlot::new(
            "fixture".to_string(),
            ServerConfig::Local(local),
            std::env::temp_dir(),
            ToolRegistry::from_map(HashMap::new()),
            Arc::new(Mutex::new(HashSet::new())),
            Arc::new(Mutex::new(HashMap::new())),
            EventBus::new(),
            json!({ "directory": "/tmp" }),
            None,
            false,
        ))
    }

    #[tokio::test]
    async fn partial_tools_list_failure_registers_nothing_and_closes_handle() {
        let slot = fixture_slot(fixture_local(vec![(
            "OPENCODE_MCP_TEST_LIST_PARTIAL_FAIL",
            "1".to_string(),
        )]));
        let error = slot.connect_and_register().await.unwrap_err();
        assert!(error.contains("tools/list failed"), "{error}");
        assert!(slot.tools.names().is_empty());
        assert!(lock_or_recover(&slot.used_names).is_empty());
        assert!(lock_or_recover(&slot.current).is_none());
    }

    #[tokio::test]
    async fn process_exit_fails_inflight_and_reconnects_on_demand() {
        let slot = fixture_slot(fixture_local(Vec::new()));
        slot.connect_and_register().await.unwrap();
        assert_eq!(slot.tools.names(), vec!["fixture_echo".to_string()]);

        let error = tokio::time::timeout(
            Duration::from_secs(3),
            slot.request(
                "tools/call",
                Some(json!({ "name": "crash", "arguments": {} })),
                Duration::from_secs(30),
            ),
        )
        .await
        .expect("in-flight request should fail promptly")
        .unwrap_err();
        assert!(
            error.contains("exited") || error.contains("closed") || error.contains("failed"),
            "{error}"
        );
        let old_handle = lock_or_recover(&slot.current).clone().unwrap();
        assert!(old_handle.is_closed());

        let result = slot
            .request(
                "tools/call",
                Some(json!({ "name": "echo", "arguments": { "message": "back" } })),
                Duration::from_secs(10),
            )
            .await
            .unwrap();
        assert_eq!(result["content"][0]["text"], "echo:back");
        let new_handle = slot.current_handle().unwrap();
        assert!(!Arc::ptr_eq(&old_handle, &new_handle));
        slot.shutdown();
    }

    #[tokio::test]
    async fn request_timeout_clears_pending_and_keeps_connection() {
        let slot = fixture_slot(fixture_local(Vec::new()));
        slot.connect_and_register().await.unwrap();
        let error = slot
            .request(
                "tools/call",
                Some(json!({ "name": "hang", "arguments": {} })),
                Duration::from_millis(200),
            )
            .await
            .unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        let handle = slot.current_handle().expect("connection should stay open");
        match &handle.transport {
            Transport::Stdio(connection) => {
                assert!(lock_or_recover(&connection.shared.pending).is_empty());
            }
            _ => panic!("expected stdio transport"),
        }
        let result = slot
            .request(
                "tools/call",
                Some(json!({ "name": "echo", "arguments": { "message": "after timeout" } })),
                Duration::from_secs(10),
            )
            .await
            .unwrap();
        assert_eq!(result["content"][0]["text"], "echo:after timeout");
        slot.shutdown();
    }

    #[tokio::test]
    async fn retries_initial_connect_with_bounded_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("attempted");
        let slot = fixture_slot(fixture_local(vec![(
            "OPENCODE_MCP_TEST_INIT_FAIL_ONCE",
            marker.to_string_lossy().into_owned(),
        )]));
        let task = tokio::spawn({
            let slot = slot.clone();
            async move {
                supervise_connection(slot).await;
            }
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while tokio::time::Instant::now() < deadline {
            if slot.current_handle().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(marker.exists(), "first attempt should have run");
        assert!(
            slot.current_handle().is_some(),
            "supervisor should retry and connect"
        );
        assert!(slot.tools.names().contains(&"fixture_echo".to_string()));
        task.await.unwrap();
        slot.shutdown();
    }

    #[tokio::test]
    async fn shutdown_marks_handle_closed() {
        let slot = fixture_slot(fixture_local(Vec::new()));
        slot.connect_and_register().await.unwrap();
        let handle = slot.current_handle().unwrap();
        slot.shutdown();
        assert!(handle.is_closed());
    }
}
