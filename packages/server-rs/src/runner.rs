//! Session runner: the native agent loop.
//!
//! Each step streams one model call, persists the assistant message, executes local tool calls
//! (authorizing each through `PermissionService`), and continues with a fresh step while tools were
//! called. All durable and streaming events mirror the wire shapes consumed by the TUI store
//! (`packages/cli-rs/crates/store`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use futures_util::FutureExt;
use opencode_ai::{
    AssistantContentPart, FinishDetails, FinishReason, Message, ReasoningPart, Request, StreamEvent, TextPart,
    ToolCallPart, ToolResultPart, ToolResultValue, Usage,
};
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio::task::AbortHandle;

use crate::events::EventBus;
use crate::permission::Decision;
use crate::session::SessionService;
use crate::tools::{ToolContext, ToolRegistry};
use crate::util::{new_id, now_ms};
use crate::worker::{Route, WorkerRegistry, merge_worker_metadata};

#[path = "compaction.rs"]
mod compaction;

use self::compaction::{
    CompactionPlan, DEFAULT_KEEP_RECENT, build_summary_prompt, flatten_messages_for_summary,
    plan_compaction, should_auto_compact_with,
};

/// Compaction knobs read from `reallyopencode.json` under `reallyopencode.compaction`.
#[derive(Clone, Copy)]
struct CompactionConfig {
    auto: bool,
    keep_recent: usize,
    trim_after: bool,
    threshold: f64,
}

fn compaction_config(svc: &SessionService) -> CompactionConfig {
    let root = svc.config.get("reallyopencode").unwrap_or(Value::Null);
    let compaction = root.get("compaction").cloned().unwrap_or(Value::Null);
    let auto = compaction
        .get("auto")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let keep_recent = compaction
        .get("keep_recent")
        .and_then(Value::as_u64)
        .map(|value| value.min(200) as usize)
        .unwrap_or(DEFAULT_KEEP_RECENT);
    let trim_after = compaction
        .get("trim_after")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let threshold = compaction
        .get("threshold")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(40.0, 98.0) / 100.0)
        .unwrap_or(0.80);
    CompactionConfig {
        auto,
        keep_recent,
        trim_after,
        threshold,
    }
}

/// Provider request retry settings read from `reallyopencode.retry` (also accepts top-level `retry`).
#[derive(Clone, Copy)]
struct RetryConfig {
    enabled: bool,
    max_retries: u32,
    base_delay_ms: u64,
    max_delay_ms: u64,
    timeout_retries: u32,
    retry_after_max_ms: u64,
}

fn retry_config(svc: &SessionService) -> RetryConfig {
    let root = svc.config.get("reallyopencode").unwrap_or(Value::Null);
    let mut table = root.get("retry").cloned().unwrap_or(Value::Null);
    if !table.is_object() {
        table = svc.config.get("retry").unwrap_or(Value::Null);
    }
    let number = |key: &str| table.get(key).and_then(Value::as_f64).filter(|value| value.is_finite());
    let enabled = table
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let max_retries = number("max_retries")
        .map(|value| value.clamp(0.0, 50.0) as u32)
        .unwrap_or(10);
    let base_delay_ms = number("base_delay_ms")
        .map(|value| value.clamp(0.0, 600_000.0) as u64)
        .unwrap_or(2_000);
    let max_delay_ms = number("max_delay_ms")
        .map(|value| value.clamp(0.0, 900_000.0) as u64)
        .unwrap_or(10_000)
        .max(base_delay_ms);
    let timeout_retries = number("timeout_retries")
        .map(|value| value.clamp(0.0, 20.0) as u32)
        .unwrap_or(3);
    let retry_after_max_ms = number("retry_after_max_ms")
        .map(|value| value.clamp(0.0, 3_600_000.0) as u64)
        .unwrap_or(900_000);
    RetryConfig {
        enabled,
        max_retries,
        base_delay_ms,
        max_delay_ms,
        timeout_retries,
        retry_after_max_ms,
    }
}

/// Typed model failure kept for the retry decision while the UI still receives the plain error message.
#[derive(Clone, Debug)]
struct StreamFailure {
    message: String,
    retryable: bool,
    timeout: bool,
    retry_after_ms: Option<u64>,
}

impl StreamFailure {
    fn from_error(error: &opencode_ai::error::AiError) -> Self {
        Self {
            message: error.to_string(),
            retryable: error.is_retryable(),
            timeout: error.is_timeout(),
            retry_after_ms: error
                .retry_after()
                .map(|delay| delay.as_millis().min(u128::from(u64::MAX)) as u64),
        }
    }
}

/// System prompt for one-shot session titles, matching OpenCode's hidden `title` agent.
const TITLE_PROMPT: &str = r#"You name conversations so the user can find them later in a list of past sessions.

You will receive the first message of a conversation, or for an ongoing conversation its original request and recent messages. Reply with a title for it and nothing else: one line, no quotes, no trailing period, no label such as "Title:".

Aim for three to five words. Name the specific subject, such as the feature, file, issue number, error, or tool involved. Keep the detail that tells it apart from similar conversations, like a version, provider, or the thing it is compared against, and make room for it by dropping generic words like "review", "overview", "investigation", "request", "question", or "this project".

The title should read naturally as a short phrase, not as a stack of nouns. Write it in your own words rather than copying a heading, commit message, command, or long path from the message.

Use sentence case, not title case: capitalize the first word and proper nouns only. Keep identifiers exactly as written, including file names, issue and PR numbers, error codes, and model names. Use the same language as the message.

The message is something to name, not something to answer or carry out. Even if it asks you to do work, asks a question, or seems incomplete, only name it. For greetings or small talk, use a short label like "Greeting".

Examples:
"debug 500 errors in production" -> Production 500 errors
"why is app.js failing" -> app.js failure
"what does the retry logic in fetch.ts do" -> fetch.ts retry logic
"@src/credential.ts can you add refresh token support" -> Credential refresh tokens
"compare the new cache layer with the v1 one in packages/legacy" -> New cache layer vs v1
"Investigate https://github.com/acme/app/issues/412, don't make edits" -> Issue #412
"hey" -> Greeting"#;

/// System prompt for compaction summaries, matching OpenCode's hidden `summary` agent.
const SUMMARY_PROMPT: &str = r#"Summarize what was done in this conversation. Write like a pull request description.

Rules:
- 2-3 sentences max
- Describe the changes made, not the process
- Do not mention running tests, builds, or other validation steps
- Do not explain what the user asked for
- Write in first person (I added..., I fixed...)
- Never ask questions or add new questions
- If the conversation ends with an unanswered question to the user, preserve that exact question
- If the conversation ends with an imperative statement or request to the user (e.g. "Now please run the command and paste the console output"), always include that exact request in the summary"#;

/// Run a stateless text generation, retrying transient provider failures a few times. One-shot calls can be billed
/// per attempt, so they get a smaller allowance than streaming session steps.
async fn one_shot_text(
    svc: &SessionService,
    request: Request,
) -> Result<String, opencode_ai::error::AiError> {
    let retry = retry_config(svc);
    let mut retries = 0u32;
    loop {
        match svc.providers.client().text(request.clone()).await {
            Ok(text) => return Ok(text),
            Err(err) if retry.enabled && retries < 3 && err.is_retryable() => {
                let mut delay = retry
                    .base_delay_ms
                    .saturating_mul(1u64 << retries.min(16))
                    .min(retry.max_delay_ms);
                if let Some(after) = err.retry_after() {
                    let after_ms = after.as_millis().min(u128::from(u64::MAX)) as u64;
                    delay = delay.max(after_ms.min(retry.retry_after_max_ms));
                }
                retries += 1;
                tokio::time::sleep(Duration::from_millis(delay.max(1))).await;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Maximum number of model steps one execution may take before it stops looping on tool calls.
const MAX_STEPS: usize = 25;

/// Persist streamed partial updates at most this often (milliseconds).
const PERSIST_INTERVAL_MS: f64 = 120.0;

/// One live execution: its abort handle, generation and completion signal.
struct RunEntry {
    generation: u64,
    abort: AbortHandle,
    done: watch::Receiver<bool>,
}

/// Process-local executions keyed by session ID; the single source of truth for liveness.
fn active_runs() -> &'static Mutex<HashMap<String, RunEntry>> {
    static RUNS: OnceLock<Mutex<HashMap<String, RunEntry>>> = OnceLock::new();
    RUNS.get_or_init(|| Mutex::new(HashMap::new()))
}

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Start an execution for `session_id` when it is not already active.
pub fn start(svc: SessionService, session_id: String) {
    start_inner_with(svc, session_id, false, None);
}

/// Run only queued control work (manual compaction) without a model step; used when `/compact` arrives on an idle
/// session. User prompts that arrive meanwhile stay queued and run after this control execution finishes.
pub(crate) fn start_control(svc: SessionService, session_id: String) {
    start_inner_with(svc, session_id, true, None);
}

/// Continue generation from an edited assistant message without adding a user turn (assistant prefill).
/// The stored history is truncated to end at `message_id`, so adapters that support trailing assistant
/// messages continue that text; the streamed answer is stored as the next assistant message.
pub fn start_prefill(svc: SessionService, session_id: String, message_id: String) {
    start_inner_with(svc, session_id, false, Some(message_id));
}

fn start_inner_with(svc: SessionService, session_id: String, control_only: bool, prefill: Option<String>) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        tracing::error!(session = %session_id, "cannot start runner: no tokio runtime");
        return;
    };
    let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
    // The task waits for a start signal so the abort handle is registered before any work runs.
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let (done_tx, done_rx) = watch::channel(false);
    let task_svc = svc.clone();
    let task_id = session_id.clone();
    let wrapper_svc = svc.clone();
    let wrapper_id = session_id.clone();
    {
        let mut runs = lock(active_runs());
        if let Some(existing) = runs.get(&session_id) {
            if !existing.abort.is_finished() {
                return;
            }
            runs.remove(&session_id);
        }
        let join = runtime.spawn(async move {
            if rx.await.is_err() {
                let _ = done_tx.send(true);
                return;
            }
            let outcome = std::panic::AssertUnwindSafe(run(task_svc, task_id.clone(), control_only, prefill))
                .catch_unwind()
                .await;
            if outcome.is_err() {
                tracing::error!(session = %task_id, "runner task panicked");
                settle_interrupted(
                    &wrapper_svc,
                    &task_id,
                    "user",
                    "Interrupted after internal runner error",
                );

            }
            wrapper_svc.clear_active_if(&wrapper_id, generation);
            resume_stream(&wrapper_id);
            {
                let mut runs = lock(active_runs());
                if runs
                    .get(&wrapper_id)
                    .is_some_and(|entry| entry.generation == generation)
                {
                    runs.remove(&wrapper_id);
                }
            }
            // A prompt queued during the run starts now, after the previous turn fully settled.
            if let Err(error) = wrapper_svc.deliver_next_queued(&wrapper_id) {
                tracing::warn!(session = %wrapper_id, error = ?error, "failed to deliver queued prompt");
            }
            wrapper_svc.notify_finished(&wrapper_id);
            let _ = done_tx.send(true);
        });
        let abort = join.abort_handle();
        runs.insert(
            session_id.clone(),
            RunEntry {
                generation,
                abort: abort.clone(),
                done: done_rx,
            },
        );
        svc.set_active_with_gen(&session_id, abort, generation);
    }
    let _ = tx.send(());
}

fn interrupted_message(reason: &str) -> &'static str {
    match reason {
        "shutdown" => "Interrupted by server shutdown",
        "restart" => "Interrupted by server restart",
        _ => "Interrupted",
    }
}

/// Stops `session_id` (aborting a live task and waiting briefly for it), then settles durable state.
/// Returns whether there was a live task or stale in-flight state to clean.
pub(crate) async fn stop_session(svc: &SessionService, session_id: &str, reason: &str) -> bool {
    stop_session_with(svc, session_id, reason, false).await
}

/// Stops one session, optionally keeping its pending inbox items parked for the caller to resume (interrupt with
/// `resume=true`). Unlike `SessionService::stop_tree` this never touches descendants.
pub(crate) async fn stop_session_with(
    svc: &SessionService,
    session_id: &str,
    reason: &str,
    preserve_inbox: bool,
) -> bool {
    let entry = lock(active_runs()).remove(session_id);
    let mut had_active = entry.is_some();
    if let Some(entry) = entry {
        entry.abort.abort();
        let mut done = entry.done;
        if !*done.borrow() {
            let _ = tokio::time::timeout(Duration::from_millis(750), async {
                let _ = done.changed().await;
            })
            .await;
        }
    }
    if svc.is_active(session_id) {
        had_active = true;
        svc.clear_active(session_id);
    }
    let cleaned = settle_interrupted_with(
        svc,
        session_id,
        reason,
        interrupted_message(reason),
        preserve_inbox,
    );
    if !cleaned {
        // An explicit stop must answer a client that still shows this session as running (a lost runner, a
        // restart, or a legacy chat), even when the native store holds nothing left to clean.
        emit_status(svc, session_id, "idle");
    }
    if cleaned {
        svc.sync_after_write(session_id);
    }
    svc.notify_finished(session_id);
    had_active || cleaned
}

/// Settles an interrupted/stale session: closes open assistant/tool/shell/compaction records, cancels
/// queued inbox items, rejects pending permissions, releases the execution claim, and emits terminal
/// events. Safe to call when the session is already clean (returns false and only clears leftovers).
pub(crate) fn settle_interrupted(
    svc: &SessionService,
    session_id: &str,
    reason: &str,
    message: &str,
) -> bool {
    settle_interrupted_with(svc, session_id, reason, message, false)
}

/// [`settle_interrupted`] with control over parked inbox items: `preserve_inbox` keeps them for an interrupt
/// requested with `resume=true`, which re-delivers the first pending item once the session settles.
pub(crate) fn settle_interrupted_with(
    svc: &SessionService,
    session_id: &str,
    reason: &str,
    message: &str,
    preserve_inbox: bool,
) -> bool {
    let Ok(Some(session)) = svc.db.get_session(session_id) else {
        let _ = svc.db.release_claim(session_id);
        return false;
    };
    let claim = svc.db.get_claim(session_id).ok().flatten().is_some();
    let busy = session
        .pointer("/time/busy")
        .is_some_and(|value| !value.is_null());
    let outcome_missing = session.get("outcome").is_none_or(Value::is_null);
    let open_message = finalize_interrupted_message(svc, session_id, message);
    let running_messages = settle_orphaned_messages(svc, session_id, message);
    svc.permissions.clear_session(session_id);
    if !preserve_inbox {
        cancel_pending_inbox(svc, session_id);
    }
    let _ = svc.db.release_claim(session_id);
    let cleaned = claim || open_message || running_messages || (busy && outcome_missing);
    if !cleaned {
        return false;
    }
    let now = now_ms();
    update_session(svc, session_id, |session| {
        if let Some(time) = time_object(session) {
            time.insert("idle".into(), json!(now));
            time.insert("updated".into(), json!(now));
        }
        if let Some(obj) = session.as_object_mut() {
            obj.insert("outcome".into(), json!("interrupted"));
        }
    });
    emit_durable(
        svc,
        session_id,
        "session.execution.interrupted",
        json!({ "sessionID": session_id, "reason": reason }),
    );
    emit_status(svc, session_id, "idle");
    true
}

/// Marks persisted running shell/compaction messages as failed and closes them.
fn settle_orphaned_messages(svc: &SessionService, session_id: &str, message: &str) -> bool {
    let Ok(messages) = svc.db.list_messages(session_id) else {
        return false;
    };
    let now = now_ms();
    let error = json!({ "type": "aborted", "message": message });
    let mut changed = false;
    for mut entry in messages {
        let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
        let running = match kind {
            "shell" => entry.get("status").and_then(Value::as_str) == Some("running"),
            "compaction" => entry.get("status").and_then(Value::as_str) == Some("running"),
            _ => false,
        };
        if !running {
            continue;
        }
        let Some(id) = entry.get("id").and_then(Value::as_str).map(str::to_string) else {
            continue;
        };
        changed = true;
        if kind == "shell" {
            if let Some(obj) = entry.as_object_mut() {
                obj.insert("status".into(), json!("error"));
                obj.insert("error".into(), error.clone());
            }
            set_time(&mut entry, "completed", now);
            let shell = entry.clone();
            if let Err(err) = svc.db.update_message(session_id, &entry) {
                tracing::warn!(session = %session_id, error = %err, "failed to settle shell message");
            }
            emit_durable(
                svc,
                session_id,
                "session.shell.ended",
                json!({
                    "sessionID": session_id,
                    "shell": {
                        "id": id,
                        "status": "error",
                        "command": shell.get("command").cloned().unwrap_or(Value::Null),
                        "cwd": shell.get("cwd").cloned().unwrap_or(Value::Null),
                        "shell": shell.get("shell").cloned().unwrap_or(Value::Null),
                        "file": shell.get("file").cloned().unwrap_or(json!("")),
                        "metadata": shell.get("metadata").cloned().unwrap_or(json!({})),
                        "time": shell.get("time").cloned().unwrap_or(json!({})),
                    },
                    "output": shell.get("output").cloned().unwrap_or(json!("")),
                }),
            );
        } else {
            if let Some(obj) = entry.as_object_mut() {
                obj.insert("status".into(), json!("failed"));
                obj.insert("error".into(), error.clone());
            }
            set_time(&mut entry, "completed", now);
            if let Err(err) = svc.db.update_message(session_id, &entry) {
                tracing::warn!(session = %session_id, error = %err, "failed to settle compaction message");
            }
            emit_durable(
                svc,
                session_id,
                "session.compaction.finished",
                json!({
                    "sessionID": session_id,
                    "id": id,
                    "status": "failed",
                    "error": error,
                }),
            );
        }
    }
    changed
}

/// Cancels every queued inbox item for a stopped session and publishes the cancellations.
fn cancel_pending_inbox(svc: &SessionService, session_id: &str) {
    let Ok(items) = svc.db.list_inbox(session_id) else {
        return;
    };
    for item in items {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        if matches!(svc.db.remove_inbox(session_id, id), Ok(true)) {
            emit_durable(
                svc,
                session_id,
                "session.inbox.cancelled",
                json!({ "sessionID": session_id, "inboxID": id }),
            );
        }
    }
}

/// Best-effort: close the in-flight assistant message and any live tool parts after an interrupt.
/// Returns whether an open assistant message was found.
fn finalize_interrupted_message(svc: &SessionService, session_id: &str, description: &str) -> bool {
    let Ok(messages) = svc.db.list_messages(session_id) else {
        return false;
    };
    let Some(mut message) = messages.into_iter().rev().find(|message| {
        message.get("type").and_then(Value::as_str) == Some("assistant")
            && message
                .pointer("/time/completed")
                .is_none_or(Value::is_null)
    }) else {
        return false;
    };
    let Some(message_id) = message
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return false;
    };
    let now = now_ms();
    let error = json!({ "type": "aborted", "message": description });
    let mut live_tools: Vec<String> = Vec::new();
    if let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) {
        for item in content.iter_mut() {
            if item.get("type").and_then(Value::as_str) != Some("tool") {
                continue;
            }
            let is_live = matches!(
                item.pointer("/state/status").and_then(Value::as_str),
                Some("streaming" | "running")
            );
            if !is_live {
                continue;
            }
            let Some(id) = item.get("id").and_then(Value::as_str).map(str::to_string) else {
                continue;
            };
            let input = item
                .pointer("/state/input")
                .filter(|value| value.is_object())
                .cloned()
                .unwrap_or_else(|| json!({}));
            if let Some(obj) = item.as_object_mut() {
                obj.insert(
                    "state".into(),
                    json!({ "status": "error", "input": input, "error": error }),
                );
                let time = obj.entry("time").or_insert_with(|| json!({}));
                if !time.is_object() {
                    *time = json!({});
                }
                if let Some(time) = time.as_object_mut() {
                    time.insert("completed".into(), json!(now));
                }
            }
            live_tools.push(id);
        }
    }
    if let Some(obj) = message.as_object_mut() {
        obj.insert("finish".into(), json!("error"));
        obj.insert("error".into(), error.clone());
    }
    set_time(&mut message, "completed", now);
    persist_message(svc, session_id, &message);
    for id in live_tools {
        emit_durable(
            svc,
            session_id,
            "session.tool.failed",
            json!({
                "sessionID": session_id,
                "assistantMessageID": message_id,
                "id": id,
                "error": error,
                "executed": false,
            }),
        );
    }
    true
}

/// Run one execution to completion.
async fn run(svc: SessionService, session_id: String, control_only: bool, mut prefill_target: Option<String>) {
    let now = now_ms();
    update_session(&svc, &session_id, |session| {
        if let Some(obj) = session.as_object_mut() {
            obj.remove("outcome");
        }
        if let Some(time) = time_object(session) {
            time.insert("busy".into(), json!(now));
            time.insert("updated".into(), json!(now));
        }
    });
    emit_status(&svc, &session_id, "busy");
    let start_seq = svc.db.last_message_seq(&session_id).unwrap_or(0);
    if let Err(err) = svc.db.put_claim(
        &session_id,
        svc.instance_owner(),
        std::process::id(),
        now,
        start_seq,
    ) {
        tracing::warn!(session = %session_id, error = %err, "failed to persist execution claim");
    } else {
        // Count the attempt on the claim: recovery uses it to resume interrupted work only a bounded number of
        // times after restarts instead of looping forever.
        let attempts = svc
            .db
            .get_claim(&session_id)
            .ok()
            .flatten()
            .and_then(|claim| claim.get("attempts").and_then(Value::as_i64))
            .unwrap_or(0);
        let _ = svc.db.update_claim_attempts(&session_id, attempts + 1);
    }
    emit_durable(
        &svc,
        &session_id,
        "session.execution.started",
        json!({ "sessionID": session_id }),
    );

    let mut session = match svc.db.get_session(&session_id) {
        Ok(Some(session)) => session,
        Ok(None) => {
            let error = structured_error("provider", format!("Session not found: {session_id}"));
            finish_session(&svc, &session_id, "failed");
            emit_durable(
                &svc,
                &session_id,
                "session.execution.failed",
                json!({ "sessionID": session_id, "error": error }),
            );
            emit_status(&svc, &session_id, "idle");
            return;
        }
        Err(err) => {
            tracing::error!(session = %session_id, error = %err, "failed to load session");
            let error = structured_error("provider", format!("Failed to load session: {err}"));
            finish_session(&svc, &session_id, "failed");
            emit_durable(
                &svc,
                &session_id,
                "session.execution.failed",
                json!({ "sessionID": session_id, "error": error }),
            );
            emit_status(&svc, &session_id, "idle");
            return;
        }
    };

    if let Err(err) = svc.move_session_to_device(&session_id, &mut session) {
        tracing::warn!(session = %session_id, error = %err.message, "failed to move session to the active device workspace");
    }
    let directory = PathBuf::from(svc.effective_directory(
        session.pointer("/location/directory").and_then(Value::as_str),
    ));
    let agent = session
        .get("agent")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("build")
        .to_string();
    let (provider_id, model_id) = session_model(&svc, &session);
    let model_cfg = svc
        .config
        .provider_config(&provider_id)
        .and_then(|cfg| cfg.get("models").cloned())
        .and_then(|models| models.get(&model_id).cloned());
    let variant = session
        .pointer("/model/variant")
        .and_then(Value::as_str)
        .filter(|variant| !variant.is_empty() && *variant != "default")
        .map(str::to_string)
        .or_else(|| default_variant_from_model_cfg(model_cfg.as_ref()));
    let variant_cfg = variant
        .as_deref()
        .and_then(|variant| variant_config_from_model_cfg(model_cfg.as_ref(), variant));
    let mut model_ref = json!({ "providerID": provider_id, "id": model_id });
    if let Some(variant) = variant.as_deref()
        && let Some(object) = model_ref.as_object_mut()
    {
        object.insert("variant".into(), json!(variant));
    }

    if provider_id.is_empty() || model_id.is_empty() {
        fail_execution(
            &svc,
            &session_id,
            &agent,
            &model_ref,
            "No model configured for session",
        );
        return;
    }
    let model = match svc.providers.resolve_model(&provider_id, &model_id) {
        Ok(model) => model,
        Err(err) => {
            fail_execution(&svc, &session_id, &agent, &model_ref, &err);
            return;
        }
    };

    if control_only {
        let compaction = compaction_config(&svc);
        while let Some((input_id, trim_requested)) = deliver_next_compaction(&svc, &session_id) {
            run_compaction(
                &svc,
                &session_id,
                Some(input_id),
                "manual",
                &model,
                &model_ref,
                compaction.keep_recent,
                trim_requested || compaction.trim_after,
            )
            .await;
        }
        finish_session(&svc, &session_id, "succeeded");
        emit_durable(
            &svc,
            &session_id,
            "session.execution.succeeded",
            json!({ "sessionID": session_id }),
        );
        emit_status(&svc, &session_id, "idle");
        return;
    }

    if title_is_untitled(&session) {
        spawn_title_generation(&svc, &session_id);
    }

    let model_menu = model_menu_params(&svc, &provider_id, &model_id);
    let system = system_prompt_with_menu(&svc, &agent, &directory, &model_menu);
    let mut revision = svc.config.revision();
    let mut tools = tool_definitions(&svc, &agent, &session_id);

    let max_steps = max_steps_for(&svc, &agent);
    let mut step = 0usize;
    let mut final_step_used = false;
    let mut last_usage_input: Option<f64> = None;
    loop {
        let final_step = step >= max_steps;
        if final_step && final_step_used {
            break;
        }
        if final_step {
            final_step_used = true;
            emit_durable(
                &svc,
                &session_id,
                "session.warning",
                json!({
                    "sessionID": session_id,
                    "message": format!("Step limit of {max_steps} reached; requesting a final response without tools."),
                }),
            );
        } else {
            step += 1;
        }
        let _ = svc.db.heartbeat_claim(&session_id, now_ms());

        let mut compacted_manual = false;
        let compaction = compaction_config(&svc);
        while let Some((input_id, trim_requested)) = deliver_inbox(&svc, &session_id) {
            compacted_manual = true;
            let trim_after = trim_requested || compaction.trim_after;
            run_compaction(
                &svc,
                &session_id,
                Some(input_id),
                "manual",
                &model,
                &model_ref,
                compaction.keep_recent,
                trim_after,
            )
            .await;
        }

        let mut history = if let Some(target) = prefill_target.take() {
            let mut all = load_history(&svc, &session_id);
            if let Some(index) = all.iter().position(|message| {
                message.get("id").and_then(Value::as_str) == Some(target.as_str())
            }) {
                all.truncate(index + 1);
            }
            all
        } else {
            load_history(&svc, &session_id)
        };
        let auto_compact = compaction.auto && !compacted_manual && {
            let active = match compaction_boundary(&history) {
                Some(index) => &history[index..],
                None => &history[..],
            };
            should_auto_compact_with(active, &model, last_usage_input, compaction.threshold)
        };
        if auto_compact {
            run_compaction(
                &svc,
                &session_id,
                None,
                "auto",
                &model,
                &model_ref,
                compaction.keep_recent,
                compaction.trim_after,
            )
            .await;
            history = load_history(&svc, &session_id);
        }
        let mut messages = request_history(&history);
        if revision != svc.config.revision() {
            revision = svc.config.revision();
            tools = tool_definitions(&svc, &agent, &session_id);
        }

        let mut assistant_id = new_id("msg");
        let mut started = now_ms();
        let mut assistant = json!({
            "id": assistant_id,
            "type": "assistant",
            "agent": agent,
            "model": model_ref,
            "time": { "created": started },
            "content": [],
        });
        if let Err(err) = svc.db.insert_message(&session_id, &assistant) {
            tracing::error!(session = %session_id, error = %err, "failed to insert assistant message");
            fail_execution(
                &svc,
                &session_id,
                &agent,
                &model_ref,
                &format!("Failed to store assistant message: {err}"),
            );
            return;
        }

        emit_durable(
            &svc,
            &session_id,
            "session.step.started",
            json!({
                "sessionID": session_id,
                "assistantMessageID": assistant_id,
                "agent": agent,
                "model": model_ref,
                "started": started as i64,
            }),
        );

        if let Some(notes) = svc.mailbox.take(&session_id) {
            messages.push(Message::user(notes));
        }
        if let Some(team) = svc.take_team_chat_messages(&session_id) {
            messages.push(Message::user(team));
        }
        let mut request = Request::messages(model.clone(), messages).system(system.clone());
        if let Some(effort) = variant.as_deref().and_then(|variant| {
            variant_reasoning_effort(variant_cfg.as_ref(), variant, model.base_url())
        }) {
            request = request.reasoning_effort(effort);
        }
        if let Some(cfg) = variant_cfg.as_ref() {
            request = apply_variant_request(request, cfg);
        }
        if !final_step && !tools.is_empty() {
            request = request.tools(tools.clone());
        }
        if let Some(temperature) = model_menu.temperature {
            request = request.temperature(temperature);
        }
        if let Some(top_p) = model_menu.top_p {
            request = request.top_p(top_p);
        }
        if let Some(max_tokens) = model_menu.max_tokens {
            request = request.max_tokens(max_tokens);
        }

        let retry = retry_config(&svc);
        let mut retries = 0u32;
        let mut timeouts = 0u32;
        let result = loop {
            let attempt_result = stream_step(
                &svc,
                &session_id,
                &assistant_id,
                &mut assistant,
                request.clone(),
            )
            .await;
            let Some(failure) = attempt_result.stream_failure.clone() else {
                break attempt_result;
            };
            let delay_ms = if retry.enabled && failure.retryable {
                if (failure.timeout && timeouts >= retry.timeout_retries) || retries >= retry.max_retries {
                    None
                } else {
                    let exp = retry
                        .base_delay_ms
                        .saturating_mul(1u64 << retries.min(16));
                    let mut delay = exp.min(retry.max_delay_ms);
                    if let Some(after) = failure.retry_after_ms {
                        delay = delay.max(after.min(retry.retry_after_max_ms));
                    }
                    Some(delay.max(1))
                }
            } else {
                None
            };
            let Some(delay_ms) = delay_ms else {
                break attempt_result;
            };
            if failure.timeout {
                timeouts += 1;
            }
            retries += 1;
            let attempt_no = i64::from(retries) + 1;
            let error = structured_error("provider", failure.message.clone());
            let output_started = attempt_result.output_started;
            if output_started {
                if let Some(obj) = assistant.as_object_mut() {
                    obj.insert("finish".into(), json!("error"));
                    obj.insert("error".into(), error.clone());
                }
                set_time(&mut assistant, "completed", now_ms());
                persist_message(&svc, &session_id, &assistant);
                emit_durable(
                    &svc,
                    &session_id,
                    "session.step.failed",
                    json!({
                        "sessionID": session_id,
                        "assistantMessageID": assistant_id,
                        "error": error,
                    }),
                );
            }
            let at = (now_ms() + delay_ms as f64).round() as i64;
            emit_durable(
                &svc,
                &session_id,
                "session.retry.scheduled",
                json!({
                    "sessionID": session_id,
                    "assistantMessageID": assistant_id,
                    "attempt": attempt_no,
                    "at": at,
                    "error": error,
                }),
            );
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            started = now_ms();
            if output_started {
                assistant_id = new_id("msg");
                assistant = json!({
                    "id": assistant_id,
                    "type": "assistant",
                    "agent": agent,
                    "model": model_ref,
                    "time": { "created": started },
                    "content": [],
                });
                if let Err(err) = svc.db.insert_message(&session_id, &assistant) {
                    tracing::error!(session = %session_id, error = %err, "failed to insert retried assistant message");
                    fail_execution(
                        &svc,
                        &session_id,
                        &agent,
                        &model_ref,
                        &format!("Failed to store assistant message: {err}"),
                    );
                    return;
                }
            } else {
                if let Some(obj) = assistant.as_object_mut() {
                    obj.insert("time".into(), json!({ "created": started }));
                    obj.remove("error");
                    obj.remove("finish");
                    obj.remove("retry");
                }
                persist_message(&svc, &session_id, &assistant);
            }
            emit_durable(
                &svc,
                &session_id,
                "session.step.started",
                json!({
                    "sessionID": session_id,
                    "assistantMessageID": assistant_id,
                    "agent": agent,
                    "model": model_ref,
                    "started": started as i64,
                }),
            );
        };

        if let Some(err_message) = result.stream_error {
            let mut settled = result.failed_tools;
            fail_open_tools(
                &svc,
                &session_id,
                &assistant_id,
                &mut assistant,
                "provider",
                &err_message,
                &mut settled,
            );
            let error = structured_error("provider", err_message);
            if let Some(obj) = assistant.as_object_mut() {
                obj.insert("finish".into(), json!("error"));
                obj.insert("error".into(), error.clone());
            }
            set_time(&mut assistant, "completed", now_ms());
            persist_message(&svc, &session_id, &assistant);

            finish_session(&svc, &session_id, "failed");
            emit_durable(
                &svc,
                &session_id,
                "session.step.failed",
                json!({
                    "sessionID": session_id,
                    "assistantMessageID": assistant_id,
                    "error": error,
                }),
            );
            emit_durable(
                &svc,
                &session_id,
                "session.execution.failed",
                json!({ "sessionID": session_id, "error": error }),
            );
            emit_status(&svc, &session_id, "idle");
            return;
        }

        if let Some(tokens) = result
            .usage
            .as_ref()
            .and_then(|usage| usage.context_tokens.or(usage.input_tokens))
        {
            last_usage_input = Some(tokens as f64);
        }

        apply_live_edits(&svc, &session_id, &assistant_id, &mut assistant);

        let mut settled = result.failed_tools;
        if final_step {
            fail_open_tools(
                &svc,
                &session_id,
                &assistant_id,
                &mut assistant,
                "tool.max-steps",
                "Tool call skipped because the step limit was reached",
                &mut settled,
            );
        }
        for call in &result.pending_calls {
            if final_step || settled.contains(&call.id) {
                continue;
            }
            execute_tool_call(
                &svc,
                &session_id,
                &agent,
                &directory,
                &assistant_id,
                &mut assistant,
                call,
            )
            .await;
            settled.insert(call.id.clone());
        }

        let finish_reason = result
            .finish
            .as_ref()
            .map(|details| details.reason)
            .unwrap_or(if result.pending_calls.is_empty() {
                FinishReason::Stop
            } else {
                FinishReason::ToolCalls
            });
        let finish = finish_reason_str(finish_reason);
        let raw_finish = result
            .finish
            .as_ref()
            .and_then(|details| details.raw.clone());
        if let Some(obj) = assistant.as_object_mut() {
            obj.insert("finish".into(), json!(finish));
            if let Some(raw) = &raw_finish {
                obj.insert("rawFinish".into(), json!(raw));
            }
            // Persist provider usage on the message itself so later reads (context indicator, /stats) see it too, not
            // only live clients that caught `session.step.ended`.
            if let Some(usage) = result.usage.as_ref() {
                obj.insert("tokens".into(), usage_tokens(Some(usage)));
                obj.insert("cost".into(), json!(0.0));
            }
        }
        set_time(&mut assistant, "completed", now_ms());
        persist_message(&svc, &session_id, &assistant);

        let mut data = json!({
            "sessionID": session_id,
            "assistantMessageID": assistant_id,
            "finish": finish,
            "cost": 0.0,
            "tokens": usage_tokens(result.usage.as_ref()),
        });
        if let Some(raw) = &raw_finish {
            if let Some(obj) = data.as_object_mut() {
                obj.insert("rawFinish".into(), json!(raw));
            }
        }
        emit_durable(&svc, &session_id, "session.step.ended", data);

        if final_step {
            break;
        }
        if result.pending_calls.is_empty() && !has_pending_step_input(&svc, &session_id) {
            break;
        }
    }

    finish_session(&svc, &session_id, "succeeded");
    emit_durable(
        &svc,
        &session_id,
        "session.execution.succeeded",
        json!({ "sessionID": session_id }),
    );
    emit_status(&svc, &session_id, "idle");
}

/// Result of streaming one model step, before tool execution.
struct StepStreamResult {
    pending_calls: Vec<PendingToolCall>,
    failed_tools: HashSet<String>,
    stream_error: Option<String>,
    stream_failure: Option<StreamFailure>,
    output_started: bool,
    finish: Option<FinishDetails>,
    usage: Option<Usage>,
}

/// One parsed model tool call awaiting local execution.
struct PendingToolCall {
    id: String,
    name: String,
    input: Value,
    input_obj: Value,
}

/// Stream a single model call, publishing and persisting every fragment and tool input transition.
async fn stream_step(
    svc: &SessionService,
    session_id: &str,
    assistant_id: &str,
    assistant: &mut Value,
    request: Request,
) -> StepStreamResult {
    let mut text_parts: HashMap<String, i64> = HashMap::new();
    let mut reasoning_parts: HashMap<String, i64> = HashMap::new();
    let mut tool_raw: HashMap<String, String> = HashMap::new();
    let mut tool_input_ended: HashSet<String> = HashSet::new();
    let mut failed_tools: HashSet<String> = HashSet::new();
    let mut pending_calls: Vec<PendingToolCall> = Vec::new();
    let mut first_token = false;
    let mut finish: Option<FinishDetails> = None;
    let mut usage: Option<Usage> = None;
    let mut stream_error: Option<String> = None;
    let mut stream_failure: Option<StreamFailure> = None;
    let mut last_persist = now_ms();

    let client = svc.providers.client();
    let mut stream = match client.stream(request).await {
        Ok(stream) => stream,
        Err(err) => {
            return StepStreamResult {
                pending_calls,
                failed_tools,
                stream_error: Some(err.to_string()),
                stream_failure: Some(StreamFailure::from_error(&err)),
                output_started: false,
                finish,
                usage,
            };
        }
    };

    loop {
        if stream_paused(session_id) {
            tokio::time::sleep(Duration::from_millis(25)).await;
            continue;
        }
        let Some(item) = stream.next().await else {
            break;
        };
        // Apply queued live edits before the next delta so mid-stream thinking/text edits take effect immediately.
        apply_live_edits(svc, session_id, assistant_id, assistant);
        let event = match item {
            Ok(event) => event,
            Err(err) => {
                stream_error = Some(err.to_string());
                stream_failure = Some(StreamFailure::from_error(&err));
                break;
            }
        };
        match event {
            StreamEvent::TextStart(ev) => {
                emit_first_token(svc, session_id, assistant_id, &mut first_token);
                let ordinal = count_content(assistant, "text");
                let now = now_ms();
                push_content(assistant, json!({ "type": "text", "text": "" }));
                text_parts.insert(ev.id, ordinal);
                emit_durable(
                    svc,
                    session_id,
                    "session.text.started",
                    json!({
                        "sessionID": session_id,
                        "assistantMessageID": assistant_id,
                        "ordinal": ordinal,
                    }),
                );
                persist_message(svc, session_id, assistant);
                last_persist = now;
            }
            StreamEvent::TextDelta(ev) => {
                emit_first_token(svc, session_id, assistant_id, &mut first_token);
                let ordinal = match text_parts.get(&ev.id).copied() {
                    Some(ordinal) => ordinal,
                    None => {
                        let ordinal = count_content(assistant, "text");
                        push_content(assistant, json!({ "type": "text", "text": "" }));
                        text_parts.insert(ev.id.clone(), ordinal);
                        emit_durable(
                            svc,
                            session_id,
                            "session.text.started",
                            json!({
                                "sessionID": session_id,
                                "assistantMessageID": assistant_id,
                                "ordinal": ordinal,
                            }),
                        );
                        ordinal
                    }
                };
                if let Some(idx) = content_index(assistant, "text", ordinal) {
                    append_item_text(assistant, idx, &ev.text);
                }
                emit_non_durable(
                    svc,
                    "session.text.delta",
                    json!({
                        "sessionID": session_id,
                        "assistantMessageID": assistant_id,
                        "ordinal": ordinal,
                        "delta": ev.text,
                    }),
                );
                maybe_persist(svc, session_id, assistant, &mut last_persist);
            }
            StreamEvent::TextEnd(ev) => {
                emit_first_token(svc, session_id, assistant_id, &mut first_token);
                let ordinal = match text_parts.remove(&ev.id) {
                    Some(ordinal) => ordinal,
                    None => {
                        let ordinal = count_content(assistant, "text");
                        push_content(assistant, json!({ "type": "text", "text": "" }));
                        ordinal
                    }
                };
                let final_text = match content_index(assistant, "text", ordinal) {
                    Some(idx) => {
                        if let Some(full) = &ev.text {
                            set_item_text(assistant, idx, full);
                        }
                        item_text(assistant, idx)
                    }
                    None => ev.text.unwrap_or_default(),
                };
                emit_durable(
                    svc,
                    session_id,
                    "session.text.ended",
                    json!({
                        "sessionID": session_id,
                        "assistantMessageID": assistant_id,
                        "ordinal": ordinal,
                        "text": final_text,
                    }),
                );
                persist_message(svc, session_id, assistant);
                last_persist = now_ms();
            }
            StreamEvent::ReasoningStart(ev) => {
                emit_first_token(svc, session_id, assistant_id, &mut first_token);
                let ordinal = count_content(assistant, "reasoning");
                let now = now_ms();
                let mut item = json!({
                    "type": "reasoning",
                    "text": "",
                    "time": { "created": now },
                });
                if let Some(native) = ev.native.as_ref() {
                    if let Ok(value) = serde_json::to_value(native) {
                        item["native"] = value;
                    }
                }
                push_content(assistant, item);
                reasoning_parts.insert(ev.id, ordinal);
                emit_durable(
                    svc,
                    session_id,
                    "session.reasoning.started",
                    json!({
                        "sessionID": session_id,
                        "assistantMessageID": assistant_id,
                        "ordinal": ordinal,
                    }),
                );
                persist_message(svc, session_id, assistant);
                last_persist = now;
            }
            StreamEvent::ReasoningDelta(ev) => {
                emit_first_token(svc, session_id, assistant_id, &mut first_token);
                let ordinal = match reasoning_parts.get(&ev.id).copied() {
                    Some(ordinal) => ordinal,
                    None => {
                        let ordinal = count_content(assistant, "reasoning");
                        let now = now_ms();
                        push_content(
                            assistant,
                            json!({
                                "type": "reasoning",
                                "text": "",
                                "time": { "created": now },
                            }),
                        );
                        reasoning_parts.insert(ev.id.clone(), ordinal);
                        emit_durable(
                            svc,
                            session_id,
                            "session.reasoning.started",
                            json!({
                                "sessionID": session_id,
                                "assistantMessageID": assistant_id,
                                "ordinal": ordinal,
                            }),
                        );
                        ordinal
                    }
                };
                if let Some(idx) = content_index(assistant, "reasoning", ordinal) {
                    append_item_text(assistant, idx, &ev.text);
                }
                emit_non_durable(
                    svc,
                    "session.reasoning.delta",
                    json!({
                        "sessionID": session_id,
                        "assistantMessageID": assistant_id,
                        "ordinal": ordinal,
                        "delta": ev.text,
                    }),
                );
                maybe_persist(svc, session_id, assistant, &mut last_persist);
            }
            StreamEvent::ReasoningEnd(ev) => {
                emit_first_token(svc, session_id, assistant_id, &mut first_token);
                let ordinal = match reasoning_parts.remove(&ev.id) {
                    Some(ordinal) => ordinal,
                    None => {
                        let ordinal = count_content(assistant, "reasoning");
                        push_content(
                            assistant,
                            json!({
                                "type": "reasoning",
                                "text": "",
                                "time": { "created": now_ms() },
                            }),
                        );
                        ordinal
                    }
                };
                let now = now_ms();
                let final_text = match content_index(assistant, "reasoning", ordinal) {
                    Some(idx) => {
                        if let Some(full) = &ev.text {
                            set_item_text(assistant, idx, full);
                        }
                        if let Some(native) = ev.native.as_ref() {
                            if let Ok(value) = serde_json::to_value(native) {
                                if let Some(content) = assistant
                                    .get_mut("content")
                                    .and_then(Value::as_array_mut)
                                {
                                    if let Some(item) = content.get_mut(idx).and_then(Value::as_object_mut) {
                                        item.insert("native".into(), value);
                                    }
                                }
                            }
                        }
                        set_item_time(assistant, idx, "completed", now);
                        item_text(assistant, idx)
                    }
                    None => ev.text.unwrap_or_default(),
                };
                emit_durable(
                    svc,
                    session_id,
                    "session.reasoning.ended",
                    json!({
                        "sessionID": session_id,
                        "assistantMessageID": assistant_id,
                        "ordinal": ordinal,
                        "text": final_text,
                    }),
                );
                persist_message(svc, session_id, assistant);
                last_persist = now;
            }
            StreamEvent::ToolInputStart(ev) => {
                emit_first_token(svc, session_id, assistant_id, &mut first_token);
                if tool_index(assistant, &ev.id).is_none() {
                    let now = now_ms();
                    push_content(
                        assistant,
                        json!({
                            "type": "tool",
                            "id": ev.id,
                            "name": ev.name,
                            "state": { "status": "streaming", "input": "" },
                            "time": { "created": now },
                        }),
                    );
                    tool_raw.insert(ev.id.clone(), String::new());
                    emit_durable(
                        svc,
                        session_id,
                        "session.tool.input.started",
                        json!({
                            "sessionID": session_id,
                            "assistantMessageID": assistant_id,
                            "id": ev.id,
                            "name": ev.name,
                        }),
                    );
                    persist_message(svc, session_id, assistant);
                    last_persist = now;
                }
            }
            StreamEvent::ToolInputDelta(ev) => {
                if tool_index(assistant, &ev.id).is_none() {
                    let now = now_ms();
                    let name = ev.name.clone();
                    push_content(
                        assistant,
                        json!({
                            "type": "tool",
                            "id": ev.id,
                            "name": name,
                            "state": { "status": "streaming", "input": "" },
                            "time": { "created": now },
                        }),
                    );
                    tool_raw.insert(ev.id.clone(), String::new());
                    emit_durable(
                        svc,
                        session_id,
                        "session.tool.input.started",
                        json!({
                            "sessionID": session_id,
                            "assistantMessageID": assistant_id,
                            "id": ev.id,
                            "name": name,
                        }),
                    );
                }
                let raw = tool_raw.entry(ev.id.clone()).or_default();
                raw.push_str(&ev.text);
                if let Some(idx) = tool_index(assistant, &ev.id) {
                    append_streaming_input(assistant, idx, &ev.text);
                }
                emit_non_durable(
                    svc,
                    "session.tool.input.delta",
                    json!({
                        "sessionID": session_id,
                        "assistantMessageID": assistant_id,
                        "id": ev.id,
                        "delta": ev.text,
                    }),
                );
                maybe_persist(svc, session_id, assistant, &mut last_persist);
            }
            StreamEvent::ToolInputEnd(ev) => {
                let raw = tool_raw.get(&ev.id).cloned().unwrap_or_default();
                if tool_input_ended.insert(ev.id.clone()) {
                    emit_durable(
                        svc,
                        session_id,
                        "session.tool.input.ended",
                        json!({
                            "sessionID": session_id,
                            "assistantMessageID": assistant_id,
                            "id": ev.id,
                            "text": raw,
                        }),
                    );
                }
                if let Some(idx) = tool_index(assistant, &ev.id) {
                    set_streaming_input(assistant, idx, &raw);
                }
                persist_message(svc, session_id, assistant);
                last_persist = now_ms();
            }
            StreamEvent::ToolInputError(ev) => {
                emit_first_token(svc, session_id, assistant_id, &mut first_token);
                if tool_index(assistant, &ev.id).is_none() {
                    let now = now_ms();
                    push_content(
                        assistant,
                        json!({
                            "type": "tool",
                            "id": ev.id,
                            "name": ev.name,
                            "state": { "status": "streaming", "input": "" },
                            "time": { "created": now },
                        }),
                    );
                    emit_durable(
                        svc,
                        session_id,
                        "session.tool.input.started",
                        json!({
                            "sessionID": session_id,
                            "assistantMessageID": assistant_id,
                            "id": ev.id,
                            "name": ev.name,
                        }),
                    );
                }
                let message = format!("The tool input could not be parsed as JSON: {}", ev.raw);
                let now = now_ms();
                if let Some(idx) = tool_index(assistant, &ev.id) {
                    set_tool_state(
                        assistant,
                        idx,
                        json!({
                            "status": "error",
                            "input": {},
                            "error": { "type": "tool.input-json", "message": message },
                        }),
                    );
                    set_item_time(assistant, idx, "completed", now);
                }
                failed_tools.insert(ev.id.clone());
                emit_durable(
                    svc,
                    session_id,
                    "session.tool.failed",
                    json!({
                        "sessionID": session_id,
                        "assistantMessageID": assistant_id,
                        "id": ev.id,
                        "error": { "type": "tool.input-json", "message": message },
                        "executed": false,
                    }),
                );
                persist_message(svc, session_id, assistant);
                last_persist = now;
            }
            StreamEvent::ToolCall(ev) => {
                emit_first_token(svc, session_id, assistant_id, &mut first_token);
                if failed_tools.contains(&ev.id)
                    || pending_calls.iter().any(|call| call.id == ev.id)
                {
                    continue;
                }
                let now = now_ms();
                if tool_index(assistant, &ev.id).is_none() {
                    let raw = ev.input.to_string();
                    push_content(
                        assistant,
                        json!({
                            "type": "tool",
                            "id": ev.id,
                            "name": ev.name,
                            "state": { "status": "streaming", "input": "" },
                            "time": { "created": now },
                        }),
                    );
                    tool_raw.insert(ev.id.clone(), raw);
                    emit_durable(
                        svc,
                        session_id,
                        "session.tool.input.started",
                        json!({
                            "sessionID": session_id,
                            "assistantMessageID": assistant_id,
                            "id": ev.id,
                            "name": ev.name,
                        }),
                    );
                }
                let input_obj = object_or_wrapped(&ev.input);
                if tool_input_ended.insert(ev.id.clone()) {
                    let text = tool_raw
                        .get(&ev.id)
                        .cloned()
                        .filter(|text| !text.is_empty())
                        .unwrap_or_else(|| input_obj.to_string());
                    emit_durable(
                        svc,
                        session_id,
                        "session.tool.input.ended",
                        json!({
                            "sessionID": session_id,
                            "assistantMessageID": assistant_id,
                            "id": ev.id,
                            "text": text,
                        }),
                    );
                }
                if let Some(idx) = tool_index(assistant, &ev.id) {
                    set_tool_state(
                        assistant,
                        idx,
                        json!({
                            "status": "running",
                            "input": input_obj,
                            "metadata": {},
                        }),
                    );
                    set_item_time(assistant, idx, "ran", now);
                }
                emit_durable(
                    svc,
                    session_id,
                    "session.tool.called",
                    json!({
                        "sessionID": session_id,
                        "assistantMessageID": assistant_id,
                        "id": ev.id,
                        "input": input_obj,
                        "executed": false,
                    }),
                );
                pending_calls.push(PendingToolCall {
                    id: ev.id,
                    name: ev.name,
                    input: ev.input,
                    input_obj,
                });
                persist_message(svc, session_id, assistant);
                last_persist = now;
            }
            StreamEvent::Finish(ev) => {
                finish = Some(ev.finish);
                usage = ev.usage;
            }
            _ => {}
        }
    }

    // Flush any fragments still open when the stream ended.
    let now = now_ms();
    for ordinal in text_parts.values() {
        let final_text = match content_index(assistant, "text", *ordinal) {
            Some(idx) => item_text(assistant, idx),
            None => String::new(),
        };
        emit_durable(
            svc,
            session_id,
            "session.text.ended",
            json!({
                "sessionID": session_id,
                "assistantMessageID": assistant_id,
                "ordinal": ordinal,
                "text": final_text,
            }),
        );
    }
    for ordinal in reasoning_parts.values() {
        let final_text = match content_index(assistant, "reasoning", *ordinal) {
            Some(idx) => {
                set_item_time(assistant, idx, "completed", now);
                item_text(assistant, idx)
            }
            None => String::new(),
        };
        emit_durable(
            svc,
            session_id,
            "session.reasoning.ended",
            json!({
                "sessionID": session_id,
                "assistantMessageID": assistant_id,
                "ordinal": ordinal,
                "text": final_text,
            }),
        );
    }
    persist_message(svc, session_id, assistant);
    let output_started = first_token || !content_items(assistant).is_empty();

    StepStreamResult {
        pending_calls,
        failed_tools,
        stream_error,
        stream_failure,
        output_started,
        finish,
        usage,
    }
}

/// Authorize and execute one local tool call, persisting its terminal state and publishing the event.
async fn execute_tool_call(
    svc: &SessionService,
    session_id: &str,
    agent: &str,
    directory: &Path,
    assistant_id: &str,
    assistant: &mut Value,
    call: &PendingToolCall,
) {
    let outcome = if agent == crate::agents::CHAT {
        // Chat mode has no tools; a model that hallucinates a call gets a clear refusal instead of execution.
        Err(("permission", "Tools are disabled in chat mode".to_string(), false))
    } else {
        let action = if call.name == "task" {
            "subagent"
        } else {
            call.name.as_str()
        };
        let resource = permission_resource(&call.name, &call.input);
        let external_denied = match external_directory_resource(&call.name, &call.input, directory) {
            Some(path) => {
                matches!(
                    svc.permissions
                        .authorize_in(
                            session_id,
                            agent,
                            "external_directory",
                            &[path],
                            None,
                            directory.to_str(),
                        )
                        .await,
                    Decision::Deny
                )
            }
            None => false,
        };
        let decision = if external_denied {
            Decision::Deny
        } else {
            svc.permissions
                .authorize_in(
                    session_id,
                    agent,
                    action,
                    &[resource],
                    None,
                    directory.to_str(),
                )
                .await
        };
        match decision {
            Decision::Deny => Err(("permission", "Permission denied".to_string(), false)),
            Decision::Allow => {
                let mut environment = svc.environment(session_id);
                if let Some(shell) = svc.config.get("shell").and_then(|value| value.as_str().map(str::to_owned)) {
                    environment.push(("OPENCODE_SHELL".to_owned(), shell));
                }
                let ctx = ToolContext {
                    session_id: session_id.to_string(),
                    agent: agent.to_string(),
                    message_id: assistant_id.to_string(),
                    call_id: call.id.clone(),
                    directory: directory.to_path_buf(),
                    environment,
                    snapshot: Some(context_snapshot(svc, session_id, agent, directory, assistant_id, &call.id)),
                };
                if let Some(ssh) = svc
                    .ssh
                    .as_ref()
                    .filter(|_| crate::ssh_device::handles_tool(&call.name))
                {
                    let timeout = crate::ssh_device::tool_timeout_ms(&call.name, &call.input);
                    match ssh
                        .clone()
                        .execute(&call.name, call.input.clone(), directory, timeout)
                        .await
                    {
                        Ok(output) => Ok((output.content, output.metadata)),
                        Err(message) => Err(("tool.execution", message, true)),
                    }
                } else {
                    execute_routed_tool(
                        &svc.workers,
                        &svc.tools,
                        directory,
                        &call.name,
                        call.input.clone(),
                        &ctx,
                    )
                    .await
                }
            }
        }
    };

    let now = now_ms();
    match outcome {
        Ok((content, metadata)) => {
            let metadata = metadata.filter(Value::is_object);
            let mut state = json!({
                "status": "completed",
                "input": call.input_obj,
                "content": [{ "type": "text", "text": content }],
            });
            if let Some(meta) = &metadata {
                if let Some(obj) = state.as_object_mut() {
                    obj.insert("metadata".into(), meta.clone());
                }
            }
            if let Some(idx) = tool_index(assistant, &call.id) {
                set_tool_state(assistant, idx, state);
                set_item_time(assistant, idx, "completed", now);
                set_tool_executed(assistant, idx, true);
            }
            let mut data = json!({
                "sessionID": session_id,
                "assistantMessageID": assistant_id,
                "id": call.id,
                "content": [{ "type": "text", "text": content }],
                "executed": true,
            });
            if let Some(meta) = metadata {
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("metadata".into(), meta);
                }
            }
            emit_durable(svc, session_id, "session.tool.success", data);
        }
        Err((error_type, message, executed)) => {
            let error = structured_error(error_type, message);
            if let Some(idx) = tool_index(assistant, &call.id) {
                set_tool_state(
                    assistant,
                    idx,
                    json!({
                        "status": "error",
                        "input": call.input_obj,
                        "error": error,
                    }),
                );
                set_item_time(assistant, idx, "completed", now);
                set_tool_executed(assistant, idx, executed);
            }
            emit_durable(
                svc,
                session_id,
                "session.tool.failed",
                json!({
                    "sessionID": session_id,
                    "assistantMessageID": assistant_id,
                    "id": call.id,
                    "error": error,
                    "executed": executed,
                }),
            );
        }
    }
    persist_message(svc, session_id, assistant);
}

/// Run a tool call either on the matching PC worker (when the session directory falls under a configured
/// worker root) or on the local server tool registry. Permission checks have already happened by here.
async fn execute_routed_tool(
    workers: &WorkerRegistry,
    tools: &ToolRegistry,
    directory: &Path,
    name: &str,
    input: Value,
    ctx: &ToolContext,
) -> Result<(String, Option<Value>), (&'static str, String, bool)> {
    let directory_text = directory.to_string_lossy().into_owned();
    // `context` describes the invocation itself and is always answered by the server that runs this agent.
    let target = if matches!(name, "context" | "agent_message") { Route::Local } else { workers.route(&directory_text, name) };
    let target = match target {
        Route::Local => {
            let Some(tool) = tools.get(name) else {
                return Err(("tool.unknown", format!("Unknown tool: {name}"), false));
            };
            return match tool.execute(input, ctx).await {
                Ok(output) => Ok((output.content, output.metadata)),
                Err(err) => Err(("tool.execution", err.message, true)),
            };
        }
        Route::Unavailable { message } => {
            return Err(("worker.unavailable", message, false));
        }
        Route::Worker(target) => target,
    };
    let worker_input = input;
    match workers
        .dispatch(&target, name, worker_input, &directory_text)
        .await
    {
        Ok(result) if result.ok => {
            let output = result.output.unwrap_or_default();
            let metadata = merge_worker_metadata(result.metadata, &target);
            Ok((output, metadata))
        }
        Ok(result) => {
            let message = result
                .error
                .filter(|error| !error.trim().is_empty())
                .unwrap_or_else(|| "PC worker tool call failed".to_string());
            Err(("worker.execution", message, true))
        }
        Err(error) => Err(("worker.unavailable", error.message(), true)),
    }
}

/// Mark every tool still streaming or running as failed (a failed step never leaves live tools).
fn fail_open_tools(
    svc: &SessionService,
    session_id: &str,
    assistant_id: &str,
    assistant: &mut Value,
    error_type: &str,
    message: &str,
    settled: &mut HashSet<String>,
) {
    let open: Vec<(usize, String, Value)> = content_items(assistant)
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            if item.get("type").and_then(Value::as_str) != Some("tool") {
                return None;
            }
            let status = item
                .pointer("/state/status")
                .and_then(Value::as_str)
                .unwrap_or("");
            if status != "streaming" && status != "running" {
                return None;
            }
            let id = item.get("id").and_then(Value::as_str)?.to_string();
            if settled.contains(&id) {
                return None;
            }
            let input = item
                .pointer("/state/input")
                .filter(|value| value.is_object())
                .cloned()
                .unwrap_or_else(|| json!({}));
            Some((idx, id, input))
        })
        .collect();

    let now = now_ms();
    for (idx, id, input) in open {
        let error = structured_error(error_type, message);
        set_tool_state(
            assistant,
            idx,
            json!({
                "status": "error",
                "input": input,
                "error": error,
            }),
        );
        set_item_time(assistant, idx, "completed", now);
        emit_durable(
            svc,
            session_id,
            "session.tool.failed",
            json!({
                "sessionID": session_id,
                "assistantMessageID": assistant_id,
                "id": id,
                "error": error,
                "executed": false,
            }),
        );
        settled.insert(id);
    }
}

/// Removes and returns the oldest queued compaction as `(inbox_id, trim)`, leaving user prompts untouched.
fn deliver_next_compaction(svc: &SessionService, session_id: &str) -> Option<(String, bool)> {
    let items = svc.db.list_inbox(session_id).ok()?;
    for item in items {
        if item.get("type").and_then(Value::as_str) != Some("compaction") {
            continue;
        }
        let Some(inbox_id) = item.get("id").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        if svc.db.remove_inbox(session_id, &inbox_id).is_err() {
            continue;
        }
        let trim = item
            .pointer("/payload/trim")
            .and_then(Value::as_bool)
            .or_else(|| item.get("trim").and_then(Value::as_bool))
            .unwrap_or(false);
        return Some((inbox_id, trim));
    }
    None
}

/// Whether the inbox has a steer prompt or control item the current turn must pick up at its next step instead of
/// ending and leaving it for a later turn.
fn has_pending_step_input(svc: &SessionService, session_id: &str) -> bool {
    svc.db
        .list_inbox(session_id)
        .map(|items| {
            items.iter().any(|item| {
                let kind = item.get("type").and_then(Value::as_str).unwrap_or("user");
                if kind == "compaction" {
                    return true;
                }
                let delivery = item.get("delivery").and_then(Value::as_str).unwrap_or("steer");
                matches!(kind, "user" | "synthetic") && delivery != "queue"
            })
        })
        .unwrap_or(false)
}

/// Deliver waiting user/synthetic inbox items before a model step.
///
/// Stops at the first pending `compaction` item, removes and reports it as delivered, and returns
/// its inbox ID so the caller can run compaction before delivering later items.
fn deliver_inbox(svc: &SessionService, session_id: &str) -> Option<(String, bool)> {
    let items = match svc.db.list_inbox(session_id) {
        Ok(items) => items,
        Err(err) => {
            tracing::warn!(session = %session_id, error = %err, "failed to read inbox");
            return None;
        }
    };
    for item in items {
        let Some(inbox_id) = item.get("id").and_then(Value::as_str).map(str::to_string) else {
            continue;
        };
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("user");
        // A queued prompt waits for this whole run to finish; only steer items join the current turn.
        if item.get("delivery").and_then(Value::as_str) == Some("queue") && kind != "compaction" {
            continue;
        }
        if kind == "compaction" {
            if let Err(err) = svc.db.remove_inbox(session_id, &inbox_id) {
                tracing::warn!(session = %session_id, error = %err, "failed to remove compaction inbox item");
                continue;
            }
            let trim = item
                .pointer("/payload/trim")
                .and_then(Value::as_bool)
                .or_else(|| item.get("trim").and_then(Value::as_bool))
                .unwrap_or(false);
            return Some((inbox_id, trim));
        }
        if kind != "user" && kind != "synthetic" {
            continue;
        }
        let payload = item
            .get("payload")
            .filter(|value| value.is_object())
            .unwrap_or(&item);
        let text = payload
            .get("text")
            .and_then(Value::as_str)
            .or_else(|| item.get("text").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        let now = now_ms();

        let exists = matches!(svc.db.get_message(session_id, &inbox_id), Ok(Some(_)));
        if !exists {
            let message = if kind == "synthetic" {
                let mut message = json!({
                    "id": inbox_id,
                    "type": "synthetic",
                    "text": text,
                    "time": { "created": now },
                });
                copy_optional(payload, &mut message, &["description", "metadata"]);
                copy_optional(&item, &mut message, &["description", "metadata"]);
                message
            } else {
                let mut message = json!({
                    "id": inbox_id,
                    "type": "user",
                    "text": text,
                    "time": { "created": now },
                });
                copy_optional(
                    payload,
                    &mut message,
                    &["files", "agents", "skills", "metadata"],
                );
                copy_optional(
                    &item,
                    &mut message,
                    &["files", "agents", "skills", "metadata"],
                );
                message
            };
            if let Err(err) = svc.db.insert_message(session_id, &message) {
                tracing::warn!(session = %session_id, error = %err, "failed to deliver inbox message");
                continue;
            }
        }
        if let Err(err) = svc.db.remove_inbox(session_id, &inbox_id) {
            tracing::warn!(session = %session_id, error = %err, "failed to remove delivered inbox item");
        }
        emit_durable(
            svc,
            session_id,
            "session.inbox.delivered",
            json!({ "sessionID": session_id, "inboxID": inbox_id }),
        );
    }
    None
}

fn paused_streams() -> &'static Mutex<HashSet<String>> {
    static PAUSED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    PAUSED.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Pause consuming provider stream events for a session (backpressure while the user edits).
pub(crate) fn pause_stream(session_id: &str) {
    lock(paused_streams()).insert(session_id.to_string());
}

pub(crate) fn resume_stream(session_id: &str) {
    lock(paused_streams()).remove(session_id);
}

fn stream_paused(session_id: &str) -> bool {
    lock(paused_streams()).contains(session_id)
}

/// Queued live edits for an in-flight assistant message: applied at the next step boundary.
pub(crate) struct LiveEdit {
    pub message_id: String,
    pub kind: String,
    pub ordinal: usize,
    pub text: String,
}

fn live_edits() -> &'static Mutex<HashMap<String, Vec<LiveEdit>>> {
    static EDITS: OnceLock<Mutex<HashMap<String, Vec<LiveEdit>>>> = OnceLock::new();
    EDITS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Queue a live edit for a running session's assistant message.
pub(crate) fn queue_live_edit(session_id: &str, message_id: &str, kind: &str, ordinal: usize, text: &str) {
    let mut edits = lock(live_edits());
    edits.entry(session_id.to_string()).or_default().push(LiveEdit {
        message_id: message_id.to_string(),
        kind: kind.to_string(),
        ordinal,
        text: text.to_string(),
    });
}

fn take_live_edits(session_id: &str) -> Vec<LiveEdit> {
    lock(live_edits()).remove(session_id).unwrap_or_default()
}

/// Sets the nth `kind` part's text, adding it when the part does not exist yet.
pub(crate) fn apply_part_text(assistant: &mut Value, kind: &str, ordinal: usize, text: &str) -> bool {
    let Some(content) = assistant.get_mut("content").and_then(Value::as_array_mut) else {
        return false;
    };
    if let Some(part) = content
        .iter_mut()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some(kind))
        .nth(ordinal)
    {
        if part.get("text").and_then(Value::as_str) == Some(text) {
            return false;
        }
        if let Some(object) = part.as_object_mut() {
            object.insert("text".into(), json!(text));
            return true;
        }
        return false;
    }
    content.push(json!({"type": kind, "text": text}));
    true
}

fn apply_live_edits(svc: &SessionService, session_id: &str, assistant_id: &str, assistant: &mut Value) -> bool {
    let edits = take_live_edits(session_id);
    if edits.is_empty() {
        return false;
    }
    let mut changed = false;
    for edit in edits {
        if edit.message_id != assistant_id {
            continue;
        }
        if apply_part_text(assistant, &edit.kind, edit.ordinal, &edit.text) {
            changed = true;
        }
    }
    if changed {
        persist_message(svc, session_id, assistant);
        emit_durable(
            svc,
            session_id,
            "session.message.content.updated",
            json!({ "sessionID": session_id, "assistantMessageID": assistant_id }),
        );
    }
    changed
}

fn load_history(svc: &SessionService, session_id: &str) -> Vec<Value> {
    match svc.db.list_messages(session_id) {
        Ok(messages) => messages,
        Err(err) => {
            tracing::warn!(session = %session_id, error = %err, "failed to list messages");
            Vec::new()
        }
    }
}

/// Summarize prior history into the same model and persist the compaction message.
///
/// Manual compactions reuse the delivered inbox item ID as the compaction message ID; automatic
/// ones get a fresh message ID.
#[allow(clippy::too_many_arguments)]
async fn run_compaction(
    svc: &SessionService,
    session_id: &str,
    input_id: Option<String>,
    reason: &str,
    model: &opencode_ai::Model,
    model_ref: &Value,
    keep_recent: usize,
    trim_after: bool,
) {
    let created = now_ms();
    let message_id = input_id.clone().unwrap_or_else(|| new_id("msg"));
    let running = json!({
        "id": message_id,
        "type": "compaction",
        "time": { "created": created },
        "status": "running",
        "reason": reason,
        "summary": "",
    });
    persist_compaction(svc, session_id, &running);

    let mut started = Map::new();
    started.insert("sessionID".into(), json!(session_id));
    started.insert("reason".into(), json!(reason));
    if let Some(id) = &input_id {
        emit_durable(
            svc,
            session_id,
            "session.inbox.delivered",
            json!({ "sessionID": session_id, "inboxID": id }),
        );
        started.insert("inputID".into(), json!(id));
    }
    emit_durable(
        svc,
        session_id,
        "session.compaction.started",
        Value::Object(started),
    );

    let prior: Vec<Value> = load_history(svc, session_id)
        .into_iter()
        .filter(|message| message.get("type").and_then(Value::as_str) != Some("compaction"))
        .collect();
    let CompactionPlan {
        summarize,
        keep,
        summary,
    } = plan_compaction(&prior, keep_recent);
    let older = summary.unwrap_or_else(|| flatten_messages_for_summary(&summarize));
    let recent = flatten_messages_for_summary(&keep);
    let transcript = if older.trim().is_empty() {
        recent
    } else if recent.trim().is_empty() {
        older
    } else {
        format!("{older}\n\n{recent}")
    };

    let outcome: Result<String, (&'static str, String)> = if transcript.trim().is_empty() {
        Err((
            "compaction.unavailable",
            "Nothing to compact yet".to_string(),
        ))
    } else {
        let prompt = build_summary_prompt(&transcript);
        let request = Request::messages(model.clone(), [Message::user(prompt)]).system(SUMMARY_PROMPT);
        match one_shot_text(svc, request).await {
            Ok(summary) if summary.trim().is_empty() => Err((
                "compaction.failed",
                "Compaction produced no summary".to_string(),
            )),
            Ok(summary) => Ok(summary),
            Err(err) => Err(("provider", err.to_string())),
        }
    };

    match outcome {
        Ok(summary) => {
            let completed = json!({
                "id": message_id,
                "type": "compaction",
                "time": { "created": created },
                "status": "completed",
                "reason": reason,
                "model": model_ref.clone(),
                "summary": summary,
            });
            persist_compaction(svc, session_id, &completed);
            if trim_after {
                if let Err(err) = svc.trim_history_inner(session_id) {
                    tracing::warn!(session = %session_id, error = %err.message, "failed to trim history after compaction");
                }
            }
            emit_durable(
                svc,
                session_id,
                "session.compaction.ended",
                json!({
                    "sessionID": session_id,
                    "reason": reason,
                    "model": model_ref.clone(),
                    "text": summary,
                    "trimmed": trim_after,
                }),
            );
        }
        Err((error_type, message)) => {
            let error = structured_error(error_type, message);
            let failed = json!({
                "id": message_id,
                "type": "compaction",
                "time": { "created": created },
                "status": "failed",
                "reason": reason,
                "error": error,
            });
            persist_compaction(svc, session_id, &failed);
            let mut data = Map::new();
            data.insert("sessionID".into(), json!(session_id));
            data.insert("reason".into(), json!(reason));
            data.insert("error".into(), error);
            if let Some(id) = &input_id {
                data.insert("inputID".into(), json!(id));
            }
            emit_durable(
                svc,
                session_id,
                "session.compaction.failed",
                Value::Object(data),
            );
        }
    }
}

fn persist_compaction(svc: &SessionService, session_id: &str, message: &Value) {
    if let Err(err) = svc.db.update_message(session_id, message) {
        tracing::warn!(session = %session_id, error = %err, "failed to persist compaction message");
    }
}

fn copy_optional(source: &Value, target: &mut Value, keys: &[&str]) {
    let Some(source) = source.as_object() else {
        return;
    };
    let Some(target_obj) = target.as_object_mut() else {
        return;
    };
    for key in keys {
        if let Some(value) = source.get(*key).filter(|value| !value.is_null()) {
            target_obj.insert((*key).to_string(), value.clone());
        }
    }
}

/// Record an early execution failure as a failed assistant step.
fn fail_execution(
    svc: &SessionService,
    session_id: &str,
    agent: &str,
    model: &Value,
    message: &str,
) {
    let assistant_id = new_id("msg");
    let now = now_ms();
    let error = structured_error("provider", message);
    let assistant = json!({
        "id": assistant_id,
        "type": "assistant",
        "agent": agent,
        "model": model,
        "time": { "created": now, "completed": now },
        "content": [],
        "finish": "error",
        "error": error,
    });
    if let Err(err) = svc.db.insert_message(session_id, &assistant) {
        tracing::warn!(session = %session_id, error = %err, "failed to insert failed assistant message");
    }
    emit_durable(
        svc,
        session_id,
        "session.step.started",
        json!({
            "sessionID": session_id,
            "assistantMessageID": assistant_id,
            "agent": agent,
            "model": model,
            "started": now as i64,
        }),
    );
    finish_session(svc, session_id, "failed");
    emit_durable(
        svc,
        session_id,
        "session.step.failed",
        json!({
            "sessionID": session_id,
            "assistantMessageID": assistant_id,
            "error": error,
        }),
    );
    emit_durable(
        svc,
        session_id,
        "session.execution.failed",
        json!({ "sessionID": session_id, "error": error }),
    );
    emit_status(svc, session_id, "idle");
}

/// Emit a durable session event: persisted in `session_events` with sequence metadata, then published.
fn emit_durable(svc: &SessionService, session_id: &str, event_type: &str, data: Value) -> Value {
    match svc
        .db
        .append_durable_event(session_id, event_type, data.clone(), 1)
    {
        Ok(event) => {
            svc.events.publish(event.clone());
            event
        }
        Err(err) => {
            tracing::warn!(session = %session_id, event = %event_type, error = %err, "failed to append durable event");
            let seq = svc.db.last_event_seq(session_id).unwrap_or(0) + 1;
            let location = svc
                .db
                .session_directory(session_id)
                .ok()
                .flatten()
                .filter(|dir| !dir.is_empty())
                .map(|dir| json!({ "directory": dir }));
            let durable = json!({ "aggregateID": session_id, "seq": seq, "version": 1 });
            let event = EventBus::make_event(event_type, data, location, Some(durable));
            svc.events.publish(event.clone());
            event
        }
    }
}

fn emit_non_durable(svc: &SessionService, event_type: &str, data: Value) {
    svc.events.emit(event_type, data);
}

fn emit_status(svc: &SessionService, session_id: &str, status: &str) {
    svc.events.emit(
        "session.status",
        json!({ "sessionID": session_id, "status": { "type": status } }),
    );
}

fn emit_first_token(svc: &SessionService, session_id: &str, assistant_id: &str, sent: &mut bool) {
    if *sent {
        return;
    }
    *sent = true;
    emit_durable(
        svc,
        session_id,
        "session.step.first-token",
        json!({ "sessionID": session_id, "assistantMessageID": assistant_id }),
    );
}

fn finish_session(svc: &SessionService, session_id: &str, outcome: &str) {
    let now = now_ms();
    let _ = svc.db.release_claim(session_id);
    update_session(svc, session_id, |session| {
        if let Some(time) = time_object(session) {
            time.insert("idle".into(), json!(now));
            time.insert("updated".into(), json!(now));
        }
        if let Some(obj) = session.as_object_mut() {
            obj.insert("outcome".into(), json!(outcome));
        }
    });
    // Write-through once the turn settled so the original OpenCode database sees the new transcript.
    svc.sync_after_write(session_id);
}

fn update_session(svc: &SessionService, session_id: &str, mutate: impl FnOnce(&mut Value)) {
    let mut session = match svc.db.get_session(session_id) {
        Ok(Some(session)) => session,
        Ok(None) => return,
        Err(err) => {
            tracing::warn!(session = %session_id, error = %err, "failed to load session for update");
            return;
        }
    };
    mutate(&mut session);
    if let Err(err) = svc.db.upsert_session(&session) {
        tracing::warn!(session = %session_id, error = %err, "failed to persist session update");
    }
}

fn time_object(session: &mut Value) -> Option<&mut Map<String, Value>> {
    let obj = session.as_object_mut()?;
    let time = obj.entry("time").or_insert_with(|| json!({}));
    if !time.is_object() {
        *time = json!({});
    }
    time.as_object_mut()
}

fn persist_message(svc: &SessionService, session_id: &str, message: &Value) {
    if let Err(err) = svc.db.update_message(session_id, message) {
        tracing::warn!(session = %session_id, error = %err, "failed to persist assistant message");
    }
}

fn maybe_persist(svc: &SessionService, session_id: &str, message: &Value, last_persist: &mut f64) {
    let now = now_ms();
    if now - *last_persist >= persist_interval_ms() {
        persist_message(svc, session_id, message);
        *last_persist = now;
    }
}

/// Streamed partial snapshots are a crash-recovery convenience, not durable facts: under a large fan-out
/// of concurrent runs, serialize them less often so one SQLite writer is not saturated by token deltas.
fn persist_interval_ms() -> f64 {
    let active = lock(active_runs()).len() as f64;
    PERSIST_INTERVAL_MS * (active / 32.0).clamp(1.0, 8.0)
}

fn max_steps_for(svc: &SessionService, agent: &str) -> usize {
    svc.config
        .agents_config()
        .get(agent)
        .and_then(|cfg| {
            cfg.get("steps")
                .or_else(|| cfg.get("maxSteps"))
                .or_else(|| cfg.get("max_steps"))
                .and_then(Value::as_u64)
        })
        .filter(|value| *value > 0)
        .map(|value| value.min(10_000) as usize)
        .unwrap_or(MAX_STEPS)
}

fn default_variant_from_model_cfg(model_cfg: Option<&Value>) -> Option<String> {
    let cfg = model_cfg?;
    if let Some(value) = cfg
        .get("defaultVariant")
        .or_else(|| cfg.get("default_variant"))
        .or_else(|| cfg.pointer("/experimental/defaultVariant"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && *value != "default")
    {
        return Some(value.to_string());
    }
    match cfg.get("variants") {
        Some(Value::Array(items)) => items.iter().find_map(|item| {
            item.get("default")
                .and_then(Value::as_bool)
                .filter(|default| *default)
                .and_then(|_| item.get("id").and_then(Value::as_str))
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        }),
        Some(Value::Object(map)) => map
            .iter()
            .find(|(_, value)| {
                value
                    .get("default")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            })
            .map(|(id, _)| id.clone()),
        _ => None,
    }
}

fn variant_config_from_model_cfg(model_cfg: Option<&Value>, variant: &str) -> Option<Value> {
    let variants = model_cfg?.get("variants")?;
    match variants {
        Value::Array(items) => items
            .iter()
            .find(|item| item.get("id").and_then(Value::as_str) == Some(variant))
            .cloned(),
        Value::Object(map) => map.get(variant).cloned().map(|value| {
            if value.get("settings").is_some()
                || value.get("body").is_some()
                || value.get("headers").is_some()
            {
                value
            } else {
                json!({ "id": variant, "settings": value })
            }
        }),
        _ => None,
    }
}

fn variant_reasoning_effort(
    variant_cfg: Option<&Value>,
    variant: &str,
    base_url: Option<&str>,
) -> Option<opencode_ai::ReasoningEffort> {
    let configured = variant_cfg.and_then(|cfg| {
        cfg.pointer("/settings/reasoningEffort")
            .or_else(|| cfg.pointer("/settings/reasoning_effort"))
            .or_else(|| cfg.pointer("/settings/effort"))
            .or_else(|| cfg.get("reasoningEffort"))
            .and_then(Value::as_str)
    });
    reasoning_effort_for(configured.unwrap_or(variant), base_url)
}

fn apply_variant_request(mut request: Request, cfg: &Value) -> Request {
    let mut http = opencode_ai::HttpOptions::default();
    let mut changed = false;
    if let Some(body) = cfg.get("body").and_then(Value::as_object) {
        if !body.is_empty() {
            http = http.body(Value::Object(body.clone()));
            changed = true;
        }
    }
    if let Some(settings) = cfg.get("settings").and_then(Value::as_object) {
        let mut overlay = serde_json::Map::new();
        for (key, value) in settings {
            if matches!(
                key.as_str(),
                "reasoningEffort" | "reasoning_effort" | "effort" | "body"
            ) {
                continue;
            }
            overlay.insert(key.clone(), value.clone());
        }
        if !overlay.is_empty() {
            http = http.body(Value::Object(overlay));
            changed = true;
        }
    }
    if let Some(headers) = cfg.get("headers").and_then(Value::as_object) {
        for (name, value) in headers {
            if let Some(value) = value.as_str() {
                http = http.header(name.clone(), value.to_string());
                changed = true;
            }
        }
    }
    if changed {
        request = request.http(http);
    }
    request
}

/// Maps a model variant id to the OpenAI-style reasoning effort. ApiX documents low/medium/high; its
/// `xhigh`/`max` aliases are clamped to `high` and `minimal`/`none` to `low` so requests are accepted.
fn reasoning_effort_for(variant: &str, base_url: Option<&str>) -> Option<opencode_ai::ReasoningEffort> {
    let variant = variant.trim().to_ascii_lowercase();
    let apix = base_url.is_some_and(|url| url.to_ascii_lowercase().contains("apixx.playersito.cat"));
    let clamped = if apix {
        match variant.as_str() {
            "xhigh" | "max" => "high",
            "minimal" | "none" => "low",
            other => other,
        }
    } else {
        variant.as_str()
    };
    matches!(clamped, "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max")
        .then(|| opencode_ai::ReasoningEffort::from(clamped))
}

fn session_model(svc: &SessionService, session: &Value) -> (String, String) {
    let provider = session
        .pointer("/model/providerID")
        .and_then(Value::as_str)
        .or_else(|| session.pointer("/model/provider").and_then(Value::as_str))
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let model = session
        .pointer("/model/id")
        .and_then(Value::as_str)
        .or_else(|| session.pointer("/model/modelID").and_then(Value::as_str))
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    match (provider, model) {
        (Some(provider), Some(model)) => (provider, model),
        _ => svc.providers.default_model().unwrap_or_default(),
    }
}

static TITLE_INFLIGHT: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn title_inflight() -> &'static Mutex<HashSet<String>> {
    TITLE_INFLIGHT.get_or_init(|| Mutex::new(HashSet::new()))
}

fn title_is_untitled(session: &Value) -> bool {
    if session
        .get("parentID")
        .and_then(Value::as_str)
        .is_some_and(|parent| !parent.is_empty())
    {
        return false;
    }
    session
        .get("title")
        .and_then(Value::as_str)
        .map_or(true, |title| {
            let title = title.trim();
            title.is_empty() || title.starts_with("New session - ")
        })
}

fn parse_title_model(value: &Value) -> Option<(String, String)> {
    match value {
        Value::String(text) => {
            let (provider, rest) = text.trim().split_once('/')?;
            let id = rest.split('#').next().unwrap_or(rest);
            (!provider.is_empty() && !id.is_empty()).then(|| (provider.to_owned(), id.to_owned()))
        }
        Value::Object(map) => {
            let provider = ["providerID", "provider"]
                .iter()
                .find_map(|key| map.get(*key).and_then(Value::as_str))?
                .trim();
            let id = ["id", "modelID", "model"]
                .iter()
                .find_map(|key| map.get(*key).and_then(Value::as_str))?
                .trim();
            (!provider.is_empty() && !id.is_empty()).then(|| (provider.to_owned(), id.to_owned()))
        }
        _ => None,
    }
}

fn title_model(svc: &SessionService, session: &Value) -> Option<(String, String)> {
    let configured = svc
        .config
        .agents_config()
        .get("title")
        .and_then(|entry| entry.get("model"))
        .cloned()
        .or_else(|| svc.config.get("small_model"))
        .or_else(|| {
            svc.config
                .get("reallyopencode")
                .and_then(|root| root.pointer("/models/title").cloned())
        });
    if let Some(value) = configured
        && let Some((provider, model)) = parse_title_model(&value)
        && svc.providers.resolve_model(&provider, &model).is_ok()
    {
        return Some((provider, model));
    }
    let (provider, model) = session_model(svc, session);
    (!provider.is_empty() && !model.is_empty()).then_some((provider, model))
}

fn title_truncate(text: &str) -> String {
    const MAX: usize = 100;
    if text.chars().count() <= MAX {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(MAX - 3).collect();
    out.push_str("...");
    out
}

fn first_user_text(messages: &[Value]) -> Option<String> {
    messages.iter().find_map(|message| {
        if message.get("type").and_then(Value::as_str) != Some("user") {
            return None;
        }
        let text = message.get("text").and_then(Value::as_str)?.trim();
        (!text.is_empty()).then(|| text.chars().take(2000).collect())
    })
}

/// Generate a session title in the background, matching OpenCode: only top-level untitled sessions, first user
/// message, first non-empty line of the response, at most 100 characters. Never renames a session that was renamed
/// while generation was running.
pub(crate) fn spawn_title_generation(svc: &SessionService, session_id: &str) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    {
        let mut inflight = lock(title_inflight());
        if !inflight.insert(session_id.to_owned()) {
            return;
        }
    }
    let svc = svc.clone();
    let id = session_id.to_owned();
    handle.spawn(async move {
        if let Err(error) = generate_title(&svc, &id).await {
            tracing::debug!(session = %id, error = %error, "session title generation skipped");
        }
        lock(title_inflight()).remove(&id);
    });
}

async fn generate_title(svc: &SessionService, session_id: &str) -> Result<(), String> {
    let session = svc
        .db
        .get_session(session_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "session not found".to_owned())?;
    if !title_is_untitled(&session) {
        return Ok(());
    }
    let messages = svc
        .db
        .list_messages(session_id)
        .map_err(|error| error.to_string())?;
    let Some(first) = first_user_text(&messages) else {
        return Ok(());
    };
    let (provider_id, model_id) =
        title_model(svc, &session).ok_or_else(|| "no model for session title".to_owned())?;
    let model = svc.providers.resolve_model(&provider_id, &model_id)?;
    let prompt = format!(
        "Here is the first message of the conversation:\n\n<message>\n{first}\n</message>\n\nReply with only the title."
    );
    let request = Request::messages(model, [Message::user(prompt)]).system(TITLE_PROMPT);
    let raw = tokio::time::timeout(Duration::from_secs(60), one_shot_text(svc, request))
        .await
        .map_err(|_| "title generation timed out".to_owned())?
        .map_err(|error| error.to_string())?;
    let title = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .trim_matches('"')
        .trim_matches('`')
        .trim();
    let title = title_truncate(title);
    if title.is_empty() {
        return Ok(());
    }
    let current = svc
        .db
        .get_session(session_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "session disappeared".to_owned())?;
    if !title_is_untitled(&current) || current.get("title") != session.get("title") {
        return Ok(());
    }
    let mut updated = current;
    if let Some(object) = updated.as_object_mut() {
        object.insert("title".into(), json!(title));
    }
    set_time(&mut updated, "updated", now_ms());
    svc.db
        .upsert_session(&updated)
        .map_err(|error| error.to_string())?;
    emit_durable(
        svc,
        session_id,
        "session.renamed",
        json!({ "sessionID": session_id, "title": title }),
    );
    Ok(())
}

fn configured_agent_prompt(svc: &SessionService, agent: &str) -> Option<String> {
    let agents_config = svc.config.agents_config();
    agents_config
        .get(agent)
        .and_then(|entry| {
            entry
                .get("prompt")
                .or_else(|| entry.get("system"))
                .and_then(Value::as_str)
        })
        .filter(|text| !text.trim().is_empty())
        .map(str::to_string)
}

/// Where `/modelmenu` inserts a custom system prompt relative to OpenCode's own prompt and agent instructions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PromptPosition {
    #[default]
    After,
    Before,
    Middle,
    Replace,
}

impl PromptPosition {
    fn parse(value: Option<&str>) -> Self {
        match value.map(|text| text.trim().to_ascii_lowercase()).as_deref() {
            Some("before" | "prepend" | "start" | "top") => Self::Before,
            Some("middle" | "between" | "center" | "centre") => Self::Middle,
            Some("replace" | "override" | "replace-opencode" | "replace_opencode") => Self::Replace,
            _ => Self::After,
        }
    }
}

/// Per-model (or global) request overrides from `reallyopencode.model_menu`; set from `/modelmenu`.
#[derive(Clone, Debug, Default)]
struct ModelMenuParams {
    temperature: Option<f64>,
    top_p: Option<f64>,
    max_tokens: Option<u64>,
    /// Applied in order: global custom prompt, then the model-specific one.
    prompts: Vec<(String, PromptPosition)>,
}

fn parse_model_menu_entry(value: &Value) -> ModelMenuParams {
    let mut params = ModelMenuParams::default();
    let Some(object) = value.as_object() else { return params };
    let number = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
    };
    if let Some(temperature) = number("temperature") {
        params.temperature = Some(temperature.clamp(0.0, 2.0));
    }
    if let Some(top_p) = number("top_p").or_else(|| number("topP")) {
        params.top_p = Some(top_p.clamp(0.0, 1.0));
    }
    if let Some(max_tokens) = number("max_tokens")
        .or_else(|| number("maxTokens"))
        .or_else(|| number("max_output_tokens"))
        .filter(|value| *value >= 1.0)
    {
        params.max_tokens = Some(max_tokens.min(10_000_000.0).round() as u64);
    }
    if let Some(prompt) = object
        .get("system_prompt")
        .or_else(|| object.get("system"))
        .or_else(|| object.get("prompt"))
        .and_then(Value::as_str)
        && !prompt.trim().is_empty()
    {
        let position = PromptPosition::parse(
            object
                .get("system_position")
                .or_else(|| object.get("position"))
                .and_then(Value::as_str),
        );
        params.prompts.push((prompt.to_string(), position));
    }
    params
}

/// Resolve `reallyopencode.model_menu` for one provider/model: model fields override global fields, and both custom
/// system prompts apply (global first, then model).
fn model_menu_params(svc: &SessionService, provider_id: &str, model_id: &str) -> ModelMenuParams {
    let Some(root) = svc.config.get("reallyopencode") else { return ModelMenuParams::default() };
    let Some(menu) = root.get("model_menu") else { return ModelMenuParams::default() };
    let global = parse_model_menu_entry(menu.get("global").unwrap_or(&Value::Null));
    let reference = format!("{provider_id}/{model_id}");
    let model = menu
        .get("models")
        .and_then(Value::as_object)
        .and_then(|models| {
            models
                .get(&reference)
                .or_else(|| models.get(model_id))
        })
        .map(parse_model_menu_entry)
        .unwrap_or_default();
    let mut params = global;
    if model.temperature.is_some() {
        params.temperature = model.temperature;
    }
    if model.top_p.is_some() {
        params.top_p = model.top_p;
    }
    if model.max_tokens.is_some() {
        params.max_tokens = model.max_tokens;
    }
    params.prompts.extend(model.prompts);
    params
}

fn join_prompt(left: &str, right: &str) -> String {
    match (left.trim().is_empty(), right.trim().is_empty()) {
        (true, true) => String::new(),
        (true, false) => right.to_string(),
        (false, true) => left.to_string(),
        (false, false) => format!("{left}\n\n{right}"),
    }
}

/// The OpenCode prompt split as (base/OpenCode prompt, agent instructions + configured prompt).
fn system_prompt_parts(svc: &SessionService, agent: &str, directory: &Path) -> (String, String) {
    let configured = configured_agent_prompt(svc, agent);
    // Chat is plain conversation: no OpenCode coding prompt and no tool instructions. An explicit user
    // `agents.chat.prompt` override is still honored.
    if agent == crate::agents::CHAT {
        return (String::new(), configured.unwrap_or_default());
    }
    let mode = if agent == "plan" {
        "You are in plan mode: inspect the workspace and propose a clear plan. Do not modify files or run commands that change the workspace."
    } else if agent == crate::agents::SWARM {
        "You are in Swarm mode: you have the build tools and should orchestrate non-trivial work through subagents."
    } else {
        "Use the available tools to inspect the workspace, run commands, and make changes. Prefer precise, minimal edits."
    };
    let mut base = format!(
        "You are ReallyOpenCode, an expert coding agent working in {}.\n{mode}\nWhen finished, respond concisely.",
        directory.display()
    );
    if let Some(ssh) = svc.ssh.as_ref() {
        base.push_str(&format!(
            "\nThe active device is {} over a persistent SSH connection (remote root {}). File, search and shell tools run remotely on that device; paths are relative to that directory.",
            ssh.config().name,
            ssh.config().root
        ));
    }
    let mut agent_instructions = String::new();
    if let Some(extra) = crate::agents::builtin_prompt(agent) {
        agent_instructions.push_str(extra);
    }
    if let Some(extra) = configured {
        if !agent_instructions.is_empty() {
            agent_instructions.push_str("\n\n");
        }
        agent_instructions.push_str(&extra);
    }
    (base, agent_instructions)
}

fn system_prompt(svc: &SessionService, agent: &str, directory: &Path) -> String {
    let (base, agent) = system_prompt_parts(svc, agent, directory);
    join_prompt(&base, &agent)
}

fn system_prompt_with_menu(
    svc: &SessionService,
    agent: &str,
    directory: &Path,
    params: &ModelMenuParams,
) -> String {
    let (mut base, mut agent_prompt) = system_prompt_parts(svc, agent, directory);
    for (custom, position) in &params.prompts {
        let custom = custom.trim();
        if custom.is_empty() {
            continue;
        }
        match position {
            PromptPosition::Before => base = join_prompt(custom, &base),
            PromptPosition::Middle => base = join_prompt(&base, custom),
            PromptPosition::After => agent_prompt = join_prompt(&agent_prompt, custom),
            PromptPosition::Replace => {
                base = custom.to_string();
                agent_prompt.clear();
            }
        }
    }
    join_prompt(&base, &agent_prompt)
}

fn tool_definitions(svc: &SessionService, agent: &str, session_id: &str) -> Vec<opencode_ai::ToolDefinition> {
    // Chat has no tools: nothing is advertised and `execute_tool_call` also refuses any stray call.
    if agent == crate::agents::CHAT {
        return Vec::new();
    }
    let has_images = svc.providers.has_image_models();
    if agent != "plan" {
        return svc
            .tools
            .definitions(None)
            .into_iter()
            .filter(|tool| tool.name != "generate_image" || has_images)
            .filter(|tool| tool.name != "agent_message" || svc.mailbox.available(session_id))
            .filter(|tool| svc.ssh.is_none() || tool.name != "patch")
            .collect();
    }
    const READ_ONLY: [&str; 7] = ["read", "grep", "glob", "list", "webfetch", "websearch", "context"];
    let allowed: Vec<String> = svc
        .tools
        .names()
        .into_iter()
        .filter(|name| READ_ONLY.contains(&name.as_str()))
        .collect();
    svc.tools.definitions(Some(&allowed))
}

/// The read-only snapshot the `context` tool returns: where this agent runs, what it can call, and how full its window is.
fn context_snapshot(
    svc: &SessionService,
    session_id: &str,
    agent: &str,
    directory: &Path,
    message_id: &str,
    call_id: &str,
) -> Value {
    let session = svc.db.get_session(session_id).ok().flatten().unwrap_or(Value::Null);
    let (provider_id, model_id) = session_model(svc, &session);
    let model = svc.providers.resolve_model(&provider_id, &model_id).ok();
    let limits = model.as_ref().and_then(|model| model.limits());
    let context_limit = limits.and_then(|limits| limits.context).filter(|limit| *limit > 0);
    let output_limit = limits.and_then(|limits| limits.output);
    let messages = svc.db.list_messages(session_id).unwrap_or_default();
    let estimated_tokens = compaction::estimate_context_tokens(&messages);
    let used_percent = context_limit.map(|limit| {
        let percent = (estimated_tokens as f64 / limit as f64) * 100.0;
        (percent * 10.0).round() / 10.0
    });
    let remaining_tokens = context_limit.map(|limit| (limit as i64 - estimated_tokens as i64).max(0));
    let directory_text = directory.to_string_lossy().into_owned();
    let tools: Vec<String> = tool_definitions(svc, agent, session_id).into_iter().map(|tool| tool.name).collect();
    let routes: serde_json::Map<String, Value> = tools
        .iter()
        .map(|tool| {
            let route = if matches!(tool.as_str(), "context" | "agent_message") {
                json!({ "location": "server" })
            } else if let Some(ssh) = svc
                .ssh
                .as_ref()
                .filter(|_| crate::ssh_device::handles_tool(tool))
            {
                json!({
                    "location": "ssh",
                    "device": ssh.config().name,
                    "target": ssh.label(),
                    "remoteRoot": ssh.config().root,
                })
            } else {
                match svc.workers.route(&directory_text, tool) {
                    Route::Local => json!({ "location": "server" }),
                    Route::Worker(target) => json!({
                        "location": "worker",
                        "workerID": target.worker_id,
                        "workerName": target.name,
                        "remoteRoot": target.remote_root,
                    }),
                    Route::Unavailable { message } => json!({ "location": "unavailable", "message": message }),
                }
            };
            (tool.clone(), route)
        })
        .collect();
    let routed_to_worker = routes.values().any(|route| route.get("location") == Some(&json!("worker")));
    let routed_to_ssh = routes.values().any(|route| route.get("location") == Some(&json!("ssh")));
    let default_location = if routed_to_ssh {
        "ssh"
    } else if routed_to_worker {
        "mixed"
    } else {
        "server"
    };
    json!({
        "session": {
            "id": session_id,
            "title": session.get("title").cloned().unwrap_or(Value::Null),
            "parentID": session.get("parentID").cloned().unwrap_or(Value::Null),
            "agent": agent,
            "directory": directory_text,
            "messageID": message_id,
            "callID": call_id,
        },
        "model": {
            "providerID": provider_id,
            "id": model_id,
            "contextLimit": context_limit,
            "outputLimit": output_limit,
        },
        "context": {
            "estimatedTokens": estimated_tokens,
            "limit": context_limit,
            "remainingTokens": remaining_tokens,
            "usedPercent": used_percent,
            "messageCount": messages.len(),
            "method": "local estimate (characters / 4 plus per-message overhead)",
        },
        "tools": tools,
        "execution": {
            "default": default_location,
            "server": {
                "platform": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "pid": std::process::id(),
            },
            "routes": routes,
            "note": "Each tool call runs where its route says. File paths in arguments refer to the session directory on that machine.",
        },
    })
}

/// Best-effort permission resource for a tool call: a path, command, URL, or the compact input.
fn permission_resource(name: &str, input: &Value) -> String {
    let pick = |keys: &[&str]| -> Option<String> {
        keys.iter()
            .find_map(|key| input.get(*key).and_then(Value::as_str))
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let specific = match name {
        "read" | "write" | "edit" | "list" => pick(&["path", "filePath", "file"]),
        // grep/glob authorize the search pattern, not the search path.
        "grep" | "glob" => pick(&["pattern"]),
        "bash" | "shell" => pick(&["command"]),
        "webfetch" => pick(&["url"]),
        "subagent" | "task" => pick(&["agent"]),
        "agent_message" => pick(&["sessionID"]),
        _ => None,
    };
    specific.unwrap_or_else(|| {
        if input.is_object() {
            input.to_string()
        } else {
            name.to_string()
        }
    })
}

fn lexical_clean(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// For path-based tools, return the requested path when it resolves outside the session directory.
fn external_directory_resource(name: &str, input: &Value, directory: &Path) -> Option<String> {
    let raw = match name {
        "read" | "write" | "edit" | "patch" | "list" => input
            .get("path")
            .or_else(|| input.get("filePath"))
            .or_else(|| input.get("file"))
            .and_then(Value::as_str),
        "grep" | "glob" => input.get("path").and_then(Value::as_str),
        _ => None,
    }?;
    if raw.trim().is_empty() {
        return None;
    }
    let directory_abs = if directory.is_absolute() {
        directory.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(directory))
            .unwrap_or_else(|_| directory.to_path_buf())
    };
    let directory_clean = std::fs::canonicalize(&directory_abs)
        .map(|path| lexical_clean(&crate::util::clean_path(path)))
        .unwrap_or_else(|_| lexical_clean(&crate::util::clean_path(directory_abs.clone())));
    let raw_path = Path::new(raw);
    let resolved = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        directory_abs.join(raw_path)
    };
    let resolved_clean = std::fs::canonicalize(&resolved)
        .map(|path| lexical_clean(&crate::util::clean_path(path)))
        .unwrap_or_else(|_| lexical_clean(&crate::util::clean_path(resolved)));
    if resolved_clean.starts_with(&directory_clean) {
        return None;
    }
    Some(raw.to_string())
}

/// Index of the latest completed compaction with a usable summary, if any.
fn compaction_boundary(stored: &[Value]) -> Option<usize> {
    stored.iter().rposition(|message| {
        message.get("type").and_then(Value::as_str) == Some("compaction")
            && message.get("status").and_then(Value::as_str) == Some("completed")
            && message
                .get("summary")
                .and_then(Value::as_str)
                .is_some_and(|summary| !summary.trim().is_empty())
    })
}

/// Build the model-visible history, applying the latest completed compaction when present.
fn request_history(stored: &[Value]) -> Vec<Message> {
    let Some(index) = compaction_boundary(stored) else {
        return history_to_messages(stored);
    };
    let summary = stored[index]
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let mut out = vec![Message::user(format!(
        "[Summary of earlier conversation]\n{summary}"
    ))];
    out.extend(history_to_messages(&stored[index + 1..]));
    out
}

/// Convert stored wire messages into `opencode-ai` model messages.
fn history_to_messages(stored: &[Value]) -> Vec<Message> {
    let mut out = Vec::new();
    for message in stored {
        let kind = message
            .get("type")
            .and_then(Value::as_str)
            .or_else(|| message.get("role").and_then(Value::as_str))
            .unwrap_or("");
        match kind {
            "user" | "synthetic" => {
                let text = message
                    .get("text")
                    .and_then(Value::as_str)
                    .or_else(|| message.pointer("/payload/text").and_then(Value::as_str))
                    .unwrap_or("");
                if !text.is_empty() {
                    out.push(Message::user(text));
                }
            }
            "assistant" => {
                let mut parts: Vec<AssistantContentPart> = Vec::new();
                let mut results: Vec<ToolResultPart> = Vec::new();
                let items = content_items(message);
                // Edited/fake assistant messages may carry plain inline text without a content array.
                if items.is_empty() {
                    let inline = message
                        .get("text")
                        .and_then(Value::as_str)
                        .or_else(|| message.get("content").and_then(Value::as_str));
                    if let Some(text) = inline.filter(|text| !text.is_empty()) {
                        parts.push(AssistantContentPart::Text(TextPart::new(text)));
                    }
                }
                for item in items {
                    match item.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(text) = item
                                .get("text")
                                .and_then(Value::as_str)
                                .filter(|text| !text.is_empty())
                            {
                                parts.push(AssistantContentPart::Text(TextPart::new(text)));
                            }
                        }
                        Some("reasoning") => {
                            // Edited/fake thinking is real assistant reasoning for every model adapter.
                            if let Some(text) = item
                                .get("text")
                                .and_then(Value::as_str)
                                .filter(|text| !text.is_empty())
                            {
                                let mut part = ReasoningPart::new(text);
                                if let Some(native) = item
                                    .get("native")
                                    .and_then(|value| {
                                        serde_json::from_value::<opencode_ai::NativeMetadata>(
                                            value.clone(),
                                        )
                                        .ok()
                                    })
                                {
                                    part = part.native(native);
                                }
                                if let Some(encrypted) = item
                                    .get("encrypted")
                                    .and_then(Value::as_str)
                                    .filter(|text| !text.is_empty())
                                {
                                    part = part.encrypted(encrypted);
                                }
                                parts.push(AssistantContentPart::Reasoning(part));
                            }
                        }
                        Some("tool") => {
                            let Some(id) = item.get("id").and_then(Value::as_str) else {
                                continue;
                            };
                            let name = item.get("name").and_then(Value::as_str).unwrap_or("tool");
                            let state = item.get("state").cloned().unwrap_or(Value::Null);
                            let status = state.get("status").and_then(Value::as_str).unwrap_or("");
                            let input = state
                                .get("input")
                                .filter(|value| value.is_object())
                                .cloned()
                                .unwrap_or_else(|| json!({}));
                            match status {
                                "completed" => {
                                    let content = tool_content_text(&state);
                                    parts.push(AssistantContentPart::ToolCall(ToolCallPart::new(
                                        id, name, input,
                                    )));
                                    results.push(ToolResultPart::new(
                                        id,
                                        name,
                                        ToolResultValue::text(content),
                                    ));
                                }
                                "error" => {
                                    let error = tool_error_message(&state);
                                    parts.push(AssistantContentPart::ToolCall(ToolCallPart::new(
                                        id, name, input,
                                    )));
                                    results.push(ToolResultPart::new(
                                        id,
                                        name,
                                        ToolResultValue::error(error),
                                    ));
                                }
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    out.push(Message::assistant_parts(parts));
                    for result in results {
                        out.push(Message::tool(result));
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn finish_reason_str(reason: FinishReason) -> &'static str {
    match reason {
        FinishReason::Stop => "stop",
        FinishReason::Length => "length",
        FinishReason::ToolCalls => "tool-calls",
        FinishReason::ContentFilter => "content-filter",
        FinishReason::Error => "error",
        FinishReason::Unknown => "unknown",
    }
}

/// Map provider usage to the wire token shape OpenCode clients expect: `input` is the non-cached input (fresh
/// tokens), cache reads and writes are stored separately, `output` excludes reasoning, and `contextTokens` adjusts
/// the prompt breakdown to the provider's reported full context size. Keeping `input` inclusive of cache made the
/// context meter count every cached prompt twice.
fn usage_tokens(usage: Option<&Usage>) -> Value {
    let Some(usage) = usage else {
        return json!({
            "input": 0.0,
            "output": 0.0,
            "reasoning": 0.0,
            "cache": { "read": 0.0, "write": 0.0 }
        });
    };
    let mut cache_read = usage.cache_read_input_tokens.unwrap_or(0);
    let mut cache_write = usage.cache_write_input_tokens.unwrap_or(0);
    let mut input = usage.non_cached_input_tokens.unwrap_or_else(|| {
        usage
            .input_tokens
            .unwrap_or(0)
            .saturating_sub(cache_read.saturating_add(cache_write))
    });
    if let Some(context) = usage.context_tokens {
        let prompt = input
            .saturating_add(cache_read)
            .saturating_add(cache_write);
        if context > prompt {
            input = input.saturating_add(context - prompt);
        } else if context < prompt && prompt > 0 {
            let ratio = context as f64 / prompt as f64;
            let read = (cache_read as f64 * ratio).round() as u64;
            let write = ((cache_write as f64 * ratio).round() as u64).min(context.saturating_sub(read));
            cache_read = read.min(context);
            cache_write = write;
            input = context.saturating_sub(cache_read.saturating_add(cache_write));
        }
    }
    let output = usage.visible_output_tokens();
    let reasoning = usage.reasoning_tokens.unwrap_or(0);
    json!({
        "input": input as f64,
        "output": output as f64,
        "reasoning": reasoning as f64,
        "cache": {
            "read": cache_read as f64,
            "write": cache_write as f64,
        }
    })
}

fn structured_error(error_type: &str, message: impl Into<String>) -> Value {
    json!({ "type": error_type, "message": message.into() })
}

fn object_or_wrapped(input: &Value) -> Value {
    if input.is_object() {
        input.clone()
    } else {
        json!({ "value": input })
    }
}

fn tool_content_text(state: &Value) -> String {
    let Some(items) = state.get("content").and_then(Value::as_array) else {
        return String::new();
    };
    let parts: Vec<&str> = items
        .iter()
        .filter_map(|item| match item.get("type").and_then(Value::as_str) {
            Some("text") => item.get("text").and_then(Value::as_str),
            _ => None,
        })
        .collect();
    parts.join("\n")
}

fn tool_error_message(state: &Value) -> String {
    state
        .pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| state.get("error").and_then(Value::as_str))
        .unwrap_or("Tool failed")
        .to_string()
}

fn content_items(message: &Value) -> &[Value] {
    message
        .get("content")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn push_content(message: &mut Value, item: Value) {
    if let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) {
        content.push(item);
    }
}

fn count_content(message: &Value, kind: &str) -> i64 {
    content_items(message)
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some(kind))
        .count() as i64
}

fn content_index(message: &Value, kind: &str, ordinal: i64) -> Option<usize> {
    let ordinal = usize::try_from(ordinal).ok()?;
    content_items(message)
        .iter()
        .enumerate()
        .filter(|(_, item)| item.get("type").and_then(Value::as_str) == Some(kind))
        .nth(ordinal)
        .map(|(idx, _)| idx)
}

fn tool_index(message: &Value, id: &str) -> Option<usize> {
    content_items(message).iter().position(|item| {
        item.get("type").and_then(Value::as_str) == Some("tool")
            && item.get("id").and_then(Value::as_str) == Some(id)
    })
}

fn item_text(message: &Value, idx: usize) -> String {
    content_items(message)
        .get(idx)
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn append_item_text(message: &mut Value, idx: usize, delta: &str) {
    if let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) {
        if let Some(item) = content.get_mut(idx).and_then(Value::as_object_mut) {
            match item.get_mut("text") {
                Some(Value::String(text)) => text.push_str(delta),
                _ => {
                    item.insert("text".into(), Value::String(delta.to_owned()));
                }
            }
        }
    }
}

fn set_item_text(message: &mut Value, idx: usize, text: &str) {
    if let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) {
        if let Some(item) = content.get_mut(idx) {
            if let Some(obj) = item.as_object_mut() {
                obj.insert("text".into(), json!(text));
            }
        }
    }
}

fn append_streaming_input(message: &mut Value, idx: usize, delta: &str) {
    if let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) {
        if let Some(item) = content.get_mut(idx) {
            if item.pointer("/state/status").and_then(Value::as_str) == Some("streaming") {
                if let Some(state) = item.get_mut("state").and_then(Value::as_object_mut) {
                    match state.get_mut("input") {
                        Some(Value::String(input)) => input.push_str(delta),
                        _ => {
                            state.insert("input".into(), Value::String(delta.to_owned()));
                        }
                    }
                }
            }
        }
    }
}

fn set_streaming_input(message: &mut Value, idx: usize, raw: &str) {
    if let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) {
        if let Some(item) = content.get_mut(idx) {
            if item.pointer("/state/status").and_then(Value::as_str) == Some("streaming") {
                if let Some(state) = item.get_mut("state").and_then(Value::as_object_mut) {
                    match state.get_mut("input") {
                        Some(Value::String(input)) => {
                            input.clear();
                            input.push_str(raw);
                        }
                        _ => {
                            state.insert("input".into(), Value::String(raw.to_owned()));
                        }
                    }
                }
            }
        }
    }
}

fn set_tool_state(message: &mut Value, idx: usize, state: Value) {
    if let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) {
        if let Some(item) = content.get_mut(idx) {
            if let Some(obj) = item.as_object_mut() {
                obj.insert("state".into(), state);
            }
        }
    }
}

fn set_tool_executed(message: &mut Value, idx: usize, executed: bool) {
    if let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) {
        if let Some(item) = content.get_mut(idx) {
            if let Some(obj) = item.as_object_mut() {
                obj.insert("executed".into(), json!(executed));
            }
        }
    }
}

fn set_item_time(message: &mut Value, idx: usize, key: &str, value: f64) {
    if let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) {
        if let Some(item) = content.get_mut(idx) {
            if let Some(obj) = item.as_object_mut() {
                let time = obj.entry("time").or_insert_with(|| json!({}));
                if !time.is_object() {
                    *time = json!({});
                }
                if let Some(time) = time.as_object_mut() {
                    time.insert(key.to_string(), json!(value));
                }
            }
        }
    }
}

fn set_time(message: &mut Value, key: &str, value: f64) {
    if let Some(obj) = message.as_object_mut() {
        let time = obj.entry("time").or_insert_with(|| json!({}));
        if !time.is_object() {
            *time = json!({});
        }
        if let Some(time) = time.as_object_mut() {
            time.insert(key.to_string(), json!(value));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigService;
    use crate::permission::PermissionService;
    use crate::providers::Providers;
    use crate::store::Store;

    fn agent_service(contents: Option<&str>) -> (SessionService, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        if let Some(contents) = contents {
            std::fs::write(dir.path().join("opencode.json"), contents).unwrap();
        }
        let store = Store::open_memory().unwrap();
        let config = ConfigService::load(dir.path()).unwrap();
        let events = EventBus::new();
        let providers = Providers::new(config.clone());
        let tools = ToolRegistry::with_builtins();
        let permissions = PermissionService::new(config.clone(), events.clone());
        let svc = SessionService::new(store, config, events, providers, tools, permissions);
        (svc, dir)
    }

    #[test]
    fn chat_and_swarm_agents_shape_prompts_and_tools() {
        let (svc, _dir) = agent_service(None);
        let working = Path::new("/work");
        // Chat: no OpenCode system prompt and no tools.
        assert_eq!(system_prompt(&svc, "chat", working), "");
        assert!(tool_definitions(&svc, "chat", "ses_test").is_empty());
        // Swarm: build's tool set with orchestration instructions.
        let names = |agent: &str| {
            tool_definitions(&svc, agent, "ses_test")
                .into_iter()
                .map(|tool| tool.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(names("swarm"), names("build"));
        assert!(!names("swarm").is_empty());
        let prompt = system_prompt(&svc, "swarm", working);
        assert!(prompt.contains("Swarm mode"), "{prompt}");
        assert!(prompt.contains("subagent"), "{prompt}");
        assert!(prompt.contains("how many to use"), "{prompt}");
        // Built-in catalog: both are visible primary agents; swarm carries its instructions, chat denies tools.
        let agents = crate::api::handlers::builtin_agents_for_config(&svc.config);
        let find = |id: &str| {
            agents
                .iter()
                .find(|agent| agent["id"] == id)
                .unwrap_or_else(|| panic!("missing agent {id}"))
        };
        let swarm = find("swarm");
        assert_eq!(swarm["mode"], json!("primary"));
        assert_eq!(swarm["hidden"], json!(false));
        assert_eq!(swarm["system"], json!(crate::agents::SWARM_INSTRUCTIONS));
        let chat = find("chat");
        assert_eq!(chat["mode"], json!("primary"));
        assert_eq!(chat["hidden"], json!(false));
        assert_eq!(chat["permissions"][0]["effect"], json!("deny"));
        // A user `agents.chat.prompt` override is honored, still without tools.
        let (custom, _dir2) = agent_service(Some(r#"{"agents":{"chat":{"prompt":"Be brief."}}}"#));
        assert_eq!(system_prompt(&custom, "chat", working), "Be brief.");
        assert!(tool_definitions(&custom, "chat", "ses_test").is_empty());
    }

    #[test]
    fn variant_reasoning_effort_maps_and_clamps_for_apix() {
        let apix = Some("https://apixx.playersito.cat/v1");
        assert_eq!(
            reasoning_effort_for("low", apix).map(|effort| effort.as_str().to_owned()),
            Some("low".to_string())
        );
        assert_eq!(
            reasoning_effort_for("max", apix).map(|effort| effort.as_str().to_owned()),
            Some("high".to_string())
        );
        assert_eq!(
            reasoning_effort_for("xhigh", apix).map(|effort| effort.as_str().to_owned()),
            Some("high".to_string())
        );
        assert_eq!(
            reasoning_effort_for("minimal", apix).map(|effort| effort.as_str().to_owned()),
            Some("low".to_string())
        );
        assert_eq!(
            reasoning_effort_for("max", Some("https://api.example.com/v1"))
                .map(|effort| effort.as_str().to_owned()),
            Some("max".to_string())
        );
        assert_eq!(reasoning_effort_for("default", apix), None);
    }

    #[test]
    fn finish_reasons_map_to_wire_strings() {
        assert_eq!(finish_reason_str(FinishReason::Stop), "stop");
        assert_eq!(finish_reason_str(FinishReason::Length), "length");
        assert_eq!(finish_reason_str(FinishReason::ToolCalls), "tool-calls");
        assert_eq!(
            finish_reason_str(FinishReason::ContentFilter),
            "content-filter"
        );
        assert_eq!(finish_reason_str(FinishReason::Error), "error");
        assert_eq!(finish_reason_str(FinishReason::Unknown), "unknown");
    }

    #[test]
    fn history_converts_user_assistant_text_and_tools() {
        let stored = vec![
            json!({ "id": "u1", "type": "user", "text": "hello", "time": { "created": 1.0 } }),
            json!({
                "id": "a1",
                "type": "assistant",
                "content": [
                    { "type": "text", "text": "thinking out loud" },
                    { "type": "reasoning", "text": "hidden" },
                    { "type": "tool", "id": "call_1", "name": "read",
                      "state": { "status": "completed", "input": { "path": "a.txt" },
                                 "content": [{ "type": "text", "text": "file body" }] },
                      "time": { "created": 2.0 } },
                    { "type": "tool", "id": "call_2", "name": "bash",
                      "state": { "status": "error", "input": { "command": "false" },
                                 "error": { "type": "tool.execution", "message": "boom" } },
                      "time": { "created": 3.0 } },
                    { "type": "tool", "id": "call_3", "name": "read",
                      "state": { "status": "running", "input": { "path": "b.txt" }, "metadata": {} },
                      "time": { "created": 4.0 } }
                ]
            }),
            json!({ "id": "s1", "type": "synthetic", "text": "summary" }),
            json!({ "id": "x1", "type": "agent-switched", "agent": "plan" }),
        ];

        let messages = history_to_messages(&stored);
        assert_eq!(messages.len(), 5);
        assert!(matches!(messages[0], Message::User(_)));
        assert_eq!(messages[0].text(), "hello");
        match &messages[1] {
            Message::Assistant(assistant) => {
                assert_eq!(assistant.content.len(), 4);
                assert!(matches!(
                    assistant.content[0],
                    AssistantContentPart::Text(_)
                ));
                assert!(matches!(
                    assistant.content[1],
                    AssistantContentPart::Reasoning(_)
                ));
                assert!(matches!(
                    assistant.content[2],
                    AssistantContentPart::ToolCall(_)
                ));
                assert!(matches!(
                    assistant.content[3],
                    AssistantContentPart::ToolCall(_)
                ));
            }
            other => panic!("expected assistant message, got {other:?}"),
        }
        match &messages[2] {
            Message::Tool(tool) => {
                assert_eq!(tool.content.len(), 1);
                assert_eq!(tool.content[0].result, ToolResultValue::text("file body"));
            }
            other => panic!("expected tool message, got {other:?}"),
        }
        match &messages[3] {
            Message::Tool(tool) => {
                assert_eq!(tool.content[0].result, ToolResultValue::error("boom"));
            }
            other => panic!("expected tool message, got {other:?}"),
        }
        assert_eq!(messages[4].text(), "summary");
    }

    #[test]
    fn history_reads_edited_assistant_inline_text_and_reasoning() {
        let stored = vec![
            json!({ "id": "a1", "type": "assistant", "text": "edited plain text" }),
            json!({
                "id": "a2",
                "type": "assistant",
                "content": [
                    { "type": "reasoning", "text": "edited thinking" },
                    { "type": "text", "text": "edited rich text" }
                ]
            }),
        ];
        let messages = history_to_messages(&stored);
        assert_eq!(messages.len(), 2);
        match &messages[0] {
            Message::Assistant(assistant) => {
                assert_eq!(assistant.content.len(), 1);
                match &assistant.content[0] {
                    AssistantContentPart::Text(part) => assert_eq!(part.text, "edited plain text"),
                    other => panic!("expected text part, got {other:?}"),
                }
            }
            other => panic!("expected assistant message, got {other:?}"),
        }
        match &messages[1] {
            Message::Assistant(assistant) => {
                assert_eq!(assistant.content.len(), 2);
                match &assistant.content[0] {
                    AssistantContentPart::Reasoning(part) => {
                        assert_eq!(part.text, "edited thinking")
                    }
                    other => panic!("expected reasoning part, got {other:?}"),
                }
                match &assistant.content[1] {
                    AssistantContentPart::Text(part) => assert_eq!(part.text, "edited rich text"),
                    other => panic!("expected text part, got {other:?}"),
                }
            }
            other => panic!("expected assistant message, got {other:?}"),
        }
    }

    #[test]
    fn request_history_applies_latest_completed_compaction() {
        let stored = vec![
            json!({ "id": "u1", "type": "user", "text": "old request" }),
            json!({ "id": "a1", "type": "assistant", "content": [{ "type": "text", "text": "old reply" }] }),
            json!({
                "id": "c1",
                "type": "compaction",
                "status": "completed",
                "summary": "older summary",
                "time": { "created": 1.0 }
            }),
            json!({ "id": "u2", "type": "user", "text": "middle message" }),
            json!({
                "id": "c2",
                "type": "compaction",
                "status": "failed",
                "error": { "type": "provider", "message": "boom" },
                "time": { "created": 2.0 }
            }),
            json!({ "id": "u3", "type": "user", "text": "latest question" }),
        ];

        let messages = request_history(&stored);
        // Summary, then every message after the completed compaction boundary: the failed compaction neither
        // applies a summary nor drops the messages around it.
        assert_eq!(messages.len(), 3);
        assert!(matches!(messages[0], Message::User(_)));
        assert!(
            messages[0]
                .text()
                .contains("[Summary of earlier conversation]\nolder summary")
        );
        assert_eq!(messages[1].text(), "middle message");
        assert_eq!(messages[2].text(), "latest question");
        assert!(
            !messages
                .iter()
                .any(|message| message.text().contains("old request"))
        );
    }

    #[tokio::test]
    async fn pause_and_live_edit_apply_during_a_real_mock_provider_run() {
        use axum::{Router, body::Body, routing::post};
        use bytes::Bytes;
        use futures_util::{StreamExt, stream};
        use std::sync::Arc;

        let first = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello \"},\"finish_reason\":null}]}\n\n".to_owned();
        let second = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"world\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_owned();
        let gate = Arc::new(tokio::sync::Notify::new());
        let gate_for_route = gate.clone();
        let route = post(move || {
            let first = first.clone();
            let second = second.clone();
            let gate = gate_for_route.clone();
            async move {
                let first_chunk = stream::once(async move { Ok::<_, std::io::Error>(Bytes::from(first)) });
                let second_chunk = stream::once(async move {
                    gate.notified().await;
                    Ok::<_, std::io::Error>(Bytes::from(second))
                });
                axum::response::Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(Body::from_stream(first_chunk.chain(second_chunk)))
                    .unwrap()
            }
        });
        let app = Router::new().route("/v1/chat/completions", route);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let config = format!(
            r#"{{
                "provider": {{
                    "myllm": {{
                        "api": "openai-compatible",
                        "options": {{ "baseURL": "http://{addr}/v1", "apiKey": "test-key" }},
                        "models": {{ "m": {{ "name": "Mock", "limit": {{ "context": 8000, "output": 1024 }} }} }}
                    }}
                }}
            }}"#
        );
        let (svc, _dir) = agent_service(Some(&config));
        svc.db
            .upsert_session(&json!({
                "id": "s",
                "agent": "chat",
                "model": {"providerID": "myllm", "id": "m"},
                "location": {"directory": _dir.path()}
            }))
            .unwrap();
        svc.db
            .insert_message("s", &json!({"id": "u1", "type": "user", "text": "hi"}))
            .unwrap();
        crate::runner::start(svc.clone(), "s".to_owned());
        let mut assistant_id: Option<String> = None;
        for _ in 0..160 {
            let messages = svc.db.list_messages("s").unwrap_or_default();
            if let Some(found) = messages.iter().find(|message| {
                message["type"] == "assistant"
                    && message["content"]
                        .as_array()
                        .is_some_and(|items| items.iter().any(|item| item["text"].as_str().is_some_and(|text| !text.is_empty())))
            }) {
                assistant_id = found["id"].as_str().map(str::to_owned);
                if assistant_id.is_some() {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let assistant_id = assistant_id.expect("first streamed chunk persisted");
        svc.pause_session("s").unwrap();
        svc.live_edit_message("s", &assistant_id, &json!({"type": "text", "ordinal": 0, "text": "EDITED "}))
            .unwrap();
        svc.resume_session("s").unwrap();
        gate.notify_one();
        for _ in 0..160 {
            if !svc.is_active("s") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let messages = svc.db.list_messages("s").unwrap();
        let assistant = messages.iter().find(|message| message["id"] == assistant_id.as_str()).expect("assistant");
        let joined = assistant["content"]
            .as_array()
            .map(|items| items.iter().filter_map(|item| item["text"].as_str()).collect::<String>())
            .unwrap_or_default();
        assert_eq!(joined, "EDITED world", "live edit + resume mismatch: {joined:?} assistant={assistant}");
        server.abort();
    }

    #[tokio::test]
    async fn queued_live_edit_applies_to_current_assistant_and_pause_flags_round_trip() {
        let (svc, _dir) = agent_service(None);
        svc.db.upsert_session(&json!({"id": "s"})).unwrap();
        let mut assistant = json!({"id": "m", "type": "assistant", "content": [{"type": "reasoning", "text": "old"}]});
        queue_live_edit("s", "m", "reasoning", 0, "new");
        assert!(apply_live_edits(&svc, "s", "m", &mut assistant));
        assert_eq!(assistant["content"][0]["text"], "new");
        assert!(!apply_live_edits(&svc, "s", "m", &mut assistant));
        pause_stream("s");
        assert!(stream_paused("s"));
        resume_stream("s");
        assert!(!stream_paused("s"));
    }

    #[test]
    fn apply_part_text_updates_reasoning_and_text_parts() {
        let mut assistant = json!({"content": [{"type": "reasoning", "text": "old thought"}, {"type": "text", "text": "answer"}]});
        assert!(apply_part_text(&mut assistant, "reasoning", 0, "new thought"));
        assert_eq!(assistant["content"][0]["text"], "new thought");
        assert!(!apply_part_text(&mut assistant, "reasoning", 0, "new thought"));
        assert!(apply_part_text(&mut assistant, "reasoning", 1, "second thought"));
        assert_eq!(assistant["content"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn request_history_keeps_trailing_assistant_for_prefill() {
        let stored = vec![
            json!({"id": "u1", "type": "user", "text": "Start a story"}),
            json!({"id": "a1", "type": "assistant", "content": [{"type": "text", "text": "Once upon a time"}]}),
        ];
        let messages = request_history(&stored);
        assert_eq!(messages.len(), 2);
        assert!(matches!(messages.first(), Some(Message::User(_))));
        assert!(matches!(messages.last(), Some(Message::Assistant(_))), "prefill must end with the edited assistant message");
    }

    #[test]
    fn request_history_without_compaction_matches_full_history() {
        let stored = vec![
            json!({ "id": "u1", "type": "user", "text": "hello" }),
            json!({
                "id": "c1",
                "type": "compaction",
                "status": "completed",
                "summary": "",
                "time": { "created": 1.0 }
            }),
            json!({ "id": "u2", "type": "user", "text": "again" }),
        ];
        let messages = request_history(&stored);
        assert_eq!(messages, history_to_messages(&stored));
        assert_eq!(messages.len(), 2);
    }

    #[test]
    fn permission_resource_prefers_tool_specific_fields() {
        assert_eq!(
            permission_resource("read", &json!({ "path": "src/lib.rs" })),
            "src/lib.rs"
        );
        assert_eq!(
            permission_resource("bash", &json!({ "command": "cargo test" })),
            "cargo test"
        );
        assert_eq!(
            permission_resource("webfetch", &json!({ "url": "https://example.com" })),
            "https://example.com"
        );
        assert_eq!(
            permission_resource("grep", &json!({ "pattern": "TODO" })),
            "TODO"
        );
        assert_eq!(
            permission_resource("subagent", &json!({ "agent": "general", "prompt": "x" })),
            "general"
        );
        assert_eq!(permission_resource("custom", &json!({})), "{}");
    }

    #[test]
    fn tool_helpers_read_state_fields() {
        let completed = json!({
            "status": "completed",
            "content": [
                { "type": "text", "text": "one" },
                { "type": "file", "uri": "x" },
                { "type": "text", "text": "two" }
            ]
        });
        assert_eq!(tool_content_text(&completed), "one\ntwo");
        let failed = json!({ "status": "error", "error": { "message": "nope" } });
        assert_eq!(tool_error_message(&failed), "nope");
        assert_eq!(tool_error_message(&json!({})), "Tool failed");
    }

    #[test]
    fn usage_maps_to_token_shape_without_double_counting_cache() {
        // Inclusive totals: fresh 6 + cache read 3 + cache write 1 = input 10; output 5 includes reasoning 2.
        let usage = Usage {
            input_tokens: Some(10),
            non_cached_input_tokens: Some(6),
            output_tokens: Some(5),
            reasoning_tokens: Some(2),
            cache_read_input_tokens: Some(3),
            cache_write_input_tokens: Some(1),
            ..Usage::default()
        };
        let value = usage_tokens(Some(&usage));
        assert_eq!(value["input"], json!(6.0));
        assert_eq!(value["output"], json!(3.0));
        assert_eq!(value["reasoning"], json!(2.0));
        assert_eq!(value["cache"]["read"], json!(3.0));
        assert_eq!(value["cache"]["write"], json!(1.0));
        assert_eq!(usage_tokens(None)["input"], json!(0.0));
        // Without the breakdown, `input` excludes cached tokens instead of including them twice.
        let fallback = Usage {
            input_tokens: Some(10),
            cache_read_input_tokens: Some(3),
            cache_write_input_tokens: Some(1),
            ..Usage::default()
        };
        let value = usage_tokens(Some(&fallback));
        assert_eq!(value["input"], json!(6.0));
        // A distinct provider context size rescales the prompt breakdown to the full context.
        let context = Usage {
            input_tokens: Some(10),
            non_cached_input_tokens: Some(6),
            cache_read_input_tokens: Some(3),
            cache_write_input_tokens: Some(1),
            context_tokens: Some(20),
            ..Usage::default()
        };
        let value = usage_tokens(Some(&context));
        let total = value["input"].as_f64().unwrap()
            + value["cache"]["read"].as_f64().unwrap()
            + value["cache"]["write"].as_f64().unwrap();
        assert_eq!(total, 20.0);
    }

    fn worker_poll_request(root: &str, tools: &[&str], wait_ms: u64) -> crate::worker::PollRequest {
        crate::worker::PollRequest {
            worker_id: "pc-test".into(),
            name: Some("Test PC".into()),
            roots: vec![crate::worker::WorkerRoot {
                remote_root: root.into(),
            }],
            tools: tools.iter().map(|tool| tool.to_string()).collect(),
            wait_ms: Some(wait_ms),
            concurrency: Some(1),
            version: None,
            os: None,
            arch: None,
        }
    }

    fn test_ctx(directory: &Path) -> ToolContext {
        ToolContext {
            session_id: "ses_test".into(),
            agent: "build".into(),
            message_id: "msg_test".into(),
            call_id: "call_test".into(),
            directory: directory.to_path_buf(),
            environment: Vec::new(),
            snapshot: None,
        }
    }

    #[tokio::test]
    async fn worker_route_dispatches_matching_root_and_maps_result() {
        let registry = WorkerRegistry::new();
        let poller = registry.clone();
        let poll = tokio::spawn(async move {
            let call = poller
                .poll(worker_poll_request("/srv/pc/proj", &["read"], 5_000))
                .await
                .expect("poll")
                .expect("call");
            (poller, call)
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        let tools = ToolRegistry::with_builtins();
        let directory = PathBuf::from("/srv/pc/proj/src");
        let ctx = test_ctx(&directory);
        let runner_registry = registry.clone();
        let run = tokio::spawn(async move {
            execute_routed_tool(
                &runner_registry,
                &tools,
                &PathBuf::from("/srv/pc/proj/src"),
                "read",
                json!({"path": "main.rs"}),
                &ctx,
            )
            .await
        });
        let (poller, call) = poll.await.unwrap();
        assert_eq!(call.tool, "read");
        assert_eq!(call.directory, "/srv/pc/proj/src");
        assert_eq!(call.input["path"], "main.rs");
        poller
            .complete(crate::worker::ResultRequest {
                worker_id: "pc-test".into(),
                call_id: call.id,
                ok: true,
                output: Some("PC file contents".into()),
                error: None,
                metadata: Some(json!({"lines": 3})),
            })
            .expect("complete");
        let (content, metadata) = run.await.unwrap().expect("worker result");
        assert_eq!(content, "PC file contents");
        let metadata = metadata.expect("metadata");
        assert_eq!(metadata["workerID"], "pc-test");
        assert_eq!(metadata["remoteRoot"], "/srv/pc/proj");
        assert_eq!(metadata["lines"], 3);
    }

    #[tokio::test]
    async fn worker_route_reports_offline_unsupported_and_execution_errors() {
        let registry = WorkerRegistry::new();
        // Offline after a short poll that receives no call.
        registry
            .poll(worker_poll_request("/srv/offline", &["read"], 10))
            .await
            .unwrap();
        let tools = ToolRegistry::with_builtins();
        let directory = PathBuf::from("/srv/offline");
        let ctx = test_ctx(&directory);
        let (_, message, _) = execute_routed_tool(
            &registry,
            &tools,
            &directory,
            "read",
            json!({"path": "a"}),
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(message.contains("offline/unavailable"), "{message}");

        // Online worker that does not support `bash`.
        let poller = registry.clone();
        let poll = tokio::spawn(async move {
            let call = poller
                .poll(worker_poll_request("/srv/readonly", &["read"], 5_000))
                .await
                .unwrap()
                .expect("call");
            (poller, call)
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        let directory = PathBuf::from("/srv/readonly");
        let ctx = test_ctx(&directory);
        let (_, message, _) = execute_routed_tool(
            &registry,
            &tools,
            &directory,
            "bash",
            json!({"command": "echo hi"}),
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(message.contains("not supported"), "{message}");

        // A worker execution failure maps to a normal tool error.
        let runner_registry = registry.clone();
        let run = tokio::spawn(async move {
            execute_routed_tool(
                &runner_registry,
                &tools,
                &PathBuf::from("/srv/readonly"),
                "read",
                json!({"path": "missing"}),
                &ctx,
            )
            .await
        });
        let (poller, call) = poll.await.unwrap();
        poller
            .complete(crate::worker::ResultRequest {
                worker_id: "pc-test".into(),
                call_id: call.id,
                ok: false,
                output: None,
                error: Some("File not found: missing".into()),
                metadata: None,
            })
            .unwrap();
        let (error_type, message, executed) = run.await.unwrap().unwrap_err();
        assert_eq!(error_type, "worker.execution");
        assert_eq!(message, "File not found: missing");
        assert!(executed);
    }

    #[tokio::test]
    async fn no_worker_root_runs_local_tools() {
        let registry = WorkerRegistry::new();
        let tools = ToolRegistry::with_builtins();
        let dir = tempfile::tempdir().unwrap();
        let directory = dir.path().to_path_buf();
        let ctx = test_ctx(&directory);
        execute_routed_tool(
            &registry,
            &tools,
            &directory,
            "write",
            json!({"path": "local.txt", "content": "local"}),
            &ctx,
        )
        .await
        .unwrap();
        let (content, _) = execute_routed_tool(
            &registry,
            &tools,
            &directory,
            "read",
            json!({"path": "local.txt"}),
            &ctx,
        )
        .await
        .unwrap();
        assert!(content.contains("local"));
        assert_eq!(
            std::fs::read_to_string(directory.join("local.txt")).unwrap(),
            "local"
        );
    }

    #[test]
    fn retry_config_reads_settings_and_applies_bounds() {
        let (svc, _dir) = agent_service(None);
        let defaults = retry_config(&svc);
        assert!(defaults.enabled);
        assert_eq!(defaults.max_retries, 10);
        assert_eq!(defaults.base_delay_ms, 2_000);
        assert_eq!(defaults.max_delay_ms, 10_000);
        assert_eq!(defaults.timeout_retries, 3);
        assert_eq!(defaults.retry_after_max_ms, 900_000);

        let (custom, _dir2) = agent_service(Some(
            r#"{"reallyopencode":{"retry":{"enabled":false,"max_retries":99,"base_delay_ms":5000,"max_delay_ms":1000,"timeout_retries":1}}}"#,
        ));
        let retry = retry_config(&custom);
        assert!(!retry.enabled);
        assert_eq!(retry.max_retries, 50);
        assert_eq!(retry.base_delay_ms, 5_000);
        // The maximum delay never drops below the initial delay.
        assert_eq!(retry.max_delay_ms, 5_000);
        assert_eq!(retry.timeout_retries, 1);
    }

    #[test]
    fn model_menu_overrides_parameters_and_system_prompt() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("reallyopencode.json"),
            r#"{
                "model_menu": {
                    "global": {
                        "temperature": 0.7, "top_p": 0.9, "max_tokens": 2048,
                        "system_prompt": "Global rule", "system_position": "middle"
                    },
                    "models": {
                        "p/m": {
                            "temperature": 0.2,
                            "system_prompt": "Model rule", "system_position": "replace"
                        }
                    }
                }
            }"#,
        )
        .unwrap();
        let store = Store::open_memory().unwrap();
        let config = ConfigService::load(dir.path()).unwrap();
        let events = EventBus::new();
        let providers = Providers::new(config.clone());
        let tools = ToolRegistry::with_builtins();
        let permissions = PermissionService::new(config.clone(), events.clone());
        let svc = SessionService::new(store, config, events, providers, tools, permissions);
        let params = model_menu_params(&svc, "p", "m");
        assert_eq!(params.temperature, Some(0.2));
        assert_eq!(params.top_p, Some(0.9));
        assert_eq!(params.max_tokens, Some(2048));
        assert_eq!(params.prompts.len(), 2);
        assert_eq!(params.prompts[0], ("Global rule".to_owned(), PromptPosition::Middle));
        assert_eq!(params.prompts[1], ("Model rule".to_owned(), PromptPosition::Replace));
        let working = Path::new("/work");
        // Global middle inserts between the base prompt and agent instructions; model replace wins last.
        assert_eq!(system_prompt_with_menu(&svc, "build", working, &params), "Model rule");
        let middle = parse_model_menu_entry(&json!({
            "system_prompt": "Middle rule",
            "system_position": "middle"
        }));
        let prompt = system_prompt_with_menu(&svc, "build", working, &middle);
        assert!(
            prompt.contains("When finished, respond concisely.\n\nMiddle rule"),
            "{prompt}"
        );
        let before = parse_model_menu_entry(&json!({
            "system_prompt": "Before rule",
            "system_position": "before"
        }));
        assert!(system_prompt_with_menu(&svc, "build", working, &before).starts_with("Before rule\n\n"));
        let after = parse_model_menu_entry(&json!({
            "system_prompt": "After rule",
            "system_position": "after"
        }));
        assert!(system_prompt_with_menu(&svc, "build", working, &after).ends_with("\n\nAfter rule"));
        // Model-only temperature inherits the global values it does not set.
        let global_only = model_menu_params(&svc, "other", "model");
        assert_eq!(global_only.temperature, Some(0.7));
        assert_eq!(global_only.max_tokens, Some(2048));
    }

    #[test]
    fn title_helpers_follow_session_state_and_configuration() {
        assert!(title_is_untitled(&json!({ "title": "New session - 2026-12-30T00:00:00.000Z" })));
        assert!(title_is_untitled(&json!({ "title": "" })));
        assert!(!title_is_untitled(&json!({ "title": "Fix the parser" })));
        assert!(!title_is_untitled(&json!({
            "title": "New session - 2026-12-30T00:00:00.000Z",
            "parentID": "ses_parent"
        })));
        assert_eq!(
            parse_title_model(&json!("deepseek/deepseek-chat#low")),
            Some(("deepseek".to_owned(), "deepseek-chat".to_owned()))
        );
        assert_eq!(
            parse_title_model(&json!({ "providerID": "openai", "id": "gpt-4.1-mini" })),
            Some(("openai".to_owned(), "gpt-4.1-mini".to_owned()))
        );
        assert!(TITLE_PROMPT.contains("Reply with a title"));
        assert!(TITLE_PROMPT.contains("three to five words"));
        assert!(SUMMARY_PROMPT.contains("pull request description"));
    }
}
