//! Background jobs: durable `jobs` rows for subagent children plus outcome watchers.
//!
//! A subagent job rows tracks one running period of a child session. The row shape is a superset of
//! `Job.Subagent` (wire fields used by the TUI) and the internal recovery/notification fields needed
//! to deliver the `<background-result>` report exactly once.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};

use crate::error::{ApiError, ApiResult};
use crate::events::EventBus;
use crate::session::SessionService;
use crate::store::{JobQuery, Store};
use crate::util::{new_id, now_ms};

/// Safety-net pass for watchers when a completion notification was lost (lagged receiver, restart race).
const WATCH_FALLBACK: Duration = Duration::from_secs(1);
const NO_TEXT: &str = "Subagent completed without a text response.";
const CANCELLED_TEXT: &str = "Subagent cancelled";
/// Finished job rows retained for callers that inspect a settled job; older ones are pruned on settlement.
pub const MAX_SETTLED_JOBS: usize = 512;

#[derive(Clone)]
pub struct JobService {
    db: Store,
    events: EventBus,
    inner: Arc<Mutex<Inner>>,
    next_generation: Arc<AtomicU64>,
    wake: Arc<tokio::sync::Notify>,
}

struct Inner {
    /// notification ID -> watcher generation, so duplicate registration is ignored.
    watchers: HashMap<String, u64>,
    /// notification ID -> child session ID and the reverse index.
    children: HashMap<String, String>,
    by_child: HashMap<String, Vec<String>>,
    /// Children queued for an immediate reconciliation pass.
    pending: VecDeque<String>,
    /// One dispatcher task per service; it waits on lifecycle notifications instead of polling per job.
    running: bool,
    finalized: HashSet<String>,
}

#[derive(Debug, Clone, Default)]
pub struct JobFilter {
    pub session_id: Option<String>,
    pub kind: Option<String>,
    pub status: Option<String>,
    pub descendants: bool,
}

#[derive(Debug, Clone, Default)]
pub struct StartSubagentInput {
    pub parent_id: String,
    pub child_id: String,
    pub agent: String,
    pub description: String,
    pub quiet: bool,
    /// Only assistant messages after this sequence belong to this job period.
    pub after_seq: Option<i64>,
    /// Start the child runner once the job is persisted (new children admitted with `resume=false`).
    pub start_run: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

impl JobService {
    pub fn new(db: Store, events: EventBus) -> Self {
        Self {
            db,
            events,
            inner: Arc::new(Mutex::new(Inner {
                watchers: HashMap::new(),
                children: HashMap::new(),
                by_child: HashMap::new(),
                pending: VecDeque::new(),
                running: false,
                finalized: HashSet::new(),
            })),
            next_generation: Arc::new(AtomicU64::new(1)),
            wake: Arc::new(tokio::sync::Notify::new()),
        }
    }

    pub fn db(&self) -> &Store {
        &self.db
    }

    /// List persisted jobs, optionally filtered by owning session, kind, status, or session tree.
    /// Filtering happens in SQL (no full-table decode) and never walks loaded session families.
    pub fn list_jobs(&self, filter: JobFilter) -> Vec<Value> {
        let query = JobQuery {
            session_id: filter.session_id,
            kind: filter.kind,
            status: filter.status,
            descendants: filter.descendants,
        };
        self.db.list_jobs_filtered(&query).unwrap_or_default()
    }

    /// Running jobs still owned by `session_id` (used to tell a model that other background work is outstanding
    /// and by the basic join/hold path).
    pub fn outstanding(&self, session_id: &str) -> Vec<Value> {
        self.list_jobs(JobFilter {
            session_id: Some(session_id.to_string()),
            status: Some("running".to_string()),
            ..Default::default()
        })
    }

    /// Find a job by its id (child session ID) or notification ID. Prefers a running row when
    /// several periods exist for the same child.
    pub fn get_job(&self, id: &str) -> Option<Value> {
        self.db.get_job_by_id_or_notification(id).ok().flatten()
    }

    pub fn running_job_for_child(&self, child_id: &str) -> Option<Value> {
        self.db.running_job_for_child(child_id).ok().flatten()
    }

    /// Persist and start a subagent job. When a running row already exists for the child, reuse it
    /// (and make sure a watcher is attached) instead of creating a duplicate period.
    pub fn start_subagent(
        &self,
        sessions: &SessionService,
        input: StartSubagentInput,
    ) -> ApiResult<Value> {
        let existing = self.running_job_for_child(&input.child_id);
        let job = match existing {
            Some(existing) => existing,
            None => {
                let after_seq = input
                    .after_seq
                    .unwrap_or_else(|| self.db.last_message_seq(&input.child_id).unwrap_or(0));
                let now = now_ms();
                let notification_id = new_id("msg");
                let job = json!({
                    "id": input.child_id,
                    "sessionID": input.parent_id,
                    "childSessionID": input.child_id,
                    "kind": "subagent",
                    "title": input.description,
                    "description": input.description,
                    "agent": input.agent,
                    "status": "running",
                    "time": {
                        "created": now,
                        "updated": now,
                        "started": now,
                    },
                    "recovery": {
                        "kind": "subagent",
                        "parentSessionID": input.parent_id,
                        "childSessionID": input.child_id,
                        "agent": input.agent,
                        "description": input.description,
                        "afterSeq": after_seq,
                    },
                    "notificationID": notification_id,
                    "quiet": input.quiet,
                });
                self.db.put_job(&job)?;
                self.emit_updated(&job);
                job
            }
        };
        if input.start_run && str_field(&job, "status") == Some("running") {
            crate::runner::start(sessions.clone(), input.child_id.clone());
        }
        let notification_id = str_field(&job, "notificationID")
            .unwrap_or_default()
            .to_string();
        self.spawn_watcher(sessions.clone(), notification_id);
        Ok(job)
    }

    /// Cancel a running job: mark it cancelled, stop its child tree, and deliver a cancellation
    /// report to the parent unless `quiet`.
    pub async fn cancel_job(
        &self,
        sessions: &SessionService,
        id: &str,
        quiet: bool,
    ) -> ApiResult<Value> {
        let Some(job) = self.get_job(id) else {
            return Err(
                ApiError::not_found("NotFoundError", format!("Job not found: {id}")).with("id", id),
            );
        };
        if str_field(&job, "status") != Some("running") {
            return Ok(job);
        }
        let notification_id = str_field(&job, "notificationID")
            .unwrap_or_default()
            .to_string();
        if !self.claim_finalized(&notification_id) {
            return Ok(self
                .db
                .get_job(&notification_id)
                .ok()
                .flatten()
                .unwrap_or(job));
        }

        let mut updated = job.clone();
        let now = now_ms();
        if let Some(obj) = updated.as_object_mut() {
            obj.insert("status".into(), json!("cancelled"));
            obj.insert("quiet".into(), json!(quiet));
            if let Some(time) = obj.get_mut("time").and_then(Value::as_object_mut) {
                time.insert("updated".into(), json!(now));
                time.insert("completed".into(), json!(now));
            }
        }
        let _ = self.db.put_job(&updated);
        let _ = self.db.prune_settled_jobs(MAX_SETTLED_JOBS);
        self.emit_updated(&updated);
        self.forget_watcher(&notification_id);

        let child_id = str_field(&updated, "childSessionID")
            .or_else(|| str_field(&updated, "id"))
            .unwrap_or_default()
            .to_string();
        // A subagent job's child is one session. Cancelling the job stops that session only; the TUI (or an API
        // caller that wants a whole branch stopped) walks the cascade explicitly, so concurrent `job.cancel`
        // and `session.interrupt` requests cannot race over descendants or their job rows.
        if sessions.get(&child_id).is_ok() {
            let _ = sessions.stop_session(&child_id, "user").await;
        }

        if !quiet {
            self.deliver_report(sessions, &updated, "cancelled", CANCELLED_TEXT);
        }
        Ok(updated)
    }

    /// Reconcile persisted job rows after a restart. Never resumes dormant subagents: invalid rows
    /// are deleted and running rows are settled from the child's already-settled state.
    pub fn recover_on_startup(&self, sessions: &SessionService) -> usize {
        let Ok(jobs) = self.db.list_jobs() else {
            return 0;
        };
        let mut changed = 0usize;
        for job in jobs {
            let notification_id = str_field(&job, "notificationID")
                .or_else(|| str_field(&job, "id"))
                .unwrap_or_default()
                .to_string();
            if notification_id.is_empty() {
                continue;
            }
            let child_id = job
                .get("childSessionID")
                .and_then(Value::as_str)
                .or_else(|| job.get("id").and_then(Value::as_str))
                .unwrap_or_default()
                .to_string();
            let parent_id = job
                .get("sessionID")
                .and_then(Value::as_str)
                .or_else(|| {
                    job.pointer("/recovery/parentSessionID")
                        .and_then(Value::as_str)
                })
                .unwrap_or_default()
                .to_string();
            let child = self.db.get_session(&child_id).ok().flatten();
            let parent = self.db.get_session(&parent_id).ok().flatten();
            let parent_mismatch = child
                .as_ref()
                .and_then(|child| child.get("parentID").and_then(Value::as_str))
                != Some(parent_id.as_str());
            if child.is_none() || parent.is_none() || parent_mismatch {
                let _ = self.db.delete_job(&notification_id);
                changed += 1;
                continue;
            }
            if str_field(&job, "status") == Some("running") {
                // A resumed execution re-attaches its job watcher instead of settling the row as cancelled.
                if sessions.is_active(&child_id)
                    || self.db.get_claim(&child_id).ok().flatten().is_some()
                {
                    self.spawn_watcher(sessions.clone(), notification_id.clone());
                    changed += 1;
                    continue;
                }
                let quiet = job.get("quiet").and_then(Value::as_bool).unwrap_or(false);
                let child_session = sessions.get(&child_id).ok();
                let (status, body) =
                    classify_outcome(&self.db, &child_id, child_session.as_ref(), after_seq(&job));
                if self.claim_finalized(&notification_id) {
                    let settled = self.persist_settled(&job, status, quiet);
                    if !quiet {
                        self.deliver_report(sessions, &settled, status, &body);
                    }
                    changed += 1;
                }
            }
        }
        changed
    }

    fn claim_finalized(&self, notification_id: &str) -> bool {
        if notification_id.is_empty() {
            return true;
        }
        lock(&self.inner)
            .finalized
            .insert(notification_id.to_string())
    }

    fn is_finalized(&self, notification_id: &str) -> bool {
        lock(&self.inner).finalized.contains(notification_id)
    }

    fn emit_updated(&self, job: &Value) {
        self.events
            .emit("experimental.job.updated", json!({ "info": job.clone() }));
    }

    fn persist_settled(&self, job: &Value, status: &str, quiet: bool) -> Value {
        let mut settled = job.clone();
        let now = now_ms();
        if let Some(obj) = settled.as_object_mut() {
            obj.insert("status".into(), json!(status));
            obj.insert("quiet".into(), json!(quiet));
            if let Some(time) = obj.get_mut("time").and_then(Value::as_object_mut) {
                time.insert("updated".into(), json!(now));
                time.insert("completed".into(), json!(now));
            }
        }
        let _ = self.db.put_job(&settled);
        let _ = self.db.prune_settled_jobs(MAX_SETTLED_JOBS);
        self.emit_updated(&settled);
        settled
    }

    fn spawn_watcher(&self, sessions: SessionService, notification_id: String) {
        if notification_id.is_empty() {
            return;
        }
        let Some(child_id) = self
            .db
            .get_job(&notification_id)
            .ok()
            .flatten()
            .and_then(|job| {
                str_field(&job, "childSessionID")
                    .or_else(|| str_field(&job, "id"))
                    .map(str::to_string)
            })
        else {
            return;
        };
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let start = {
            let mut inner = lock(&self.inner);
            if inner.watchers.contains_key(&notification_id) {
                return;
            }
            inner.watchers.insert(notification_id.clone(), generation);
            inner.children.insert(notification_id.clone(), child_id.clone());
            inner.by_child.entry(child_id.clone()).or_default().push(notification_id);
            inner.pending.push_back(child_id);
            if inner.running {
                false
            } else {
                inner.running = true;
                true
            }
        };
        self.wake.notify_one();
        if !start {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            lock(&self.inner).running = false;
            return;
        };
        let jobs = self.clone();
        handle.spawn(async move {
            jobs.dispatch(sessions).await;
        });
    }

    /// One dispatcher for all jobs: rows are reconciled when a child execution ends, when a watcher is
    /// registered, and on a slow safety-net tick. No task sleeps per subagent and no per-job SQL polling.
    async fn dispatch(&self, sessions: SessionService) {
        let mut finished = sessions.subscribe_finished();
        let mut tick = tokio::time::interval(WATCH_FALLBACK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = self.wake.notified() => {
                    loop {
                        let child = { lock(&self.inner).pending.pop_front() };
                        let Some(child) = child else { break };
                        self.reconcile_child(&sessions, &child);
                    }
                }
                event = finished.recv() => match event {
                    Ok(child) => self.reconcile_child(&sessions, &child),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        self.reconcile_all(&sessions);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
                _ = tick.tick() => self.reconcile_all(&sessions),
            }
        }
    }

    fn reconcile_child(&self, sessions: &SessionService, child_id: &str) {
        let notification_ids: Vec<String> = {
            let inner = lock(&self.inner);
            inner.by_child.get(child_id).cloned().unwrap_or_default()
        };
        for notification_id in notification_ids {
            if self.watch_once(sessions, &notification_id) {
                self.forget_watcher(&notification_id);
            }
        }
    }

    fn reconcile_all(&self, sessions: &SessionService) {
        let children: Vec<String> = {
            let inner = lock(&self.inner);
            inner.by_child.keys().cloned().collect()
        };
        for child in children {
            self.reconcile_child(sessions, &child);
        }
    }

    /// Checks one job once; true when it settled, vanished, or no longer needs a watcher.
    fn watch_once(&self, sessions: &SessionService, notification_id: &str) -> bool {
        let Some(job) = self.db.get_job(notification_id).ok().flatten() else {
            return true;
        };
        if str_field(&job, "status") != Some("running") {
            return true;
        }
        let child_id = str_field(&job, "childSessionID")
            .or_else(|| str_field(&job, "id"))
            .unwrap_or_default()
            .to_string();
        if !sessions.session_exists(&child_id) {
            let _ = self.db.delete_job(notification_id);
            return true;
        }
        if sessions.is_active(&child_id) || self.db.get_claim(&child_id).ok().flatten().is_some() {
            return false;
        }
        // Re-read so a cancel that landed while the child was winding down wins.
        let Some(job) = self.db.get_job(notification_id).ok().flatten() else {
            return true;
        };
        if str_field(&job, "status") != Some("running") {
            return true;
        }
        if !self.claim_finalized(notification_id) {
            return true;
        }
        let child = sessions.get(&child_id).ok();
        let (status, body) = classify_outcome(&self.db, &child_id, child.as_ref(), after_seq(&job));
        let quiet = job.get("quiet").and_then(Value::as_bool).unwrap_or(false);
        let settled = self.persist_settled(&job, status, quiet);
        if !quiet {
            self.deliver_report(sessions, &settled, status, &body);
        }
        true
    }

    fn forget_watcher(&self, notification_id: &str) {
        let mut inner = lock(&self.inner);
        inner.watchers.remove(notification_id);
        if let Some(child) = inner.children.remove(notification_id) {
            if let Some(list) = inner.by_child.get_mut(&child) {
                list.retain(|id| id != notification_id);
                if list.is_empty() {
                    inner.by_child.remove(&child);
                }
            }
        }
    }

    fn deliver_report(&self, sessions: &SessionService, job: &Value, state: &str, body: &str) {
        let notification_id = str_field(job, "notificationID").unwrap_or_default();
        let child_id = str_field(job, "childSessionID").unwrap_or_default();
        let parent_id = job
            .pointer("/recovery/parentSessionID")
            .and_then(Value::as_str)
            .or_else(|| str_field(job, "sessionID"))
            .unwrap_or_default();
        let description = job
            .pointer("/recovery/description")
            .and_then(Value::as_str)
            .or_else(|| str_field(job, "description"))
            .unwrap_or("Subagent");
        let agent = job
            .pointer("/recovery/agent")
            .and_then(Value::as_str)
            .or_else(|| str_field(job, "agent"))
            .unwrap_or("subagent");
        let Ok(parent) = sessions.get(parent_id) else {
            return;
        };
        // Never wake an archived parent with a background notice.
        if parent.pointer("/time/archived").is_some_and(|value| !value.is_null()) {
            return;
        }
        // Stable notification ID: if it already became a parent message or inbox item, delivery
        // already happened (or is pending) and must not be duplicated.
        if !notification_id.is_empty()
            && (self
                .db
                .get_message(parent_id, notification_id)
                .ok()
                .flatten()
                .is_some()
                || self
                    .db
                    .list_inbox(parent_id)
                    .ok()
                    .unwrap_or_default()
                    .iter()
                    .any(|item| str_field(item, "id") == Some(notification_id)))
        {
            return;
        }
        let outstanding = self
            .outstanding(parent_id)
            .into_iter()
            .filter(|job| str_field(job, "notificationID") != Some(notification_id))
            .count();
        let trailing = if outstanding > 0 {
            let plural = if outstanding == 1 { "" } else { "s" };
            format!("\nBackground work still running: {outstanding} job{plural}.")
        } else {
            String::new()
        };
        let body = bounded_report_body(body, child_id);
        let text = format!(
            "<background-result kind=\"subagent\" sessionID=\"{child_id}\" state=\"{state}\" description=\"{description}\">\n{body}{trailing}\n</background-result>"
        );
        let metadata = json!({
            "source": "subagent",
            "childID": child_id,
            "agent": agent,
            "state": state,
            "outstanding": outstanding,
        });
        let id = (!notification_id.is_empty()).then(|| notification_id.to_string());
        let _ = sessions.synthetic_with_id(
            parent_id,
            id,
            text,
            Some(description.to_string()),
            Some(metadata),
            Some("steer".to_string()),
            Some(true),
        );
    }
}

/// Cap how much of a child report is injected into the parent's context; the full transcript remains in the child
/// session so runaway or looping children cannot flood the parent.
const MAX_REPORT_BYTES: usize = 16 * 1024;

fn bounded_report_body(body: &str, child_id: &str) -> String {
    if body.len() <= MAX_REPORT_BYTES {
        return body.to_owned();
    }
    let mut end = MAX_REPORT_BYTES;
    while end > 0 && !body.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n… [report truncated: {} bytes total; full output is in child session {child_id}]",
        &body[..end],
        body.len()
    )
}

fn after_seq(job: &Value) -> i64 {
    job.pointer("/recovery/afterSeq")
        .and_then(Value::as_f64)
        .map(|value| value as i64)
        .unwrap_or(0)
}

pub(crate) fn classify_outcome(
    db: &Store,
    child_id: &str,
    child: Option<&Value>,
    after_seq: i64,
) -> (&'static str, String) {
    let last = db
        .last_assistant_message_after(child_id, after_seq)
        .ok()
        .flatten();
    let outcome = child
        .and_then(|session| session.get("outcome"))
        .and_then(Value::as_str)
        .unwrap_or("succeeded");
    match outcome {
        "failed" | "error" => {
            let error = last
                .as_ref()
                .and_then(|message| {
                    message
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .or_else(|| message.get("error").and_then(Value::as_str))
                        .or_else(|| {
                            message
                                .pointer("/content")
                                .and_then(Value::as_array)
                                .and_then(|items| {
                                    items.iter().find_map(|item| {
                                        item.pointer("/state/error/message").and_then(Value::as_str)
                                    })
                                })
                        })
                })
                .map(str::to_string);
            let body = error
                .or_else(|| last.as_ref().and_then(assistant_text))
                .unwrap_or_else(|| "Subagent failed".to_string());
            ("error", body)
        }
        "interrupted" | "cancelled" => ("cancelled", CANCELLED_TEXT.to_string()),
        _ => {
            let body = last
                .as_ref()
                .and_then(assistant_text)
                .unwrap_or_else(|| NO_TEXT.to_string());
            ("completed", body)
        }
    }
}

fn assistant_text(message: &Value) -> Option<String> {
    let items = message.get("content").and_then(Value::as_array)?;
    let texts: Vec<&str> = items
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|item| item.get("text").and_then(Value::as_str))
        .filter(|text| !text.is_empty())
        .collect();
    if texts.is_empty() {
        return None;
    }
    Some(texts.join("\n\n"))
}

/// Mark running jobs whose owner or child is in `session_ids` as cancelled without a notice.
/// Called by `SessionService::stop_tree` so tracking stops before children are interrupted.
pub(crate) fn cancel_jobs_for_sessions(
    db: &Store,
    events: &EventBus,
    session_ids: &HashSet<String>,
    quiet: bool,
) -> Vec<Value> {
    let Ok(jobs) = db.list_jobs() else {
        return Vec::new();
    };
    let now = now_ms();
    let mut updated_jobs = Vec::new();
    for job in jobs {
        if str_field(&job, "status") != Some("running") {
            continue;
        }
        let owner = str_field(&job, "sessionID").unwrap_or_default();
        let child = str_field(&job, "childSessionID").unwrap_or_default();
        if !session_ids.contains(owner) && !session_ids.contains(child) {
            continue;
        }
        let mut updated = job.clone();
        if let Some(obj) = updated.as_object_mut() {
            obj.insert("status".into(), json!("cancelled"));
            if quiet {
                obj.insert("quiet".into(), json!(true));
            }
            if let Some(time) = obj.get_mut("time").and_then(Value::as_object_mut) {
                time.insert("updated".into(), json!(now));
                time.insert("completed".into(), json!(now));
            }
        }
        let _ = db.put_job(&updated);
        events.emit(
            "experimental.job.updated",
            json!({ "info": updated.clone() }),
        );
        updated_jobs.push(updated);
    }
    if !updated_jobs.is_empty() {
        let _ = db.prune_settled_jobs(MAX_SETTLED_JOBS);
    }
    updated_jobs
}

/// Remove jobs owned by or running a removed session and publish their cancellation.
pub(crate) fn delete_jobs_for_session(db: &Store, events: &EventBus, session_id: &str) {
    let Ok(jobs) = db.list_jobs() else {
        return;
    };
    let now = now_ms();
    for job in jobs {
        let owner = str_field(&job, "sessionID").unwrap_or_default();
        let child = str_field(&job, "childSessionID").unwrap_or_default();
        if owner != session_id && child != session_id {
            continue;
        }
        let Some(notification_id) = str_field(&job, "notificationID") else {
            continue;
        };
        let mut updated = job.clone();
        if str_field(&job, "status") == Some("running") {
            if let Some(obj) = updated.as_object_mut() {
                obj.insert("status".into(), json!("cancelled"));
                obj.insert("quiet".into(), json!(true));
                if let Some(time) = obj.get_mut("time").and_then(Value::as_object_mut) {
                    time.insert("updated".into(), json!(now));
                    time.insert("completed".into(), json!(now));
                }
            }
            events.emit("experimental.job.updated", json!({ "info": updated }));
        }
        let _ = db.delete_job(notification_id);
    }
}

impl JobService {
    pub fn is_finalized_for_test(&self, notification_id: &str) -> bool {
        self.is_finalized(notification_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigService;
    use crate::permission::PermissionService;
    use crate::providers::Providers;
    use crate::session::CreateSessionInput;
    use crate::tools::ToolRegistry;

    struct TestEnv {
        sessions: SessionService,
        jobs: JobService,
        store: Store,
        _dir: tempfile::TempDir,
    }

    fn env() -> TestEnv {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_memory().unwrap();
        let config = ConfigService::load(dir.path()).unwrap();
        let events = EventBus::new();
        let providers = Providers::new(config.clone());
        let tools = ToolRegistry::with_builtins();
        let permissions = PermissionService::new(config.clone(), events.clone());
        let sessions = SessionService::new(
            store.clone(),
            config,
            events.clone(),
            providers,
            tools,
            permissions,
        );
        let jobs = JobService::new(store.clone(), events);
        TestEnv {
            sessions,
            jobs,
            store,
            _dir: dir,
        }
    }

    async fn create(env: &TestEnv, id: &str, parent: Option<&str>) -> Value {
        env.sessions
            .create(CreateSessionInput {
                id: Some(id.to_string()),
                parent_id: parent.map(str::to_string),
                title: Some(format!("Session {id}")),
                agent: Some("build".to_string()),
                ..Default::default()
            })
            .await
            .unwrap()
    }

    fn running_job(parent: &str, child: &str, notif: &str, quiet: bool) -> Value {
        let now = now_ms();
        json!({
            "id": child,
            "sessionID": parent,
            "childSessionID": child,
            "kind": "subagent",
            "title": "Do work",
            "description": "Do work",
            "agent": "general",
            "status": "running",
            "time": { "created": now, "updated": now, "started": now },
            "recovery": {
                "kind": "subagent",
                "parentSessionID": parent,
                "childSessionID": child,
                "agent": "general",
                "description": "Do work",
                "afterSeq": 0
            },
            "notificationID": notif,
            "quiet": quiet
        })
    }

    fn parent_synthetics(store: &Store, parent: &str) -> Vec<Value> {
        store
            .list_messages(parent)
            .unwrap()
            .into_iter()
            .filter(|message| str_field(message, "type") == Some("synthetic"))
            .collect()
    }

    #[tokio::test]
    async fn start_persists_and_lists_jobs_with_filters() {
        let env = env();
        create(&env, "ses_parent", None).await;
        create(&env, "ses_child", Some("ses_parent")).await;

        let job = env
            .jobs
            .start_subagent(
                &env.sessions,
                StartSubagentInput {
                    parent_id: "ses_parent".to_string(),
                    child_id: "ses_child".to_string(),
                    agent: "general".to_string(),
                    description: "Investigate".to_string(),
                    quiet: false,
                    after_seq: Some(0),
                    start_run: false,
                },
            )
            .unwrap();
        assert_eq!(job["id"], json!("ses_child"));
        assert_eq!(job["sessionID"], json!("ses_parent"));
        assert_eq!(job["childSessionID"], json!("ses_child"));
        assert_eq!(job["kind"], json!("subagent"));
        assert_eq!(job["status"], json!("running"));
        assert_eq!(job["description"], json!("Investigate"));
        assert_eq!(job["recovery"]["parentSessionID"], json!("ses_parent"));
        assert!(job["time"]["started"].as_f64().is_some());
        assert!(job["time"]["created"].as_f64().is_some());
        let notif = job["notificationID"].as_str().unwrap();

        // Starting again for the same running child reuses the row.
        let again = env
            .jobs
            .start_subagent(
                &env.sessions,
                StartSubagentInput {
                    parent_id: "ses_parent".to_string(),
                    child_id: "ses_child".to_string(),
                    agent: "general".to_string(),
                    description: "Investigate".to_string(),
                    quiet: false,
                    after_seq: Some(0),
                    start_run: false,
                },
            )
            .unwrap();
        assert_eq!(again["notificationID"], json!(notif));
        assert_eq!(env.store.list_jobs().unwrap().len(), 1);

        let listed = env.jobs.list_jobs(JobFilter {
            session_id: Some("ses_parent".to_string()),
            status: Some("running".to_string()),
            kind: Some("subagent".to_string()),
            descendants: false,
        });
        assert_eq!(listed.len(), 1);
        assert!(
            env.jobs
                .list_jobs(JobFilter {
                    session_id: Some("ses_parent".to_string()),
                    status: Some("completed".to_string()),
                    ..Default::default()
                })
                .is_empty()
        );
        assert!(
            env.jobs
                .list_jobs(JobFilter {
                    session_id: Some("ses_other".to_string()),
                    ..Default::default()
                })
                .is_empty()
        );
        assert_eq!(
            env.jobs.get_job("ses_child").unwrap()["notificationID"],
            json!(notif)
        );
        assert_eq!(
            env.jobs.get_job(notif).unwrap()["notificationID"],
            json!(notif)
        );
    }

    #[tokio::test]
    async fn cancel_marks_job_and_delivers_report_unless_quiet() {
        let env = env();
        create(&env, "ses_parent", None).await;
        create(&env, "ses_child", Some("ses_parent")).await;
        let job = running_job("ses_parent", "ses_child", "msg_notify_cancel", false);
        env.store.put_job(&job).unwrap();

        let cancelled = env
            .jobs
            .cancel_job(&env.sessions, "ses_child", false)
            .await
            .unwrap();
        assert_eq!(cancelled["status"], json!("cancelled"));
        assert_eq!(
            env.store.get_job("msg_notify_cancel").unwrap().unwrap()["status"],
            json!("cancelled")
        );
        let messages = parent_synthetics(&env.store, "ses_parent");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["id"], json!("msg_notify_cancel"));
        assert!(messages[0]["text"].as_str().unwrap().contains(
            "<background-result kind=\"subagent\" sessionID=\"ses_child\" state=\"cancelled\""
        ));
        assert_eq!(messages[0]["metadata"]["source"], json!("subagent"));
        assert_eq!(messages[0]["metadata"]["state"], json!("cancelled"));
        // Cancelling again is a no-op and does not duplicate the notice.
        env.jobs
            .cancel_job(&env.sessions, "ses_child", false)
            .await
            .unwrap();
        assert_eq!(parent_synthetics(&env.store, "ses_parent").len(), 1);

        // Quiet cancellation sends no notice.
        create(&env, "ses_parent2", None).await;
        create(&env, "ses_child2", Some("ses_parent2")).await;
        let quiet_job = running_job("ses_parent2", "ses_child2", "msg_notify_quiet", false);
        env.store.put_job(&quiet_job).unwrap();
        let cancelled = env
            .jobs
            .cancel_job(&env.sessions, "ses_child2", true)
            .await
            .unwrap();
        assert_eq!(cancelled["status"], json!("cancelled"));
        assert!(parent_synthetics(&env.store, "ses_parent2").is_empty());

        let missing = env
            .jobs
            .cancel_job(&env.sessions, "ses_missing", false)
            .await;
        assert!(missing.is_err());
        assert_eq!(
            missing.unwrap_err().status,
            axum::http::StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn cancel_stops_only_the_job_child_and_reports_outstanding_work() {
        let env = env();
        create(&env, "ses_parent", None).await;
        create(&env, "ses_child", Some("ses_parent")).await;
        create(&env, "ses_grand", Some("ses_child")).await;
        for id in ["ses_child", "ses_grand"] {
            let mut session = env.store.get_session(id).unwrap().unwrap();
            if let Some(obj) = session.as_object_mut() {
                obj.remove("outcome");
            }
            session["time"]["busy"] = json!(5.0);
            env.store.upsert_session(&session).unwrap();
            env.store.put_claim(id, "dead", 1, 5.0, 1).unwrap();
        }
        let job = running_job("ses_parent", "ses_child", "msg_cancel_single", true);
        env.store.put_job(&job).unwrap();
        env.jobs
            .cancel_job(&env.sessions, "ses_child", true)
            .await
            .unwrap();
        assert_eq!(
            env.store.get_session("ses_child").unwrap().unwrap()["outcome"],
            json!("interrupted")
        );
        assert!(env.store.get_claim("ses_grand").unwrap().is_some());
        let grand = env.store.get_session("ses_grand").unwrap().unwrap();
        assert!(grand.get("outcome").is_none_or(Value::is_null));

        // A settled report mentions other background work still running under the parent.
        let child = create(&env, "ses_done", Some("ses_parent")).await;
        env.store
            .insert_message(
                "ses_done",
                &json!({
                    "id": "msg_done",
                    "type": "assistant",
                    "content": [{ "type": "text", "text": "Finished." }],
                    "time": { "created": now_ms() }
                }),
            )
            .unwrap();
        let mut child = child;
        child["outcome"] = json!("succeeded");
        env.store.upsert_session(&child).unwrap();
        env.store
            .put_job(&running_job(
                "ses_parent",
                "ses_other_running",
                "msg_other_running",
                false,
            ))
            .unwrap();
        let started = env
            .jobs
            .start_subagent(
                &env.sessions,
                StartSubagentInput {
                    parent_id: "ses_parent".to_string(),
                    child_id: "ses_done".to_string(),
                    agent: "general".to_string(),
                    description: "Done".to_string(),
                    quiet: false,
                    after_seq: Some(0),
                    start_run: false,
                },
            )
            .unwrap();
        let notif = started["notificationID"].as_str().unwrap().to_string();
        let mut report = None;
        for _ in 0..200 {
            let messages = parent_synthetics(&env.store, "ses_parent");
            if let Some(message) = messages.into_iter().find(|message| message["id"] == json!(notif)) {
                report = Some(message);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let report = report.expect("settled report");
        let text = report["text"].as_str().unwrap();
        assert!(text.contains("Background work still running: 1 job."), "{text}");
        assert_eq!(report["metadata"]["outstanding"], json!(1));
    }

    #[test]
    fn settled_job_pruning_is_bounded_and_keeps_running_rows() {
        let env = env();
        for index in 0..600 {
            let mut job = running_job("ses_parent", &format!("ses_c{index}"), &format!("msg_p{index}"), true);
            job["status"] = json!("completed");
            env.store.put_job(&job).unwrap();
        }
        env.store
            .put_job(&running_job("ses_parent", "ses_live", "msg_live", false))
            .unwrap();
        let removed = env.store.prune_settled_jobs(MAX_SETTLED_JOBS).unwrap();
        assert_eq!(removed, 600 - MAX_SETTLED_JOBS);
        let jobs = env.store.list_jobs().unwrap();
        assert_eq!(jobs.iter().filter(|job| job["status"] == json!("completed")).count(), MAX_SETTLED_JOBS);
        assert_eq!(jobs.iter().filter(|job| job["status"] == json!("running")).count(), 1);
        assert!(env.store.get_job("msg_live").unwrap().is_some());
    }

    #[tokio::test]
    async fn watcher_settles_completed_job_and_reports_last_text() {
        let env = env();
        create(&env, "ses_parent", None).await;
        let mut child = create(&env, "ses_child", Some("ses_parent")).await;
        env.store
            .insert_message(
                "ses_child",
                &json!({
                    "id": "msg_assistant_1",
                    "type": "assistant",
                    "content": [{ "type": "text", "text": "Found the answer." }],
                    "time": { "created": now_ms() }
                }),
            )
            .unwrap();
        child["outcome"] = json!("succeeded");
        env.store.upsert_session(&child).unwrap();

        let job = env
            .jobs
            .start_subagent(
                &env.sessions,
                StartSubagentInput {
                    parent_id: "ses_parent".to_string(),
                    child_id: "ses_child".to_string(),
                    agent: "general".to_string(),
                    description: "Find answer".to_string(),
                    quiet: false,
                    after_seq: Some(0),
                    start_run: false,
                },
            )
            .unwrap();
        let notif = job["notificationID"].as_str().unwrap().to_string();
        let mut settled = None;
        for _ in 0..100 {
            if let Some(job) = env.store.get_job(&notif).unwrap() {
                if str_field(&job, "status") != Some("running") {
                    settled = Some(job);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let settled = settled.expect("job should settle");
        assert_eq!(settled["status"], json!("completed"));
        let messages = parent_synthetics(&env.store, "ses_parent");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["id"], json!(notif));
        let text = messages[0]["text"].as_str().unwrap();
        assert!(text.contains("state=\"completed\""));
        assert!(text.contains("Found the answer."));
        assert_eq!(messages[0]["metadata"]["source"], json!("subagent"));
        assert_eq!(messages[0]["metadata"]["childID"], json!("ses_child"));
        assert_eq!(messages[0]["metadata"]["state"], json!("completed"));
    }

    #[tokio::test]
    async fn dispatcher_settles_five_hundred_idle_jobs_without_per_job_polling() {
        let env = env();
        create(&env, "ses_parent", None).await;
        for index in 0..500 {
            let child_id = format!("ses_child_{index}");
            let mut child = create(&env, &child_id, Some("ses_parent")).await;
            child["outcome"] = json!("succeeded");
            env.store.upsert_session(&child).unwrap();
            env.jobs
                .start_subagent(
                    &env.sessions,
                    StartSubagentInput {
                        parent_id: "ses_parent".to_string(),
                        child_id,
                        agent: "general".to_string(),
                        description: "bulk".to_string(),
                        quiet: true,
                        after_seq: Some(0),
                        start_run: false,
                    },
                )
                .unwrap();
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let completed = env
                .store
                .list_jobs()
                .unwrap()
                .iter()
                .filter(|job| str_field(job, "status") == Some("completed"))
                .count();
            if completed == 500 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "only {completed} of 500 jobs settled"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let watchers = lock(&env.jobs.inner).watchers.len();
        assert_eq!(watchers, 0, "settled jobs leave no watcher behind");
    }

    #[tokio::test]
    async fn recovery_deletes_invalid_rows_and_settles_running_rows() {
        let env = env();
        create(&env, "ses_parent", None).await;
        create(&env, "ses_other", None).await;
        create(&env, "ses_ok", Some("ses_parent")).await;
        create(&env, "ses_mismatch", Some("ses_other")).await;

        env.store
            .put_job(&running_job(
                "ses_parent",
                "ses_missing",
                "msg_missing",
                false,
            ))
            .unwrap();
        env.store
            .put_job(&running_job(
                "ses_parent",
                "ses_mismatch",
                "msg_mismatch",
                false,
            ))
            .unwrap();
        let quiet_job = running_job("ses_parent", "ses_ok", "msg_ok_quiet", true);
        env.store.put_job(&quiet_job).unwrap();
        let loud_job = running_job("ses_parent", "ses_ok", "msg_ok_loud", false);
        env.store.put_job(&loud_job).unwrap();
        // Child was interrupted by startup recovery before jobs reconcile.
        let mut child = env.store.get_session("ses_ok").unwrap().unwrap();
        child["outcome"] = json!("interrupted");
        env.store.upsert_session(&child).unwrap();

        let changed = env.jobs.recover_on_startup(&env.sessions);
        assert_eq!(changed, 4);
        assert!(env.store.get_job("msg_missing").unwrap().is_none());
        assert!(env.store.get_job("msg_mismatch").unwrap().is_none());
        assert_eq!(
            env.store.get_job("msg_ok_quiet").unwrap().unwrap()["status"],
            json!("cancelled")
        );
        assert_eq!(
            env.store.get_job("msg_ok_loud").unwrap().unwrap()["status"],
            json!("cancelled")
        );
        let messages = parent_synthetics(&env.store, "ses_parent");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["id"], json!("msg_ok_loud"));
        assert!(
            messages[0]["text"]
                .as_str()
                .unwrap()
                .contains("Subagent cancelled")
        );
    }

    #[test]
    fn bounded_report_body_caps_large_outputs_on_utf8_boundaries() {
        let small = "hello";
        assert_eq!(bounded_report_body(small, "ses_child"), small);
        let large = "é".repeat(MAX_REPORT_BYTES);
        let bounded = bounded_report_body(&large, "ses_child");
        assert!(bounded.len() < large.len());
        assert!(bounded.contains("report truncated"));
        assert!(bounded.contains("ses_child"));
        assert!(bounded.is_char_boundary(bounded.find("\n…").unwrap()));
    }
}
