//! PC worker bridge: workers connect outbound, long-poll for tool calls, and execute them on the PC.
//!
//! The server keeps a small registry of workers (their roots and capabilities) and routes tool calls
//! for sessions whose directory falls under a worker's `remoteRoot` to that worker.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::error::ApiError;
use crate::util::{new_id, now_ms};

/// Longest a worker poll request may wait before returning `call: null`.
pub const MAX_POLL_WAIT_MS: u64 = 20_000;
pub const DEFAULT_CALL_TIMEOUT_MS: u64 = 60_000;
pub const BASH_CALL_TIMEOUT_MS: u64 = 120_000;
/// Tools a PC worker can execute.
pub const SUPPORTED_WORKER_TOOLS: &[&str] =
    &["bash", "edit", "glob", "grep", "list", "read", "write"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkerRoot {
    pub remote_root: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PollRequest {
    #[serde(rename = "workerID")]
    pub worker_id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub roots: Vec<WorkerRoot>,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub wait_ms: Option<u64>,
    /// How many calls this machine will run at once (default 1). Each concurrent poll opens one slot.
    #[serde(default)]
    pub concurrency: Option<u32>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub os: Option<String>,
    #[serde(default)]
    pub arch: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkerCall {
    pub id: String,
    pub tool: String,
    pub input: Value,
    pub directory: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultRequest {
    #[serde(rename = "workerID")]
    pub worker_id: String,
    #[serde(rename = "callID")]
    pub call_id: String,
    pub ok: bool,
    #[serde(default)]
    pub output: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerStatus {
    #[serde(rename = "workerID")]
    pub worker_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub online: bool,
    pub roots: Vec<String>,
    pub tools: Vec<String>,
    pub last_seen: f64,
    /// Calls currently executing on this worker.
    pub busy: usize,
    /// Long-poll slots ready to take a call right now.
    pub available_slots: usize,
    /// Concurrency advertised by the worker (slots + busy, at least 1).
    pub concurrency: u32,
    pub calls: u64,
    pub failures: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_duration_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    pub connected_at: f64,
}

/// The result a worker reported for one call.
#[derive(Debug, Clone)]
pub struct WorkerResult {
    pub ok: bool,
    pub output: Option<String>,
    pub error: Option<String>,
    pub metadata: Option<Value>,
}

/// Where a tool call should run.
#[derive(Debug, Clone)]
pub enum Route {
    /// No worker claims a root containing the session directory: run the local server tool.
    Local,
    /// A matching online worker supports the tool.
    Worker(WorkerTarget),
    /// A worker claims this directory, but cannot take the call right now (offline/unsupported).
    Unavailable { message: String },
}

#[derive(Debug, Clone)]
pub struct WorkerTarget {
    pub worker_id: String,
    pub name: Option<String>,
    pub remote_root: String,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone)]
pub enum DispatchError {
    Offline(String),
    Busy { worker: String, concurrency: u32 },
    Timeout { worker: String, timeout_ms: u64 },
}

impl DispatchError {
    pub fn message(&self) -> String {
        match self {
            Self::Offline(worker) => {
                format!("PC worker \"{worker}\" went offline while executing the tool call")
            }
            Self::Busy {
                worker,
                concurrency,
            } => format!(
                "PC worker \"{worker}\" has all {concurrency} concurrent slot(s) busy; retry when a call finishes"
            ),
            Self::Timeout { worker, timeout_ms } => format!(
                "PC worker \"{worker}\" timed out after {}s",
                timeout_ms / 1000
            ),
        }
    }
}

struct WorkerEntry {
    name: Option<String>,
    roots: Vec<String>,
    tools: Vec<String>,
    version: Option<String>,
    platform: Option<String>,
    concurrency: u32,
    last_seen: f64,
    connected_at: f64,
    /// One entry per open long-poll request: each is a ready slot for a tool call.
    slots: HashMap<u64, mpsc::UnboundedSender<WorkerCall>>,
    busy: usize,
    calls: u64,
    failures: u64,
    last_duration_ms: Option<f64>,
    last_error: Option<String>,
}

impl WorkerEntry {
    fn new() -> Self {
        Self {
            name: None,
            roots: Vec::new(),
            tools: Vec::new(),
            version: None,
            platform: None,
            concurrency: 1,
            last_seen: 0.0,
            connected_at: 0.0,
            slots: HashMap::new(),
            busy: 0,
            calls: 0,
            failures: 0,
            last_duration_ms: None,
            last_error: None,
        }
    }

    fn online(&self) -> bool {
        !self.slots.is_empty() || self.busy > 0
    }
}

struct PendingCall {
    worker_id: String,
    started_ms: f64,
    tx: oneshot::Sender<WorkerResult>,
}

#[derive(Default)]
struct RegistryState {
    workers: HashMap<String, WorkerEntry>,
    pending: HashMap<String, PendingCall>,
    next_connection: u64,
    next_call: u64,
}

#[derive(Clone, Default)]
pub struct WorkerRegistry {
    inner: Arc<Mutex<RegistryState>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl WorkerRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers one long-poll slot for the worker and waits up to `waitMs` (capped at 20s) for a call.
    /// Workers can open several polls at once up to their advertised concurrency; each poll is a ready slot.
    pub async fn poll(&self, request: PollRequest) -> Result<Option<WorkerCall>, ApiError> {
        let worker_id = request.worker_id.trim().to_string();
        if worker_id.is_empty() {
            return Err(ApiError::bad_request("workerID must not be empty"));
        }
        let roots: Vec<String> = request
            .roots
            .into_iter()
            .map(|root| root.remote_root.trim().to_string())
            .filter(|root| !root.is_empty())
            .collect();
        if roots.is_empty() {
            return Err(ApiError::bad_request(
                "roots must contain at least one remoteRoot",
            ));
        }
        let tools: Vec<String> = request
            .tools
            .into_iter()
            .map(|tool| tool.trim().to_string())
            .filter(|tool| !tool.is_empty())
            .collect();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let connection = {
            let mut state = lock(&self.inner);
            prune_offline(&mut state);
            let connection = state.next_connection + 1;
            state.next_connection = connection;
            let entry = state
                .workers
                .entry(worker_id.clone())
                .or_insert_with(WorkerEntry::new);
            if let Some(name) = request.name.filter(|name| !name.trim().is_empty()) {
                entry.name = Some(name);
            }
            if let Some(version) = request.version.filter(|value| !value.trim().is_empty()) {
                entry.version = Some(version);
            }
            let platform = match (
                request
                    .os
                    .as_deref()
                    .filter(|value| !value.trim().is_empty()),
                request
                    .arch
                    .as_deref()
                    .filter(|value| !value.trim().is_empty()),
            ) {
                (Some(os), Some(arch)) => Some(format!("{os}/{arch}")),
                (Some(os), None) => Some(os.to_owned()),
                (None, Some(arch)) => Some(arch.to_owned()),
                (None, None) => None,
            };
            if platform.is_some() {
                entry.platform = platform;
            }
            entry.roots = roots;
            entry.tools = tools;
            if let Some(concurrency) = request.concurrency {
                entry.concurrency = concurrency.clamp(1, 32);
            }
            let now = now_ms();
            if entry.connected_at == 0.0 || !entry.online() {
                entry.connected_at = now;
            }
            entry.last_seen = now;
            // Bound duplicates from a crashed connection so a worker cannot pile up stale slots.
            if entry.slots.len() >= entry.concurrency as usize * 2 {
                entry.slots.clear();
            }
            entry.slots.insert(connection, tx);
            connection
        };

        let wait_ms = request
            .wait_ms
            .unwrap_or(MAX_POLL_WAIT_MS)
            .min(MAX_POLL_WAIT_MS);
        let call = if wait_ms == 0 {
            rx.try_recv().ok()
        } else {
            tokio::select! {
                biased;
                received = rx.recv() => received,
                _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => None,
            }
        };

        {
            let mut state = lock(&self.inner);
            if let Some(entry) = state.workers.get_mut(&worker_id) {
                entry.slots.remove(&connection);
                entry.last_seen = now_ms();
            }
            prune_offline(&mut state);
        }
        Ok(call)
    }

    /// Completes a pending call from the worker.
    pub fn complete(&self, request: ResultRequest) -> Result<(), ApiError> {
        let worker_id = request.worker_id.trim();
        let call_id = request.call_id.trim();
        if worker_id.is_empty() {
            return Err(ApiError::bad_request("workerID must not be empty"));
        }
        if call_id.is_empty() {
            return Err(ApiError::bad_request("callID must not be empty"));
        }
        let mut state = lock(&self.inner);
        let Some(pending) = state.pending.get(call_id) else {
            return Err(ApiError::not_found(
                "WorkerCallNotFoundError",
                format!("No pending worker call: {call_id}"),
            ));
        };
        if pending.worker_id != worker_id {
            return Err(ApiError::forbidden(format!(
                "Call {call_id} does not belong to worker {worker_id}"
            )));
        }
        let Some(pending) = state.pending.remove(call_id) else {
            return Err(ApiError::not_found(
                "WorkerCallNotFoundError",
                format!("No pending worker call: {call_id}"),
            ));
        };
        let now = now_ms();
        let duration = (now - pending.started_ms).max(0.0);
        let ok = request.ok;
        let error = request.error.clone();
        if let Some(entry) = state.workers.get_mut(worker_id) {
            entry.last_seen = now;
            entry.busy = entry.busy.saturating_sub(1);
            entry.calls = entry.calls.saturating_add(1);
            entry.last_duration_ms = Some((duration * 10.0).round() / 10.0);
            if ok {
                entry.last_error = None;
            } else {
                entry.failures = entry.failures.saturating_add(1);
                entry.last_error = error.map(|error| error.chars().take(240).collect());
            }
        }
        let _ = pending.tx.send(WorkerResult {
            ok,
            output: request.output,
            error: request.error,
            metadata: request.metadata,
        });
        Ok(())
    }

    /// Snapshot of registered workers, sorted by worker ID. Stale offline entries are pruned.
    pub fn list(&self) -> Vec<WorkerStatus> {
        let mut state = lock(&self.inner);
        prune_offline(&mut state);
        let mut workers: Vec<WorkerStatus> = state
            .workers
            .iter()
            .map(|(worker_id, entry)| WorkerStatus {
                worker_id: worker_id.clone(),
                name: entry.name.clone(),
                online: entry.online(),
                roots: entry.roots.clone(),
                tools: entry.tools.clone(),
                last_seen: entry.last_seen,
                busy: entry.busy,
                available_slots: entry.slots.len(),
                concurrency: entry
                    .concurrency
                    .max(entry.slots.len() as u32)
                    .max(entry.busy as u32)
                    .max(1),
                calls: entry.calls,
                failures: entry.failures,
                last_duration_ms: entry.last_duration_ms,
                last_error: entry.last_error.clone(),
                version: entry.version.clone(),
                platform: entry.platform.clone(),
                connected_at: entry.connected_at,
            })
            .collect();
        workers.sort_by(|a, b| a.worker_id.cmp(&b.worker_id));
        workers
    }

    /// Forgets a worker (its open polls end; pending calls fail immediately as offline on the caller side).
    pub fn remove(&self, worker_id: &str) -> bool {
        let mut state = lock(&self.inner);
        let Some(entry) = state.workers.remove(worker_id) else {
            return false;
        };
        drop(entry);
        // Dropping these senders makes in-flight dispatches return Offline instead of waiting for their timeout.
        state
            .pending
            .retain(|_, pending| pending.worker_id != worker_id);
        true
    }

    /// Chooses where a tool call for `directory` and `tool` should run.
    pub fn route(&self, directory: &str, tool: &str) -> Route {
        let directory = normalize_remote_path(directory);
        let state = lock(&self.inner);
        struct Candidate {
            depth: usize,
            /// Has a free long-poll slot right now (online + supports).
            ready: bool,
            /// Online (has a free slot or is executing a call).
            online: bool,
            supports: bool,
            /// Lower busy ratio wins among equally ready workers.
            load: u32,
            worker_id: String,
            route: Route,
        }
        let mut best: Option<Candidate> = None;
        for (worker_id, entry) in &state.workers {
            let Some(root) = entry
                .roots
                .iter()
                .filter_map(|root| {
                    let normalized = normalize_remote_path(root);
                    is_path_prefix(&normalized, &directory).then_some(normalized)
                })
                .max_by_key(|root| (path_depth(root), root.len()))
            else {
                continue;
            };
            let supports = entry.tools.iter().any(|name| name == tool);
            let online = entry.online();
            let has_slot = !entry.slots.is_empty();
            let ready = online && has_slot && supports;
            let timeout_ms = if tool == "bash" {
                BASH_CALL_TIMEOUT_MS
            } else {
                DEFAULT_CALL_TIMEOUT_MS
            };
            let label = entry.name.clone().unwrap_or_else(|| worker_id.clone());
            let route = if !online {
                Route::Unavailable {
                    message: format!(
                        "PC worker \"{label}\" ({worker_id}) is offline/unavailable for this session (root {root}). Start `opencode worker` on that PC or wait for it to reconnect."
                    ),
                }
            } else if !supports {
                Route::Unavailable {
                    message: format!(
                        "Tool \"{tool}\" is not supported by PC worker \"{label}\" ({worker_id}) for root {root}."
                    ),
                }
            } else if !has_slot {
                Route::Unavailable {
                    message: format!(
                        "PC worker \"{label}\" ({worker_id}) is busy with {} call(s) across {} slot(s); retry when a call finishes.",
                        entry.busy,
                        entry.concurrency.max(1)
                    ),
                }
            } else {
                Route::Worker(WorkerTarget {
                    worker_id: worker_id.clone(),
                    name: entry.name.clone(),
                    remote_root: root.clone(),
                    timeout_ms,
                })
            };
            let depth = path_depth(&root);
            let load = ((entry.busy * 1000) / entry.concurrency.max(1) as usize) as u32;
            let better = match &best {
                None => true,
                Some(current) => {
                    (depth, ready, online, supports)
                        > (
                            current.depth,
                            current.ready,
                            current.online,
                            current.supports,
                        )
                        || ((depth, ready, online, supports)
                            == (
                                current.depth,
                                current.ready,
                                current.online,
                                current.supports,
                            )
                            && (load < current.load
                                || (load == current.load
                                    && worker_id.as_str() < current.worker_id.as_str())))
                }
            };
            if better {
                best = Some(Candidate {
                    depth,
                    ready,
                    online,
                    supports,
                    load,
                    worker_id: worker_id.clone(),
                    route,
                });
            }
        }
        match best {
            None => Route::Local,
            Some(candidate) => candidate.route,
        }
    }

    /// Sends one tool call to the selected worker and awaits its result until `target.timeout_ms`.
    pub async fn dispatch(
        &self,
        target: &WorkerTarget,
        tool: &str,
        input: Value,
        directory: &str,
    ) -> Result<WorkerResult, DispatchError> {
        let (call_id, result_rx, timeout_ms) = {
            let mut state = lock(&self.inner);
            state.next_call += 1;
            let call_id = new_id("wcall");
            let Some(entry) = state.workers.get_mut(&target.worker_id) else {
                return Err(DispatchError::Offline(target.worker_id.clone()));
            };
            // Take one ready long-poll slot in deterministic connection order.
            let slot = entry.slots.keys().copied().min();
            let Some(slot) = slot else {
                let online = entry.online();
                let concurrency = entry.concurrency.max(1);
                return Err(if online {
                    DispatchError::Busy {
                        worker: target.worker_id.clone(),
                        concurrency,
                    }
                } else {
                    DispatchError::Offline(target.worker_id.clone())
                });
            };
            let Some(tx) = entry.slots.remove(&slot) else {
                return Err(DispatchError::Offline(target.worker_id.clone()));
            };
            entry.busy = entry.busy.saturating_add(1);
            entry.last_seen = now_ms();
            let (result_tx, result_rx) = oneshot::channel();
            state.pending.insert(
                call_id.clone(),
                PendingCall {
                    worker_id: target.worker_id.clone(),
                    started_ms: now_ms(),
                    tx: result_tx,
                },
            );
            let call = WorkerCall {
                id: call_id.clone(),
                tool: tool.to_string(),
                input,
                directory: directory.to_string(),
                timeout_ms: Some(target.timeout_ms),
            };
            if tx.send(call).is_err() {
                state.pending.remove(&call_id);
                if let Some(entry) = state.workers.get_mut(&target.worker_id) {
                    entry.busy = entry.busy.saturating_sub(1);
                }
                return Err(DispatchError::Offline(target.worker_id.clone()));
            }
            (call_id, result_rx, target.timeout_ms.max(1))
        };
        let _guard = PendingGuard {
            registry: self.clone(),
            call_id,
        };
        let outcome = tokio::time::timeout(Duration::from_millis(timeout_ms), result_rx).await;
        match outcome {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(_)) => Err(DispatchError::Offline(target.worker_id.clone())),
            Err(_) => Err(DispatchError::Timeout {
                worker: target.worker_id.clone(),
                timeout_ms,
            }),
        }
    }

    /// Removes a pending call best effort (used by cancellation/timeout paths).
    fn cancel_call(&self, call_id: &str) {
        let mut state = lock(&self.inner);
        if let Some(pending) = state.pending.remove(call_id)
            && let Some(entry) = state.workers.get_mut(&pending.worker_id)
        {
            entry.busy = entry.busy.saturating_sub(1);
            entry.last_seen = now_ms();
        }
    }
}

/// Keeps the registry bounded: drops offline workers beyond the newest 64 and any stale empty entries.
fn prune_offline(state: &mut RegistryState) {
    const KEEP_OFFLINE: usize = 64;
    let offline: Vec<(String, f64)> = state
        .workers
        .iter()
        .filter(|(_, entry)| !entry.online())
        .map(|(id, entry)| (id.clone(), entry.last_seen))
        .collect();
    if offline.len() <= KEEP_OFFLINE {
        return;
    }
    let mut offline = offline;
    offline.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    let remove = offline.len().saturating_sub(KEEP_OFFLINE);
    for (id, _) in offline.into_iter().take(remove) {
        state.workers.remove(&id);
    }
}

struct PendingGuard {
    registry: WorkerRegistry,
    call_id: String,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.registry.cancel_call(&self.call_id);
    }
}

/// Adds worker routing metadata to a tool result metadata object.
pub fn merge_worker_metadata(metadata: Option<Value>, target: &WorkerTarget) -> Option<Value> {
    let mut map = match metadata {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    map.insert("workerID".into(), json!(target.worker_id));
    map.insert("remoteRoot".into(), json!(target.remote_root));
    if let Some(name) = &target.name {
        map.insert("workerName".into(), json!(name));
    }
    Some(Value::Object(map))
}

/// Normalizes a path for remote-root prefix matching: forward slashes, no trailing slash, `.`/`..` resolved.
pub fn normalize_remote_path(input: &str) -> String {
    let replaced = input.trim().replace('\\', "/");
    if replaced.is_empty() {
        return String::new();
    }
    let mut prefix = String::new();
    let mut rest = replaced.as_str();
    if rest.len() >= 2 && rest.as_bytes()[0].is_ascii_alphabetic() && rest.as_bytes()[1] == b':' {
        prefix.push_str(&rest[..2]);
        prefix.push('/');
        rest = rest[2..].trim_start_matches('/');
    } else if let Some(after) = rest.strip_prefix('/') {
        prefix.push('/');
        rest = after.trim_start_matches('/');
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            parts.pop();
            continue;
        }
        parts.push(part);
    }
    if parts.is_empty() {
        if prefix.is_empty() {
            String::new()
        } else {
            prefix
        }
    } else {
        format!("{prefix}{}", parts.join("/"))
    }
}

fn path_components(path: &str) -> Vec<&str> {
    path.split('/').filter(|part| !part.is_empty()).collect()
}

fn is_path_prefix(root: &str, path: &str) -> bool {
    if root.is_empty() {
        return false;
    }
    let root_parts = path_components(root);
    let path_parts = path_components(path);
    if root_parts.len() > path_parts.len() {
        return false;
    }
    // "/" and "C:/" have no components but still root an absolute path.
    let root_absolute = root.starts_with('/') || (root.len() >= 2 && root.as_bytes()[1] == b':');
    let path_absolute = path.starts_with('/') || (path.len() >= 2 && path.as_bytes()[1] == b':');
    if root_absolute && !path_absolute {
        return false;
    }
    let root_drive = root
        .get(..2)
        .filter(|drive| drive.as_bytes().get(1) == Some(&b':'));
    let path_drive = path
        .get(..2)
        .filter(|drive| drive.as_bytes().get(1) == Some(&b':'));
    if let (Some(root_drive), Some(path_drive)) = (root_drive, path_drive)
        && !root_drive.eq_ignore_ascii_case(path_drive)
    {
        return false;
    }
    // Windows/drive paths compare case-insensitively; plain Unix paths stay case-sensitive.
    let fold = root.contains(':') || path.contains(':');
    root_parts
        .iter()
        .zip(path_parts.iter())
        .all(|(left, right)| {
            if fold {
                left.eq_ignore_ascii_case(right)
            } else {
                left == right
            }
        })
}

fn path_depth(path: &str) -> usize {
    let components = path_components(path).len();
    let absolute = path.starts_with('/') || path.contains(":/");
    components + usize::from(absolute)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(worker_id: &str, root: &str, tools: &[&str], wait_ms: u64) -> PollRequest {
        PollRequest {
            worker_id: worker_id.to_string(),
            name: Some(format!("pc-{worker_id}")),
            roots: vec![WorkerRoot {
                remote_root: root.to_string(),
            }],
            tools: tools.iter().map(|tool| tool.to_string()).collect(),
            wait_ms: Some(wait_ms),
            concurrency: Some(1),
            version: None,
            os: None,
            arch: None,
        }
    }

    #[tokio::test]
    async fn poll_returns_call_then_result_completes_it() {
        let registry = WorkerRegistry::new();
        let worker = registry.clone();
        let poll = tokio::spawn(async move {
            worker
                .poll(request("pc-1", "/projects/web/", &["read", "write"], 5_000))
                .await
                .expect("poll")
        });
        // Give the poll time to register the worker.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let route = registry.route("/projects/web/src", "read");
        let Route::Worker(target) = route else {
            panic!("expected worker route, got {route:?}");
        };
        assert_eq!(target.worker_id, "pc-1");
        assert_eq!(target.remote_root, "/projects/web");
        assert_eq!(target.timeout_ms, DEFAULT_CALL_TIMEOUT_MS);

        let result_registry = registry.clone();
        let complete = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            result_registry
                .complete(ResultRequest {
                    worker_id: "pc-1".into(),
                    call_id: "will-be-replaced".into(),
                    ok: true,
                    output: Some("nope".into()),
                    error: None,
                    metadata: None,
                })
                .expect_err("unknown call");
        });
        let dispatch_registry = registry.clone();
        let dispatched = tokio::spawn(async move {
            dispatch_registry
                .dispatch(
                    &target,
                    "read",
                    json!({"path": "src/main.rs"}),
                    "/projects/web/src",
                )
                .await
        });
        let call = poll.await.unwrap().expect("call");
        assert_eq!(call.tool, "read");
        assert_eq!(call.directory, "/projects/web/src");
        assert_eq!(call.input["path"], "src/main.rs");
        registry
            .complete(ResultRequest {
                worker_id: "pc-1".into(),
                call_id: call.id.clone(),
                ok: true,
                output: Some("hello".into()),
                error: None,
                metadata: Some(json!({"lines": 1})),
            })
            .expect("complete");
        complete.await.unwrap();
        let outcome = dispatched.await.unwrap().expect("worker result");
        assert!(outcome.ok);
        assert_eq!(outcome.output.as_deref(), Some("hello"));
        assert_eq!(outcome.metadata, Some(json!({"lines": 1})));

        // Poll ended, so the worker is offline until it polls again.
        assert!(matches!(
            registry.route("/projects/web", "read"),
            Route::Unavailable { .. }
        ));
        let workers = registry.list();
        assert_eq!(workers.len(), 1);
        assert!(!workers[0].online);
        assert_eq!(workers[0].roots, vec!["/projects/web/"]);
    }

    #[tokio::test]
    async fn poll_times_out_and_marks_worker_offline() {
        let registry = WorkerRegistry::new();
        let started = std::time::Instant::now();
        let call = registry
            .poll(request("pc-2", "/root/work", &["read"], 60))
            .await
            .expect("poll");
        assert!(call.is_none());
        assert!(started.elapsed() >= Duration::from_millis(50));
        let workers = registry.list();
        assert_eq!(workers.len(), 1);
        assert!(!workers[0].online);
    }

    #[test]
    fn route_selects_longest_root_deterministically_offline_and_unsupported() {
        let registry = WorkerRegistry::new();
        let mut receivers = Vec::new();
        {
            let mut state = lock(&registry.inner);
            for (id, root, tools, online) in [
                ("worker-b", "/srv/project", vec!["read"], true),
                (
                    "worker-a",
                    "/srv/project",
                    vec!["read"].into_iter().chain(["bash"]).collect::<Vec<_>>(),
                    true,
                ),
                ("worker-c", "/srv/project/sub", vec!["read"], true),
                ("worker-d", "/srv/other", vec!["read"], false),
            ] {
                let connection = state.next_connection + 1;
                state.next_connection = connection;
                let mut entry = WorkerEntry::new();
                entry.name = Some(id.to_string());
                entry.roots = vec![root.to_string()];
                entry.tools = tools.into_iter().map(str::to_string).collect();
                if online {
                    let (tx, rx) = mpsc::unbounded_channel();
                    receivers.push(rx);
                    entry.slots.insert(connection, tx);
                }
                state.workers.insert(id.to_string(), entry);
            }
        }
        // Longest root wins, even if a shorter root is also present.
        match registry.route("/srv/project/sub/file.rs", "read") {
            Route::Worker(target) => assert_eq!(target.worker_id, "worker-c"),
            other => panic!("unexpected {other:?}"),
        }
        // Same root: worker-a supports bash while worker-b does not.
        match registry.route("/srv/project/src", "bash") {
            Route::Worker(target) => {
                assert_eq!(target.worker_id, "worker-a");
                assert_eq!(target.timeout_ms, BASH_CALL_TIMEOUT_MS);
            }
            other => panic!("unexpected {other:?}"),
        }
        // Same root and tool: deterministic by worker ID.
        match registry.route("/srv/project/src", "read") {
            Route::Worker(target) => assert_eq!(target.worker_id, "worker-a"),
            other => panic!("unexpected {other:?}"),
        }
        // Offline root fails clearly.
        match registry.route("/srv/other/x", "read") {
            Route::Unavailable { message } => assert!(message.contains("offline/unavailable")),
            other => panic!("unexpected {other:?}"),
        }
        // Unsupported tool fails clearly.
        match registry.route("/srv/project/sub/x", "write") {
            Route::Unavailable { message } => assert!(message.contains("not supported")),
            other => panic!("unexpected {other:?}"),
        }
        // No matching root at all uses local tools.
        assert!(matches!(
            registry.route("/srv/unrelated", "read"),
            Route::Local
        ));
        // Prefix match is component-based, not raw string.
        assert!(matches!(
            registry.route("/srv/project2/x", "read"),
            Route::Local
        ));
    }

    #[tokio::test]
    async fn dispatch_times_out_and_cleans_pending() {
        let registry = WorkerRegistry::new();
        let worker = registry.clone();
        let poll = tokio::spawn(async move {
            let call = worker
                .poll(request("pc-slow", "/retro", &["read"], 5_000))
                .await
                .expect("poll");
            // Keep the call without completing it.
            tokio::time::sleep(Duration::from_millis(300)).await;
            call
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        let Route::Worker(mut target) = registry.route("/retro", "read") else {
            panic!("expected worker");
        };
        target.timeout_ms = 60;
        let error = registry
            .dispatch(&target, "read", json!({"path": "a"}), "/retro")
            .await
            .expect_err("timeout");
        assert!(matches!(
            error,
            DispatchError::Timeout { timeout_ms: 60, .. }
        ));
        assert!(lock(&registry.inner).pending.is_empty());
        let call = poll.await.unwrap();
        assert!(call.is_some(), "call was still delivered");
    }

    #[tokio::test]
    async fn dispatch_to_offline_worker_fails() {
        let registry = WorkerRegistry::new();
        let target = WorkerTarget {
            worker_id: "missing".into(),
            name: None,
            remote_root: "/x".into(),
            timeout_ms: 100,
        };
        let error = registry
            .dispatch(&target, "read", json!({}), "/x")
            .await
            .expect_err("offline");
        assert!(matches!(error, DispatchError::Offline(_)));
    }

    #[tokio::test]
    async fn concurrent_polls_allow_parallel_calls_and_report_load() {
        let registry = WorkerRegistry::new();
        let mut req = request("pc-par", "/srv/parallel", &["read"], 5_000);
        req.concurrency = Some(2);
        let poll1 = tokio::spawn({
            let worker = registry.clone();
            let req = req.clone();
            async move { worker.poll(req).await.expect("poll 1") }
        });
        let poll2 = tokio::spawn({
            let worker = registry.clone();
            let req = req.clone();
            async move { worker.poll(req).await.expect("poll 2") }
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        let status = registry.list();
        assert_eq!(status.len(), 1);
        assert!(status[0].online);
        assert_eq!(status[0].available_slots, 2);
        assert_eq!(status[0].concurrency, 2);
        assert_eq!(status[0].busy, 0);

        let Route::Worker(target) = registry.route("/srv/parallel/src", "read") else {
            panic!("expected worker route");
        };
        let first = tokio::spawn({
            let worker = registry.clone();
            let target = target.clone();
            async move {
                worker
                    .dispatch(&target, "read", json!({"path": "a"}), "/srv/parallel")
                    .await
            }
        });
        let second = tokio::spawn({
            let worker = registry.clone();
            async move {
                worker
                    .dispatch(&target, "read", json!({"path": "b"}), "/srv/parallel")
                    .await
            }
        });
        let call1 = poll1.await.unwrap().expect("first call");
        let call2 = poll2.await.unwrap().expect("second call");
        let busy = registry.list();
        assert_eq!(busy[0].busy, 2);
        assert_eq!(busy[0].available_slots, 0);
        // While both slots are busy, routing says so instead of claiming the worker is offline.
        match registry.route("/srv/parallel/src", "read") {
            Route::Unavailable { message } => assert!(message.contains("busy"), "{message}"),
            other => panic!("expected busy unavailable, got {other:?}"),
        }
        for call in [&call1, &call2] {
            registry
                .complete(ResultRequest {
                    worker_id: "pc-par".into(),
                    call_id: call.id.clone(),
                    ok: true,
                    output: Some("ok".into()),
                    error: None,
                    metadata: None,
                })
                .unwrap();
        }
        assert!(first.await.unwrap().is_ok());
        assert!(second.await.unwrap().is_ok());
        let done = registry.list();
        assert_eq!(done[0].busy, 0);
        assert_eq!(done[0].calls, 2);
        assert_eq!(done[0].failures, 0);
        assert!(!done[0].online);
    }

    #[test]
    fn normalizes_and_matches_windows_and_unix_paths() {
        assert_eq!(normalize_remote_path("/a/b/"), "/a/b");
        assert_eq!(normalize_remote_path("/a/./b/../c"), "/a/c");
        assert_eq!(
            normalize_remote_path(r"C:\Users\PC\proj\\"),
            "C:/Users/PC/proj"
        );
        assert_eq!(normalize_remote_path("relative/dir/"), "relative/dir");
        assert_eq!(normalize_remote_path("/"), "/");
        assert!(is_path_prefix("C:/Users/PC/proj", "c:/users/pc/proj/src"));
        assert!(!is_path_prefix("C:/Users/PC/proj", "C:/Users/PC/proj2"));
        assert!(is_path_prefix("/", "/anything"));
    }
}
