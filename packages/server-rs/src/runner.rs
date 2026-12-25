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
    AssistantContentPart, FinishDetails, FinishReason, Message, Request, StreamEvent, TextPart,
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
    plan_compaction, should_auto_compact,
};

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
            let outcome = std::panic::AssertUnwindSafe(run(task_svc, task_id.clone()))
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
    let cleaned = settle_interrupted(svc, session_id, reason, interrupted_message(reason));
    if !cleaned {
        // An explicit stop must answer a client that still shows this session as running (a lost runner, a
        // restart, or a legacy chat), even when the native store holds nothing left to clean.
        emit_status(svc, session_id, "idle");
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
    cancel_pending_inbox(svc, session_id);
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
async fn run(svc: SessionService, session_id: String) {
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
    }
    emit_durable(
        &svc,
        &session_id,
        "session.execution.started",
        json!({ "sessionID": session_id }),
    );

    let session = match svc.db.get_session(&session_id) {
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

    let directory = session
        .pointer("/location/directory")
        .and_then(Value::as_str)
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| svc.config.directory());
    let agent = session
        .get("agent")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("build")
        .to_string();
    let (provider_id, model_id) = session_model(&svc, &session);
    let variant = session
        .pointer("/model/variant")
        .and_then(Value::as_str)
        .filter(|variant| !variant.is_empty() && *variant != "default")
        .map(str::to_string);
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

    let system = system_prompt(&svc, &agent, &directory);
    let tools = tool_definitions(&svc, &agent);

    let mut step = 0usize;
    let mut last_usage_input: Option<f64> = None;
    loop {
        if step >= MAX_STEPS {
            break;
        }
        step += 1;
        let _ = svc.db.heartbeat_claim(&session_id, now_ms());

        let mut compacted_manual = false;
        while let Some(input_id) = deliver_inbox(&svc, &session_id) {
            compacted_manual = true;
            run_compaction(
                &svc,
                &session_id,
                Some(input_id),
                "manual",
                &model,
                &model_ref,
            )
            .await;
        }

        let mut history = load_history(&svc, &session_id);
        let auto_compact = !compacted_manual && {
            let active = match compaction_boundary(&history) {
                Some(index) => &history[index..],
                None => &history[..],
            };
            should_auto_compact(active, &model, last_usage_input)
        };
        if auto_compact {
            run_compaction(&svc, &session_id, None, "auto", &model, &model_ref).await;
            history = load_history(&svc, &session_id);
        }
        let messages = request_history(&history);

        let assistant_id = new_id("msg");
        let started = now_ms();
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

        let mut request = Request::messages(model.clone(), messages).system(system.clone());
        if let Some(effort) = variant
            .as_deref()
            .and_then(|variant| reasoning_effort_for(variant, model.base_url()))
        {
            request = request.reasoning_effort(effort);
        }
        if !tools.is_empty() {
            request = request.tools(tools.clone());
        }

        let result = stream_step(&svc, &session_id, &assistant_id, &mut assistant, request).await;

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

        if let Some(tokens) = result.usage.as_ref().and_then(|usage| usage.input_tokens) {
            last_usage_input = Some(tokens as f64);
        }

        let mut settled = result.failed_tools;
        for call in &result.pending_calls {
            if settled.contains(&call.id) {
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

        if result.pending_calls.is_empty() {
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
    let mut last_persist = now_ms();

    let client = svc.providers.client();
    let mut stream = match client.stream(request).await {
        Ok(stream) => stream,
        Err(err) => {
            return StepStreamResult {
                pending_calls,
                failed_tools,
                stream_error: Some(err.to_string()),
                finish,
                usage,
            };
        }
    };

    while let Some(item) = stream.next().await {
        let event = match item {
            Ok(event) => event,
            Err(err) => {
                stream_error = Some(err.to_string());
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
                push_content(
                    assistant,
                    json!({
                        "type": "reasoning",
                        "text": "",
                        "time": { "created": now },
                    }),
                );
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

    StepStreamResult {
        pending_calls,
        failed_tools,
        stream_error,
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
    let action = if call.name == "task" {
        "subagent"
    } else {
        call.name.as_str()
    };
    let resource = permission_resource(&call.name, &call.input);
    let decision = svc
        .permissions
        .authorize_in(
            session_id,
            agent,
            action,
            &[resource],
            None,
            directory.to_str(),
        )
        .await;

    let outcome = match decision {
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
    let target = if name == "context" { Route::Local } else { workers.route(&directory_text, name) };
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

/// Deliver waiting user/synthetic inbox items before a model step.
///
/// Stops at the first pending `compaction` item, removes and reports it as delivered, and returns
/// its inbox ID so the caller can run compaction before delivering later items.
fn deliver_inbox(svc: &SessionService, session_id: &str) -> Option<String> {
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
            return Some(inbox_id);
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
async fn run_compaction(
    svc: &SessionService,
    session_id: &str,
    input_id: Option<String>,
    reason: &str,
    model: &opencode_ai::Model,
    model_ref: &Value,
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
    } = plan_compaction(&prior, DEFAULT_KEEP_RECENT);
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
        let request = Request::messages(model.clone(), [Message::user(prompt)]);
        let client = svc.providers.client();
        match client.text(request).await {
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
            emit_durable(
                svc,
                session_id,
                "session.compaction.ended",
                json!({
                    "sessionID": session_id,
                    "reason": reason,
                    "model": model_ref.clone(),
                    "text": summary,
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

fn system_prompt(svc: &SessionService, agent: &str, directory: &Path) -> String {
    let mode = if agent == "plan" {
        "You are in plan mode: inspect the workspace and propose a clear plan. Do not modify files or run commands that change the workspace."
    } else {
        "Use the available tools to inspect the workspace, run commands, and make changes. Prefer precise, minimal edits."
    };
    let mut prompt = format!(
        "You are ReallyOpenCode, an expert coding agent working in {}.\n{mode}\nWhen finished, respond concisely.",
        directory.display()
    );
    let agents_config = svc.config.agents_config();
    let configured = agents_config
        .get(agent)
        .and_then(|entry| {
            entry
                .get("prompt")
                .or_else(|| entry.get("system"))
                .and_then(Value::as_str)
        })
        .filter(|text| !text.trim().is_empty());
    if let Some(extra) = configured {
        prompt.push_str("\n\n");
        prompt.push_str(extra);
    }
    prompt
}

fn tool_definitions(svc: &SessionService, agent: &str) -> Vec<opencode_ai::ToolDefinition> {
    let has_images = svc.providers.has_image_models();
    if agent != "plan" {
        return svc
            .tools
            .definitions(None)
            .into_iter()
            .filter(|tool| tool.name != "generate_image" || has_images)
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
    let tools: Vec<String> = tool_definitions(svc, agent).into_iter().map(|tool| tool.name).collect();
    let routes: serde_json::Map<String, Value> = tools
        .iter()
        .map(|tool| {
            let route = match if tool == "context" {
                Route::Local
            } else {
                svc.workers.route(&directory_text, tool)
            } {
                Route::Local => json!({ "location": "server" }),
                Route::Worker(target) => json!({
                    "location": "worker",
                    "workerID": target.worker_id,
                    "workerName": target.name,
                    "remoteRoot": target.remote_root,
                }),
                Route::Unavailable { message } => json!({ "location": "unavailable", "message": message }),
            };
            (tool.clone(), route)
        })
        .collect();
    let routed_to_worker = routes.values().any(|route| route.get("location") == Some(&json!("worker")));
    let default_location = if routed_to_worker { "mixed" } else { "server" };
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
        "grep" | "glob" => pick(&["path", "pattern"]),
        "bash" => pick(&["command"]),
        "webfetch" => pick(&["url"]),
        "subagent" | "task" => pick(&["agent"]),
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
                for item in content_items(message) {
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

fn usage_tokens(usage: Option<&Usage>) -> Value {
    json!({
        "input": usage.and_then(|u| u.input_tokens).unwrap_or(0) as f64,
        "output": usage.and_then(|u| u.output_tokens).unwrap_or(0) as f64,
        "reasoning": usage.and_then(|u| u.reasoning_tokens).unwrap_or(0) as f64,
        "cache": {
            "read": usage.and_then(|u| u.cache_read_input_tokens).unwrap_or(0) as f64,
            "write": usage.and_then(|u| u.cache_write_input_tokens).unwrap_or(0) as f64,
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
                assert_eq!(assistant.content.len(), 3);
                assert!(matches!(
                    assistant.content[0],
                    AssistantContentPart::Text(_)
                ));
                assert!(matches!(
                    assistant.content[1],
                    AssistantContentPart::ToolCall(_)
                ));
                assert!(matches!(
                    assistant.content[2],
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
    fn usage_maps_to_token_shape() {
        let usage = Usage {
            input_tokens: Some(10),
            output_tokens: Some(5),
            reasoning_tokens: Some(2),
            cache_read_input_tokens: Some(3),
            cache_write_input_tokens: Some(1),
            ..Usage::default()
        };
        let value = usage_tokens(Some(&usage));
        assert_eq!(value["input"], json!(10.0));
        assert_eq!(value["output"], json!(5.0));
        assert_eq!(value["reasoning"], json!(2.0));
        assert_eq!(value["cache"]["read"], json!(3.0));
        assert_eq!(value["cache"]["write"], json!(1.0));
        assert_eq!(usage_tokens(None)["input"], json!(0.0));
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
}
