//! Session service: CRUD, prompt admission, inbox, transcript reads and small stubs.
//!
//! Wire values are kept as plain JSON objects matching `Session.Info`, `Session.Inbox.*` and
//! `Session.Message.*`. Persistent state lives in [`Store`]; live clients follow the durable event
//! bus (every durable event is appended to the session's event log and published with its
//! `durable` envelope).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::broadcast;
use tokio::task::AbortHandle;

use crate::config::ConfigService;
use crate::error::{ApiError, ApiResult};
use crate::events::EventBus;
use crate::permission::PermissionService;
use crate::providers::Providers;
use crate::store::{SessionFilter, Store};
use crate::tools::ToolRegistry;
use crate::util::{new_id, now_ms};
use crate::worker::WorkerRegistry;

/// Tracks an in-flight runner task for one session.
#[derive(Debug, Clone)]
pub struct ActiveRun {
    pub abort: AbortHandle,
    pub started: f64,
    pub generation: u64,
}

/// Refresh clean native copies from the read-only TypeScript database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacySyncMode {
    Off,
    PullOnly,
}

impl Default for LegacySyncMode {
    fn default() -> Self {
        Self::from_env()
    }
}

impl LegacySyncMode {
    fn from_env() -> Self {
        match std::env::var("OPENCODE_LEGACY_SYNC")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "off" | "0" | "false" | "disabled" | "none" => Self::Off,
            "push" | "write" | "push-only" => Self::Off,
            _ => Self::PullOnly,
        }
    }
}

#[derive(Clone)]
pub struct SessionService {
    pub(crate) db: Store,
    pub(crate) config: ConfigService,
    pub(crate) events: EventBus,
    pub(crate) providers: Providers,
    pub(crate) tools: ToolRegistry,
    pub(crate) mailbox: crate::tools::messaging::Mailbox,
    pub(crate) permissions: PermissionService,
    pub(crate) workers: WorkerRegistry,
    pub(crate) active: Arc<Mutex<HashMap<String, ActiveRun>>>,
    /// Identity of this server process recorded in durable execution claims.
    pub(crate) instance: Arc<String>,
    /// Session IDs whose execution task just finished or was stopped; consumed by job watchers.
    finished: broadcast::Sender<String>,
    /// Read-only bridge to the TypeScript OpenCode database, when the native server uses its default database.
    legacy: Option<Arc<crate::legacy::LegacyDb>>,
    /// Native SSH device: when set, file/search/shell tools execute on the remote machine over one open SSH session.
    pub(crate) ssh: Option<Arc<crate::ssh_device::SshExecutor>>,
    /// Client terminal environment uploaded per session (`PUT /api/session/:id/environment`), used by shells and tools.
    environments: Arc<Mutex<HashMap<String, HashMap<String, String>>>>,
    sync_mode: LegacySyncMode,
    /// SQLite data_version is local to the bridge connection; never persist it.
    checked: Arc<Mutex<HashMap<String, i64>>>,
    /// Cheap per-session legacy stamps already pulled (in memory; also persisted in `legacy_stamp:<id>`).
    checked_stamp: Arc<Mutex<HashMap<String, String>>>,
    legacy_deleted: Arc<Mutex<HashSet<String>>>,
}

#[derive(Debug, Clone, Default)]
pub struct CreateSessionInput {
    pub id: Option<String>,
    pub parent_id: Option<String>,
    pub title: Option<String>,
    pub agent: Option<String>,
    /// `{ providerID, id, variant? }`
    pub model: Option<Value>,
    pub directory: Option<String>,
    pub metadata: Option<Value>,
    /// Array of permission rules.
    pub permissions: Option<Value>,
}

#[derive(Debug, Clone, Default)]
pub struct PromptRequest {
    pub id: Option<String>,
    pub text: String,
    pub files: Option<Value>,
    pub agents: Option<Value>,
    pub skills: Option<Value>,
    pub metadata: Option<Value>,
    /// `"steer"` (default) or `"queue"`.
    pub delivery: Option<String>,
    /// Defaults to true. `false` admits the inbox item without delivering it or starting the runner.
    pub resume: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct ListQuery {
    pub limit: Option<usize>,
    pub order: Option<String>,
    pub search: Option<String>,
    /// `None` = any, `Some(None)` = roots only, `Some(Some(id))` = children of `id`.
    pub parent_id: Option<Option<String>>,
    pub archived: Option<bool>,
    pub directory: Option<String>,
    pub project: Option<String>,
    pub subpath: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct MessagesQuery {
    pub limit: Option<usize>,
    pub order: Option<String>,
    pub type_filter: Option<String>,
    pub cursor: Option<String>,
}

impl SessionService {
    pub fn new(
        db: Store,
        config: ConfigService,
        events: EventBus,
        providers: Providers,
        tools: ToolRegistry,
        permissions: PermissionService,
    ) -> Self {
        let permissions = permissions.with_store(db.clone());
        Self {
            mailbox: crate::tools::messaging::Mailbox::new(db.clone(), config.clone()),
            db,
            config,
            events,
            providers,
            tools,
            permissions,
            workers: WorkerRegistry::new(),
            active: Arc::new(Mutex::new(HashMap::new())),
            instance: Arc::new(format!("{}-{}", std::process::id(), new_id("srv"))),
            finished: broadcast::channel(4096).0,
            legacy: None,
            ssh: None,
            environments: Arc::new(Mutex::new(HashMap::new())),
            checked: Default::default(),
            checked_stamp: Default::default(),
            sync_mode: LegacySyncMode::default(),
            legacy_deleted: Default::default(),
        }
    }

    /// Attach the read-only bridge to the TypeScript database (standalone mode with the default native database).
    pub fn with_legacy(mut self, legacy: Option<Arc<crate::legacy::LegacyDb>>) -> Self {
        if legacy.is_some()
            && let Ok(Some(Value::Array(ids))) = self.db.kv_get("legacy_deleted")
        {
            let mut guard = self
                .legacy_deleted
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for id in ids {
                if let Some(id) = id.as_str() {
                    guard.insert(id.to_string());
                }
            }
        }
        self.legacy = legacy;
        self
    }

    /// Overrides the automatic legacy sync policy (tests/config).
    pub fn with_legacy_sync_mode(mut self, mode: LegacySyncMode) -> Self {
        self.sync_mode = mode;
        self
    }

    /// Hides a deleted legacy session from the read-only bridge and remembers the deletion across restarts.
    fn tombstone_legacy(&self, id: &str) {
        if self.legacy.is_none() {
            return;
        }
        let mut guard = self
            .legacy_deleted
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !guard.insert(id.to_string()) {
            return;
        }
        let ids: Vec<Value> = guard.iter().cloned().map(Value::String).collect();
        let _ = self.db.kv_set("legacy_deleted", &Value::Array(ids));
    }

    fn legacy_is_deleted(&self, id: &str) -> bool {
        self.legacy_deleted
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(id)
    }

    /// Applies native view state to a read-only legacy session.
    fn legacy_session(&self, id: &str) -> Option<Value> {
        if self.legacy_is_deleted(id) {
            return None;
        }
        let mut session = self
            .legacy
            .as_ref()
            .and_then(|legacy| legacy.get_session(id))?;
        self.apply_view_overlay(&mut session);
        Some(session)
    }

    // Runner completion only invalidates the local cache. No write goes back to TypeScript.
    pub(crate) fn sync_after_write(&self, id: &str) {
        self.checked.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
        self.checked_stamp
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        let _ = self.db.kv_delete(&crate::legacy::stamp_key(id));
    }

    fn refresh_copy(&self, id: &str) -> ApiResult<()> {
        let Some(legacy) = &self.legacy else { return Ok(()) };
        if self.sync_mode == LegacySyncMode::Off || self.legacy_is_deleted(id) {
            return Ok(());
        }
        let Some(baseline) = self.db.kv_get(&crate::legacy::baseline_key(id))? else {
            return Ok(());
        };
        // `PRAGMA data_version` changes on any write to the shared legacy file, so checking it alone made every
        // read of a large chat re-read and hash its whole transcript. The indexed per-session stamp skips that
        // when this chat itself did not change.
        let stamp = legacy.session_stamp(id)?;
        let mut cache = self
            .checked_stamp
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if cache.get(id) == Some(&stamp) {
            return Ok(());
        }
        let stored = self
            .db
            .kv_get(&crate::legacy::stamp_key(id))?
            .and_then(|value| value.as_str().map(str::to_owned));
        if stored.as_deref() == Some(stamp.as_str()) {
            cache.insert(id.to_owned(), stamp);
            return Ok(());
        }
        let copied = legacy.copy_into(&self.db, id, Some(&baseline))?;
        let _ = copied;
        cache.insert(id.to_owned(), stamp.clone());
        drop(cache);
        let _ = self
            .db
            .kv_set(&crate::legacy::stamp_key(id), &Value::String(stamp));
        Ok(())
    }

    fn viewed_overlay(&self) -> Map<String, Value> {
        self.db
            .kv_get("legacy_viewed")
            .ok()
            .flatten()
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default()
    }

    /// Legacy sessions are read-only in the TS database; their viewed watermark lives in the native store.
    fn apply_view_overlay(&self, session: &mut Value) {
        let Some(id) = session.get("id").and_then(Value::as_str).map(str::to_owned) else {
            return;
        };
        let Some(viewed) = self.viewed_overlay().get(&id).and_then(Value::as_f64) else {
            return;
        };
        let current = session
            .pointer("/time/viewed")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if viewed > current {
            set_time_field(session, "viewed", json!(viewed));
        }
    }

    /// Marks the session viewed up to `idle` (`POST /api/session/:id/view`), clearing unread/error markers.
    pub fn view(&self, id: &str, idle: Option<f64>) -> ApiResult<Value> {
        let idle = idle.unwrap_or_else(now_ms);
        if let Some(mut session) = self.db.get_session(id)? {
            set_time_field(&mut session, "viewed", json!(idle));
            self.db.upsert_session(&session)?;
        } else {
            self.legacy_session(id)
                .ok_or_else(|| ApiError::session_not_found(id))?;
            let mut map = self.viewed_overlay();
            map.insert(id.to_string(), json!(idle));
            self.db.kv_set("legacy_viewed", &Value::Object(map))?;
        }
        self.publish_durable(
            id,
            "session.viewed",
            json!({ "sessionID": id, "idle": idle }),
            1,
        )?;
        Ok(json!({ "sessionID": id, "idle": idle }))
    }

    /// Stages a revert at `message_id`: hides that message and everything newer without deleting yet.
    pub fn revert_stage(&self, id: &str, message_id: &str, files: Option<bool>) -> ApiResult<Value> {
        self.materialize_legacy(id)?;
        let mut session = self.load_session(id)?;
        if self.db.get_message(id, message_id)?.is_none() {
            return Err(ApiError::bad_request(format!(
                "Message not found: {message_id}"
            ))
            .with("messageID", message_id));
        }
        let mut revert = Map::new();
        revert.insert("messageID".into(), json!(message_id));
        if files == Some(true) {
            revert.insert("files".into(), json!([]));
        }
        let revert = Value::Object(revert);
        set_field(&mut session, "revert", revert.clone());
        set_time_field(&mut session, "updated", json!(now_ms()));
        self.db.upsert_session(&session)?;
        self.publish_durable(
            id,
            "session.revert.staged",
            json!({ "sessionID": id, "revert": revert }),
            1,
        )?;
        Ok(revert)
    }

    /// Removes a staged revert without deleting anything.
    pub fn revert_clear(&self, id: &str) -> ApiResult<()> {
        if let Some(mut session) = self.db.get_session(id)? {
            if let Some(object) = session.as_object_mut() {
                object.remove("revert");
            }
            set_time_field(&mut session, "updated", json!(now_ms()));
            self.db.upsert_session(&session)?;
        } else {
            self.load_session(id)?;
        }
        self.publish_durable(id, "session.revert.cleared", json!({ "sessionID": id }), 1)?;
        Ok(())
    }

    /// Publish only after the checkpoint and transcript changes are durable.
    pub fn revert_commit(&self, id: &str) -> ApiResult<Value> {
        self.materialize_legacy(id)?;
        let session = self.load_session(id)?;
        let Some(boundary) = session
            .pointer("/revert/messageID")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return Ok(json!({ "removed": 0 }));
        };
        if self.is_active(id) { return Err(ApiError::conflict("Session is active")); }
        let (removed_count,event) = self.db.commit_revert(id,&boundary)?;
        self.events.publish(event);
        Ok(json!({ "removed": removed_count, "to": boundary }))
    }

    /// Changes the delivery mode of an inbox item (`PATCH /session/:id/inbox/:inboxID`).
    pub fn inbox_update(&self, id: &str, inbox_id: &str, delivery: &str) -> ApiResult<()> {
        let delivery = normalize_delivery(Some(delivery));
        let items = self.db.list_inbox(id)?;
        let Some(mut item) = items
            .into_iter()
            .find(|item| item.get("id").and_then(Value::as_str) == Some(inbox_id))
        else {
            return Err(ApiError::not_found(
                "InboxItemNotFoundError",
                format!("Inbox item not found: {inbox_id}"),
            ));
        };
        if let Some(object) = item.as_object_mut() {
            object.insert("delivery".into(), json!(delivery));
        }
        self.db.update_inbox(id, &item)?;
        self.publish_durable(
            id,
            "session.inbox.delivery.changed",
            json!({ "sessionID": id, "inboxID": inbox_id, "delivery": delivery }),
            1,
        )?;
        if delivery == "steer" && !self.is_active(id) {
            let _ = self.deliver_next_inbox(id);
        }
        Ok(())
    }

    /// Delivers the oldest queued inbox item as a new message and starts its run. Called once the previous
    /// run has fully finished, so `queue` really waits for the turn instead of steering it.
    pub fn deliver_next_queued(&self, id: &str) -> ApiResult<bool> {
        self.deliver_next_inbox(id)
    }

    /// Delivers the oldest parked inbox item when nothing is active (a `queue` prompt after a turn finished, or a
    /// steered prompt kept by `session.interrupt?resume=true`). Returns false when there is nothing to deliver.
    pub fn deliver_next_inbox(&self, id: &str) -> ApiResult<bool> {
        // Never deliver a queued prompt while a run is still active: runner::start would refuse the
        // second start, leaving the message inserted without an execution. The runner wrapper calls
        // this only after its own active entry has been removed, so exactly one new run starts.
        if self.is_active(id) {
            return Ok(false);
        }
        let items = self.db.list_inbox(id)?;
        let Some(item) = items.into_iter().next() else {
            return Ok(false);
        };
        let Some(inbox_id) = item.get("id").and_then(Value::as_str).map(str::to_owned) else {
            return Ok(false);
        };
        // A manual compaction waiting in the inbox runs in a control-only runner instead of being inserted as a
        // plain message; its summary still produces the normal compaction events.
        if item.get("type").and_then(Value::as_str) == Some("compaction") {
            crate::runner::start_control(self.clone(), id.to_string());
            return Ok(true);
        }
        let payload = item
            .get("payload")
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}));
        let kind = item
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("user")
            .to_string();
        let mut message = Map::new();
        message.insert("id".into(), json!(inbox_id));
        message.insert(
            "time".into(),
            item.get("time")
                .cloned()
                .unwrap_or_else(|| json!({ "created": now_ms() })),
        );
        message.insert("type".into(), json!(kind));
        if let Some(fields) = payload.as_object() {
            for (key, value) in fields {
                if !value.is_null() {
                    message.insert(key.clone(), value.clone());
                }
            }
        }
        self.deliver_inbox(id, &inbox_id, Value::Object(message))?;
        Ok(true)
    }

    pub fn fake_update_message(&self, id: &str, mid: &str, message: Value) -> ApiResult<Value> {
        self.fake_edit(id, crate::store::FakeEdit::Update(mid, message))
    }

    pub fn fake_delete_message(&self, id: &str, mid: &str) -> ApiResult<()> {
        self.fake_edit(id, crate::store::FakeEdit::Delete(mid))
            .map(drop)
    }

    pub fn fake_insert_message(
        &self,
        id: &str,
        message: Value,
        after: Option<&str>,
    ) -> ApiResult<Value> {
        self.fake_edit(id, crate::store::FakeEdit::Insert(message, after))
    }

    pub fn fake_undo(&self, id: &str) -> ApiResult<()> {
        self.fake_edit(id, crate::store::FakeEdit::Undo).map(drop)
    }

    pub fn fake_reset(&self, id: &str) -> ApiResult<()> {
        self.fake_edit(id, crate::store::FakeEdit::Reset).map(drop)
    }

    /// Model menu overrides stored under `reallyopencode.model_menu` (empty object when unset).
    pub fn model_menu(&self) -> Value {
        let Some(root) = self.config.get("reallyopencode") else {
            return json!({});
        };
        root.get("model_menu").cloned().unwrap_or_else(|| json!({}))
    }

    /// Replace `reallyopencode.model_menu` in the global ReallyCode settings file and reload config.
    pub fn set_model_menu(&self, menu: &Value) -> ApiResult<Value> {
        let object = menu
            .as_object()
            .ok_or_else(|| ApiError::bad_request("model_menu must be a JSON object"))?;
        for key in object.keys() {
            if !matches!(key.as_str(), "global" | "models") {
                return Err(ApiError::bad_request(format!("Unknown model_menu key: {key}")));
            }
        }
        self.config
            .update_really_global(&json!({ "model_menu": menu }))
            .map_err(|error| ApiError::bad_request(error.to_string()))?;
        Ok(self.model_menu())
    }

    /// Mega Swarm settings stored under `reallyopencode.mega_swarm`.
    pub fn mega_swarm(&self) -> Value {
        let Some(root) = self.config.get("reallyopencode") else { return json!({}) };
        root.get("mega_swarm").cloned().unwrap_or_else(|| json!({}))
    }

    /// Merge/replace `reallyopencode.mega_swarm` in the global ReallyCode settings file and reload.
    pub fn set_mega_swarm(&self, settings: &Value) -> ApiResult<Value> {
        let object = settings
            .as_object()
            .ok_or_else(|| ApiError::bad_request("mega_swarm must be a JSON object"))?;
        for key in object.keys() {
            if !matches!(key.as_str(), "enabled" | "max_children" | "max_active" | "max_depth") {
                return Err(ApiError::bad_request(format!("Unknown mega_swarm key: {key}")));
            }
        }
        self.config
            .update_really_global(&json!({ "mega_swarm": settings }))
            .map_err(|error| ApiError::bad_request(error.to_string()))?;
        Ok(self.mega_swarm())
    }

    /// Pause provider stream consumption for an active run (used by Pause & edit).
    pub fn pause_session(&self, id: &str) -> ApiResult<Value> {
        self.load_session(id)?;
        if !self.is_active(id) {
            return Err(ApiError::conflict("Session is not active"));
        }
        crate::runner::pause_stream(id);
        Ok(json!({ "data": { "paused": true } }))
    }

    /// Resume provider stream consumption after a pause.
    pub fn resume_session(&self, id: &str) -> ApiResult<Value> {
        self.load_session(id)?;
        crate::runner::resume_stream(id);
        Ok(json!({ "data": { "paused": false } }))
    }

    /// Queue a live text/reasoning edit for a running session's assistant message; applied at the
    /// next step boundary by the runner (pause-edit-resume foundation).
    pub fn live_edit_message(&self, id: &str, message_id: &str, body: &Value) -> ApiResult<Value> {
        self.load_session(id)?;
        if !self.is_active(id) {
            return Err(ApiError::conflict("Session is not active; use the normal fake edit"));
        }
        let kind = body.get("type").and_then(Value::as_str).unwrap_or("reasoning");
        if !matches!(kind, "text" | "reasoning") {
            return Err(ApiError::bad_request("type must be text or reasoning"));
        }
        let text = body
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| ApiError::bad_request("text is required"))?;
        let ordinal = body.get("ordinal").and_then(Value::as_u64).unwrap_or(0) as usize;
        crate::runner::queue_live_edit(id, message_id, kind, ordinal, text);
        Ok(json!({ "data": { "queued": true, "messageID": message_id } }))
    }

    /// Continue generation from an edited/real assistant message with assistant prefill semantics:
    /// no new user turn is added; history is truncated to end at [message_id].
    pub fn continue_assistant(&self, id: &str, message_id: &str) -> ApiResult<Value> {
        self.load_session(id)?;
        if self.is_active(id) || self.db.get_claim(id)?.is_some() {
            return Err(ApiError::conflict("Session is active"));
        }
        let messages = self.raw_messages(id)?;
        let mut target = messages
            .iter()
            .find(|message| message.get("id").and_then(Value::as_str) == Some(message_id))
            .cloned()
            .ok_or_else(|| ApiError::message_not_found(message_id))?;
        if target.get("type").and_then(Value::as_str) != Some("assistant") {
            return Err(ApiError::bad_request("Only an assistant message can be continued"));
        }
        let has_text = target.get("text").and_then(Value::as_str).is_some_and(|text| !text.trim().is_empty())
            || target
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|items| {
                    items.iter().any(|item| {
                        matches!(item.get("type").and_then(Value::as_str), Some("text") | Some("reasoning"))
                            && item.get("text").and_then(Value::as_str).is_some_and(|text| !text.trim().is_empty())
                    })
                });
        if !has_text {
            return Err(ApiError::bad_request("Message has no assistant text to continue"));
        }
        let session = self.db.get_session(id)?.ok_or_else(|| ApiError::session_not_found(id))?;
        let provider_id = session
            .pointer("/model/providerID")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let configured = self
            .config
            .provider_config(&provider_id)
            .and_then(|config| config.get("prefill").and_then(Value::as_bool));
        let supported = configured.unwrap_or_else(|| {
            !(provider_id.contains("openai") || provider_id.contains("gemini") || provider_id.contains("google"))
        });
        if !supported {
            return Err(ApiError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "PrefillUnsupported",
                "This model provider does not support assistant prefill; continue as a new turn instead",
            ));
        }
        // Continuing a stopped reply clears its interrupted/error marker before the new step streams, so the
        // transcript's "interrupted" note disappears as soon as regeneration starts.
        if let Some(object) = target.as_object_mut() {
            object.remove("error");
            object.remove("retry");
        }
        self.db
            .update_message(id, &target)
            .map_err(|error| ApiError::internal(error.to_string()))?;
        let content = target.get("content").cloned().unwrap_or_else(|| json!([]));
        let _ = self.publish_durable(
            id,
            "session.message.content.updated",
            json!({ "sessionID": id, "messageID": message_id, "content": content }),
            1,
        );
        self.sync_after_write(id);
        crate::runner::start_prefill(self.clone(), id.to_string(), message_id.to_string());
        Ok(json!({ "data": { "messageID": message_id } }))
    }

    fn team_chat_root(&self, id: &str) -> ApiResult<String> {
        let mut current = id.to_string();
        for _ in 0..64 {
            let session = self
                .db
                .get_session(&current)?
                .ok_or_else(|| ApiError::session_not_found(&current))?;
            match session.get("parentID").and_then(Value::as_str).filter(|parent| !parent.is_empty() && *parent != current) {
                Some(parent) => current = parent.to_string(),
                None => return Ok(current),
            }
        }
        Err(ApiError::bad_request("Session ancestry is too deep"))
    }

    pub fn team_chats(&self, id: &str) -> ApiResult<Value> {
        self.load_session(id)?;
        let root = self.team_chat_root(id)?;
        let chats = self.db.team_chats(&root)?;
        Ok(json!({ "data": chats, "rootSessionID": root }))
    }

    pub fn team_chat_create(&self, id: &str, body: &Value) -> ApiResult<Value> {
        self.load_session(id)?;
        let root = self.team_chat_root(id)?;
        let kind = body.get("kind").and_then(Value::as_str).unwrap_or("branch");
        if !matches!(kind, "branch" | "direct") {
            return Err(ApiError::bad_request("kind must be branch or direct"));
        }
        let branch_key = body.get("branchKey").and_then(Value::as_str).filter(|key| !key.is_empty());
        if kind == "branch" && branch_key.is_none() {
            return Err(ApiError::bad_request("branchKey is required for a branch chat"));
        }
        let parent_id = body.get("parentID").and_then(Value::as_str).filter(|parent| !parent.is_empty());
        let title = body.get("title").and_then(Value::as_str).filter(|title| !title.is_empty());
        if let Some(key) = branch_key
            && self.db.team_chats(&root)?.iter().any(|chat| chat.get("branchKey").and_then(Value::as_str) == Some(key))
        {
            return Err(ApiError::conflict("A chat for this branch already exists"));
        }
        let chat = self.db.team_chat_create(&root, kind, parent_id, branch_key, title)?;
        self.events.publish(json!({
            "id": new_id("evt"), "created": now_ms(), "type": "team.chat.created",
            "data": { "sessionID": root, "chat": chat },
        }));
        Ok(json!({ "data": chat }))
    }

    fn team_chat_owned(&self, id: &str, chat_id: &str) -> ApiResult<(String, Value)> {
        self.load_session(id)?;
        let root = self.team_chat_root(id)?;
        let chat = self
            .db
            .team_chat_get(&root, chat_id)?
            .ok_or_else(|| ApiError::not_found("TeamChatNotFoundError", format!("Team chat not found: {chat_id}")))?;
        Ok((root, chat))
    }

    pub fn team_chat_messages(&self, id: &str, chat_id: &str, limit: usize) -> ApiResult<Value> {
        let (_root, _chat) = self.team_chat_owned(id, chat_id)?;
        let messages = self.db.team_chat_messages(chat_id, limit.clamp(1, 200))?;
        Ok(json!({ "data": messages }))
    }

    pub fn team_chat_send(&self, id: &str, chat_id: &str, body: &Value) -> ApiResult<Value> {
        let (root, chat) = self.team_chat_owned(id, chat_id)?;
        if chat.get("enabled").and_then(Value::as_bool) == Some(false) {
            return Err(ApiError::conflict("Team chat is disabled"));
        }
        let text = body.get("text").and_then(Value::as_str).unwrap_or("").trim();
        if text.is_empty() || text.len() > 16 * 1024 {
            return Err(ApiError::bad_request("Expected 1-16384 bytes of text"));
        }
        let sender_kind = body.get("senderKind").and_then(Value::as_str).unwrap_or("user");
        if !matches!(sender_kind, "user" | "agent" | "system") {
            return Err(ApiError::bad_request("Invalid senderKind"));
        }
        let sender_id = body.get("senderID").and_then(Value::as_str);
        let metadata = body.get("metadata").filter(|value| value.is_object());
        let message = self.db.team_chat_add_message(chat_id, sender_kind, sender_id, text, metadata)?;
        self.db.touch_session(&root, now_ms())?;
        self.events.publish(json!({
            "id": new_id("evt"), "created": now_ms(), "type": "team.chat.message",
            "data": { "sessionID": root, "chatID": chat_id, "message": message },
        }));
        Ok(json!({ "data": message }))
    }

    pub fn team_chat_update(&self, id: &str, chat_id: &str, body: &Value) -> ApiResult<Value> {
        let (root, _chat) = self.team_chat_owned(id, chat_id)?;
        let enabled = body.get("enabled").and_then(Value::as_bool);
        let muted = body.get("muted").and_then(Value::as_bool);
        if enabled.is_none() && muted.is_none() {
            return Err(ApiError::bad_request("enabled or muted is required"));
        }
        let updated = self
            .db
            .team_chat_update(&root, chat_id, enabled, muted)?
            .ok_or_else(|| ApiError::not_found("TeamChatNotFoundError", format!("Team chat not found: {chat_id}")))?;
        self.events.publish(json!({
            "id": new_id("evt"), "created": now_ms(), "type": "team.chat.updated",
            "data": { "sessionID": root, "chat": updated },
        }));
        Ok(json!({ "data": updated }))
    }

    /// Text block of undelivered team chat messages for a session, marked delivered once taken.
    pub(crate) fn take_team_chat_messages(&self, session_id: &str) -> Option<String> {        let root = self.team_chat_root(session_id).ok()?;
        let pending = self.db.team_chat_pending(&root, session_id).ok()?;
        if pending.is_empty() {
            return None;
        }
        let mut out = String::from("[Team chat messages]\n");
        for message in &pending {
            if let Some(id) = message.get("id").and_then(Value::as_str) {
                let _ = self.db.team_chat_mark_delivered(id, session_id);
            }
            let title = message
                .get("chatTitle")
                .and_then(Value::as_str)
                .filter(|title| !title.is_empty())
                .or_else(|| message.get("chatKind").and_then(Value::as_str))
                .unwrap_or("chat");
            let sender = message
                .get("senderID")
                .and_then(Value::as_str)
                .or_else(|| message.get("senderKind").and_then(Value::as_str))
                .unwrap_or("user");
            let text = message.get("text").and_then(Value::as_str).unwrap_or("");
            out.push_str(&format!("[#{} | {}] {}\n", title, sender, text));
        }
        Some(out)
    }

    fn fake_edit(&self, id: &str, edit: crate::store::FakeEdit<'_>) -> ApiResult<Value> {
        // Serialize against runner admission through commit. Never publish rolled-back events.
        let active = self.active_guard();
        if active.contains_key(id) || self.db.get_claim(id)?.is_some() {
            return Err(ApiError::conflict("Session is active"));
        }
        self.materialize_legacy(id)?;
        let (result, events) = self.db.fake_edit(id, edit, Self::prepare_fake_message)?;
        if !events.is_empty() {
            for event in events {
                self.events.publish(event);
            }
            drop(active);
            self.sync_after_write(id);
        }
        Ok(result)
    }

    fn prepare_fake_message(
        mut message: Value,
        session: &Value,
        original: Option<&Value>,
    ) -> ApiResult<Value> {
        use opencode_api_types::{SessionMessageAssistantContentItem, SessionMessageInfo};

        let obj = message
            .as_object_mut()
            .ok_or_else(|| ApiError::bad_request("Expected a message object"))?;
        if let Some(expected) = obj.remove("__original") {
            // API responses normalize whole floats to integer JSON tokens for V2 clients, while
            // stored messages keep their original float representation (e.g. time.created). Compare
            // both sides in the same wire form so a message read from the API is recognized as the
            // stored one instead of reporting a phantom conflict.
            let unchanged = match original {
                Some(original) => {
                    crate::util::normalize_json_numbers(original.clone())
                        == crate::util::normalize_json_numbers(expected)
                }
                None => expected.is_null(),
            };
            if !unchanged {
                return Err(ApiError::conflict("Message changed; reload before editing"));
            }
        }
        obj.remove("__fakeSeq");
        obj.remove("after");
        if let Some(previous) = original {
            if obj.get("id").is_some_and(|id| id != &previous["id"]) {
                return Err(ApiError::bad_request("Cannot change message ID"));
            }
            obj.insert("id".into(), previous["id"].clone());
        } else {
            obj.entry("id").or_insert_with(|| json!(new_id("msg")));
        }
        if obj["id"].as_str().is_none_or(|s| s.trim().is_empty()) {
            return Err(ApiError::bad_request("Invalid message ID"));
        }
        obj.insert("fake".into(), json!(true));
        let kind = obj
            .entry("type")
            .or_insert_with(|| original.map_or_else(|| json!("user"), |m| m["type"].clone()));
        let assistant = *kind == "assistant";
        let time = obj.entry("time").or_insert_with(|| {
            original
                .and_then(|m| m.get("time"))
                .cloned()
                .unwrap_or_else(|| json!({}))
        });
        if let Some(time) = time.as_object_mut() {
            let created = time
                .entry("created")
                .or_insert_with(|| json!(now_ms()))
                .clone();
            if assistant && original.is_none() {
                time.entry("completed").or_insert(created);
            }
        }
        if assistant {
            for (field, fallback) in [
                ("agent", json!("build")),
                ("model", json!({"providerID":"fake","id":"fake"})),
            ] {
                obj.entry(field).or_insert_with(|| {
                    original
                        .and_then(|m| m.get(field))
                        .or_else(|| session.get(field))
                        .filter(|v| !v.is_null())
                        .cloned()
                        .unwrap_or(fallback)
                });
            }
            if !obj.contains_key("content") {
                let content = match obj.remove("text") {
                    Some(text) => json!([{"type":"text","text":text}]),
                    None => json!([]),
                };
                obj.insert("content".into(), content);
            }
        } else if obj["type"] == "user" {
            obj.entry("files").or_insert_with(|| json!([]));
            obj.entry("agents").or_insert_with(|| json!([]));
        }
        // Validate with the same discriminated union as the TUI, keeping extension fields intact.
        let decoded: SessionMessageInfo = serde_json::from_str(&message.to_string())
            .map_err(|err| ApiError::bad_request(format!("Invalid session message: {err}")))?;
        match decoded {
            SessionMessageInfo::Unknown(_) => {
                return Err(ApiError::bad_request("Unknown message type"));
            }
            SessionMessageInfo::Assistant(m)
                if m.content
                    .iter()
                    .any(|item| matches!(item, SessionMessageAssistantContentItem::Unknown(_))) =>
            {
                return Err(ApiError::bad_request("Unknown assistant content type"));
            }
            _ => {}
        }
        Ok(message)
    }

    /// Replaces the client environment used for shells and tools in this session (`PUT .../environment`).
    pub fn set_environment(
        &self,
        id: &str,
        variables: HashMap<String, String>,
    ) -> ApiResult<()> {
        self.load_session(id)?;
        let mut guard = self
            .environments
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if variables.is_empty() {
            guard.remove(id);
        } else {
            guard.insert(id.to_string(), variables);
        }
        Ok(())
    }

    /// The uploaded client environment for a session, as `(name, value)` pairs.
    pub fn environment(&self, id: &str) -> Vec<(String, String)> {
        self.environments
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(id)
            .map(|variables| {
                variables
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Copy a legacy session into the native store before a write so it can be continued/deleted natively.
    fn materialize_legacy(&self, id: &str) -> ApiResult<()> {
        let Some(legacy) = &self.legacy else { return Ok(()) };
        if self.legacy_is_deleted(id) {
            return Ok(());
        }
        if self.db.get_session(id)?.is_some() {
            return self.refresh_copy(id);
        }
        let mut checked = self.checked.lock().unwrap_or_else(|e| e.into_inner());
        let version = legacy.version()?;
        if crate::legacy::materialize(legacy, &self.db, id)? {
            checked.insert(id.to_owned(), version);
        }
        Ok(())
    }

    /// Replace this session's native copy with the current contents of the read-only OpenCode (legacy) database.
    /// The original database is only read; native divergence is explicitly discarded and the sync baseline resets so
    /// later OpenCode changes resume pulling automatically.
    pub fn replace_from_legacy(&self, id: &str) -> ApiResult<Value> {
        let Some(legacy) = &self.legacy else {
            return Err(ApiError::bad_request(
                "The OpenCode database bridge is not available for this server",
            ));
        };
        if self.is_active(id) {
            return Err(ApiError::conflict(
                "Stop the running turn before replacing this chat with the OpenCode version",
            ));
        }
        let Some(session) = legacy.get_session(id) else {
            return Err(ApiError::session_not_found(id));
        };
        let messages = legacy
            .messages(id)
            .map_err(|error| ApiError::internal(format!("Failed to read OpenCode chat: {error}")))?;
        self.db
            .replace_from_legacy(id, session.clone(), &messages)
            .map_err(|error| ApiError::conflict(error.to_string()))?;
        self.sync_after_write(id);
        if let Ok(stamp) = legacy.session_stamp(id) {
            self.checked_stamp
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id.to_owned(), stamp.clone());
            let _ = self
                .db
                .kv_set(&crate::legacy::stamp_key(id), &Value::String(stamp));
        }
        if self.legacy_is_deleted(id) {
            let mut deleted = self.legacy_deleted.lock().unwrap_or_else(|e| e.into_inner());
            deleted.remove(id);
            let ids: Vec<String> = deleted.iter().cloned().collect();
            let _ = self.db.kv_set("legacy_deleted", &Value::Array(ids.into_iter().map(Value::String).collect()));
        }
        Ok(json!({
            "id": id,
            "messages": messages.len(),
            "title": session.get("title").cloned().unwrap_or(Value::Null),
        }))
    }

    /// Attach a native SSH device backend (no agent required on the remote host).
    pub fn with_ssh(mut self, ssh: Option<Arc<crate::ssh_device::SshExecutor>>) -> Self {
        self.ssh = ssh;
        self
    }

    /// Directory used for sessions in this workspace: the remote root on an SSH device, else the local directory.
    pub(crate) fn default_directory(&self) -> String {
        if let Some(ssh) = &self.ssh {
            normalize_remote_path(&ssh.config().root.replace('\\', "/"))
        } else {
            self.config.directory().to_string_lossy().into_owned()
        }
    }

    /// Directory where tools run for a session on the currently connected device. A chat created on the PC keeps a
    /// local path; when it is continued on an SSH device that path does not exist there, so it adopts the remote root.
    /// Likewise a chat from the VPS adopts the local workspace when opened on the PC.
    pub(crate) fn effective_directory(&self, stored: Option<&str>) -> String {
        let stored = stored.map(str::trim).filter(|dir| !dir.is_empty());
        if self.ssh.is_some() {
            return match stored.map(|dir| dir.replace('\\', "/")) {
                Some(dir) if dir.starts_with('/') => normalize_remote_path(&dir),
                _ => self.default_directory(),
            };
        }
        let Some(stored) = stored else {
            return self.default_directory();
        };
        let raw = stored.replace('\\', "/");
        let path = Path::new(stored);
        if path.is_dir() {
            return stored.to_owned();
        }
        // On Unix a Windows drive path (`C:\Users\...`) is technically relative; treat it as foreign so a PC chat
        // opened on a Linux machine falls back to that machine's workspace instead of a nonexistent directory.
        let windows_absolute = raw.len() >= 2
            && raw.as_bytes()[0].is_ascii_alphabetic()
            && raw.as_bytes()[1] == b':';
        if cfg!(unix) && (windows_absolute || raw.starts_with("//")) {
            return self.default_directory();
        }
        // A relative path belongs to the local workspace; absolute POSIX paths (VPS chats) that do not exist here
        // belong to another device and fall back to the local workspace root.
        if !path.is_absolute() && !raw.starts_with('/') {
            return stored.to_owned();
        }
        self.default_directory()
    }

    /// Rewrites `session.location` and `projectID` in place when the stored directory belongs to another device.
    /// Returns true when anything changed.
    pub(crate) fn adapt_session_location(&self, session: &mut Value) -> bool {
        let stored = session
            .pointer("/location/directory")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let effective = self.effective_directory(Some(&stored));
        if effective == stored {
            return false;
        }
        let project = ConfigService::project_id(Path::new(&effective));
        if let Some(object) = session.as_object_mut() {
            object.insert("location".into(), json!({ "directory": effective }));
            object.insert("projectID".into(), json!(project));
            object.remove("subpath");
        }
        true
    }

    /// Persist the device workspace for a session when it is continued here, and announce it with `session.moved`.
    pub(crate) fn move_session_to_device(&self, id: &str, session: &mut Value) -> ApiResult<bool> {
        if !self.adapt_session_location(session) {
            return Ok(false);
        }
        set_time_field(session, "updated", json!(now_ms()));
        self.db.upsert_session(session)?;
        let directory = session
            .pointer("/location/directory")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let project = session
            .get("projectID")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        self.publish_durable(
            id,
            "session.moved",
            json!({
                "sessionID": id,
                "location": { "directory": directory },
                "projectID": project,
            }),
            1,
        )?;
        Ok(true)
    }

    /// Use the process-wide PC worker registry.
    pub fn with_workers(mut self, workers: WorkerRegistry) -> Self {
        self.workers = workers;
        self
    }

    pub fn workers(&self) -> &WorkerRegistry {
        &self.workers
    }

    /// Identity of this server process recorded in durable execution claims.
    pub fn instance_owner(&self) -> &str {
        &self.instance
    }

    // -------------------------------------------------------------------------------------------------
    // Session CRUD
    // -------------------------------------------------------------------------------------------------

    pub async fn create(&self, input: CreateSessionInput) -> ApiResult<Value> {
        let id = input.id.unwrap_or_else(|| new_id("ses"));
        if let Some(existing) = self.db.get_session(&id)? {
            return Ok(existing);
        }
        if let Some(existing) = self.legacy_session(&id) {
            return Ok(existing);
        }

        let parent = match input.parent_id.as_deref() {
            Some(parent_id) => Some(self.load_session(parent_id)?),
            None => None,
        };

        let directory = match input.directory.as_deref() {
            Some(dir) => self.resolve_directory(dir),
            None => match parent
                .as_ref()
                .and_then(|p| p.pointer("/location/directory"))
                .and_then(Value::as_str)
            {
                Some(dir) => dir.to_string(),
                None => self.default_directory(),
            },
        };
        let project_id = ConfigService::project_id(Path::new(&directory));
        let agent = input
            .agent
            .or_else(|| {
                self.config
                    .get("default_agent")
                    .and_then(|v| v.as_str().map(str::to_string))
            })
            .unwrap_or_else(|| "build".to_string());
        let model = match input.model.as_ref().filter(|v| !v.is_null()) {
            Some(model) => Some(normalize_model(model)?),
            None if parent.is_some() => parent
                .as_ref()
                .and_then(|session| session.get("model").filter(|value| !value.is_null()).cloned())
                .or_else(|| self.default_model_json()),
            None => self.chat_default_model_json().or_else(|| self.default_model_json()),
        };
        let metadata = input.metadata.filter(|v| !v.is_null()).or_else(|| {
            parent
                .as_ref()
                .and_then(|p| p.get("metadata").filter(|v| !v.is_null()).cloned())
        });
        let permissions = input.permissions.filter(|v| !v.is_null()).or_else(|| {
            parent
                .as_ref()
                .and_then(|p| p.get("permissions").filter(|v| !v.is_null()).cloned())
        });
        let now = now_ms();

        let mut session = Map::new();
        session.insert("id".into(), json!(id));
        if let Some(parent_id) = input.parent_id.as_ref() {
            session.insert("parentID".into(), json!(parent_id));
        }
        session.insert("projectID".into(), json!(project_id));
        session.insert("agent".into(), json!(agent));
        if let Some(model) = model.as_ref() {
            session.insert("model".into(), model.clone());
        }
        session.insert("cost".into(), json!(0.0));
        session.insert("tokens".into(), zero_tokens());
        session.insert("time".into(), json!({ "created": now, "updated": now }));
        if let Some(title) = input.title.as_ref() {
            session.insert("title".into(), json!(title));
        }
        if let Some(metadata) = metadata.as_ref() {
            session.insert("metadata".into(), metadata.clone());
        }
        if let Some(permissions) = permissions.as_ref() {
            session.insert("permissions".into(), permissions.clone());
        }
        session.insert("location".into(), json!({ "directory": directory }));
        let session = Value::Object(session);

        self.db.upsert_session(&session)?;

        // Durable `session.created` carries creation-time fields; optional ones are omitted when absent.
        let mut data = Map::new();
        data.insert("sessionID".into(), json!(id));
        data.insert("projectID".into(), json!(project_id));
        data.insert("location".into(), json!({ "directory": directory }));
        if let Some(parent_id) = input.parent_id.as_ref() {
            data.insert("parentID".into(), json!(parent_id));
        }
        data.insert(
            "slug".into(),
            json!(crate::util::random_token(8).to_lowercase()),
        );
        insert_optional(&mut data, "title", input.title.as_ref().map(|t| json!(t)));
        insert_optional(&mut data, "agent", session.get("agent").cloned());
        insert_optional(&mut data, "model", session.get("model").cloned());
        insert_optional(&mut data, "metadata", session.get("metadata").cloned());
        insert_optional(
            &mut data,
            "permissions",
            session.get("permissions").cloned(),
        );
        data.insert("version".into(), json!(env!("CARGO_PKG_VERSION")));
        self.publish_durable(&id, "session.created", Value::Object(data), 1)?;

        Ok(session)
    }

    pub fn get(&self, id: &str) -> ApiResult<Value> {
        if let Err(error) = self.refresh_copy(id) {
            tracing::warn!(session = %id, ?error, "could not refresh native copy");
        }
        self.load_session(id)
    }

    pub fn list(&self, query: ListQuery) -> ApiResult<Value> {
        let has_subpath = query.subpath.is_some();
        let filter = SessionFilter {
            limit: if has_subpath { None } else { query.limit },
            order: query.order,
            search: query.search,
            parent_id: query.parent_id,
            archived: query.archived,
            directory: query.directory,
            project: query.project,
        };
        let mut sessions = if self.legacy.is_some() {
            let limit = filter.limit;
            let base = filter;
            let mut list = self.db.list_sessions(base.clone())?;
            let mut seen: HashSet<String> = list
                .iter()
                .filter_map(|session| session.get("id").and_then(Value::as_str))
                .map(str::to_owned)
                .collect();
            if let Some(legacy) = &self.legacy {
                // For a limited page, the merged top N can only come from the top N of either source (plus any
                // duplicates already present natively or tombstoned), so avoid reading every legacy row.
                let deleted = self
                    .legacy_deleted
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .len();
                let legacy_filter = SessionFilter {
                    limit: limit.map(|n| n + list.len() + deleted),
                    ..base.clone()
                };
                for mut session in legacy.list_sessions(&legacy_filter, &self.config.directory()) {
                    let Some(id) = session.get("id").and_then(Value::as_str).map(str::to_owned) else {
                        continue;
                    };
                    if self.legacy_is_deleted(&id) || seen.contains(&id) || self.db.get_session(&id)?.is_some() {
                        continue;
                    }
                    seen.insert(id);
                    self.apply_view_overlay(&mut session);
                    list.push(session);
                }
            }
            let asc = base
                .order
                .as_deref()
                .is_some_and(|order| order.eq_ignore_ascii_case("asc"));
            list.sort_by(|a, b| {
                let updated = |value: &Value| {
                    value
                        .pointer("/time/updated")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0)
                };
                let ordering = updated(a).total_cmp(&updated(b)).then_with(|| {
                    a.get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .cmp(b.get("id").and_then(Value::as_str).unwrap_or(""))
                });
                if asc { ordering } else { ordering.reverse() }
            });
            if let Some(limit) = limit {
                list.truncate(limit);
            }
            list
        } else {
            self.db.list_sessions(filter)?
        };
        if let Some(subpath) = query.subpath.as_deref() {
            let trimmed = subpath.trim_matches('/');
            // An empty subpath is the project root: every session in the project is in it.
            if !trimmed.is_empty() {
                let needle = trimmed.replace('\\', "/").to_ascii_lowercase();
                let suffix = format!("/{needle}");
                sessions.retain(|session| {
                    if session.get("subpath").and_then(Value::as_str) == Some(trimmed) {
                        return true;
                    }
                    session
                        .pointer("/location/directory")
                        .and_then(Value::as_str)
                        .map(|dir| {
                            let normalized = dir.replace('\\', "/").to_ascii_lowercase();
                            normalized.ends_with(&suffix) || normalized == needle
                        })
                        .unwrap_or(false)
                });
            }
            if let Some(limit) = query.limit {
                sessions.truncate(limit);
            }
        }
        Ok(json!({ "data": sessions, "cursor": {} }))
    }

    pub async fn update(
        &self,
        id: &str,
        title: Option<String>,
        metadata: Option<Value>,
        permissions: Option<Value>,
        archived: Option<bool>,
    ) -> ApiResult<()> {
        self.materialize_legacy(id)?;
        let mut session = self.load_session(id)?;
        let now = now_ms();
        let mut renamed = false;
        let mut metadata_changed = false;
        let mut permissions_changed = false;
        let mut archived_changed: Option<bool> = None;
        let mut changed = false;
        let regenerate_title = title
            .as_deref()
            .is_some_and(|title| title.trim().is_empty());

        if let Some(title) = title {
            set_field(&mut session, "title", json!(title));
            renamed = true;
            changed = true;
        }
        if let Some(metadata) = metadata.filter(|v| !v.is_null()) {
            set_field(&mut session, "metadata", metadata);
            metadata_changed = true;
            changed = true;
        }
        if let Some(permissions) = permissions.filter(|v| !v.is_null()) {
            set_field(&mut session, "permissions", permissions);
            permissions_changed = true;
            changed = true;
        }
        if let Some(archived) = archived {
            let was_archived = session
                .pointer("/time/archived")
                .map(|v| !v.is_null())
                .unwrap_or(false);
            if archived && !was_archived {
                set_time_field(&mut session, "archived", json!(now));
                archived_changed = Some(true);
                changed = true;
            }
            if !archived && was_archived {
                remove_time_field(&mut session, "archived");
                archived_changed = Some(false);
                changed = true;
            }
        }

        if changed {
            set_time_field(&mut session, "updated", json!(now));
            self.db.upsert_session(&session)?;
        }

        if renamed {
            if let Some(title) = session.get("title").and_then(Value::as_str) {
                self.publish_durable(
                    id,
                    "session.renamed",
                    json!({ "sessionID": id, "title": title }),
                    1,
                )?;
            }
            if regenerate_title {
                crate::runner::spawn_title_generation(self, id);
            }
        }
        if metadata_changed {
            let metadata = session
                .get("metadata")
                .cloned()
                .unwrap_or_else(|| json!({}));
            self.publish_durable(
                id,
                "session.metadata.updated",
                json!({ "sessionID": id, "metadata": metadata }),
                1,
            )?;
        }
        if permissions_changed {
            let permissions = session
                .get("permissions")
                .cloned()
                .unwrap_or_else(|| json!([]));
            self.publish_durable(
                id,
                "session.permissions",
                json!({ "sessionID": id, "permissions": permissions }),
                1,
            )?;
        }
        match archived_changed {
            Some(true) => {
                self.publish_durable(id, "session.archived", json!({ "sessionID": id }), 1)?;
            }
            Some(false) => {
                self.publish_durable(id, "session.unarchived", json!({ "sessionID": id }), 1)?;
            }
            None => {}
        }
        Ok(())
    }

    pub fn remove(&self, id: &str) -> ApiResult<()> {
        if self.db.get_session(id)?.is_none() && self.legacy_session(id).is_none() {
            return Err(ApiError::session_not_found(id));
        }
        if let Some(legacy) = &self.legacy {
            self.tombstone_legacy_tree(legacy, id);
            if self.db.get_session(id)?.is_none() {
                self.abort_active(id);
                self.permissions.clear_session(id);
                return Ok(());
            }
        }
        self.remove_tree(id)
    }

    /// Deletes native sessions for the `/storage` endpoint while coordinating with the legacy bridge:
    /// any deleted id (and its legacy descendants) is tombstoned so the read-only legacy row cannot
    /// reappear in lists right after the native copy is removed.
    pub fn storage_delete_native(&self, ids: &[String]) -> ApiResult<usize> {
        let mut deleted = 0usize;
        for id in ids {
            if let Some(legacy) = &self.legacy {
                self.tombstone_legacy_tree(legacy, id);
            }
            let removed = self.db.delete_session_tree(id)?;
            for removed_id in &removed {
                if self.legacy.is_some() {
                    self.tombstone_legacy(removed_id);
                }
                self.abort_active(removed_id);
                self.permissions.clear_session(removed_id);
                let _ = self.db.release_claim(removed_id);
                crate::jobs::delete_jobs_for_session(&self.db, &self.events, removed_id);
            }
            deleted += removed.len();
        }
        Ok(deleted)
    }

    fn tombstone_legacy_tree(&self, legacy: &crate::legacy::LegacyDb, id: &str) {
        self.tombstone_legacy(id);
        let children = legacy.list_sessions(
            &SessionFilter {
                parent_id: Some(Some(id.to_string())),
                ..Default::default()
            },
            &self.config.directory(),
        );
        for child in children {
            if let Some(child_id) = child.get("id").and_then(Value::as_str) {
                self.tombstone_legacy_tree(legacy, child_id);
            }
        }
    }

    fn remove_tree(&self, id: &str) -> ApiResult<()> {
        if self.legacy.is_some() {
            self.tombstone_legacy(id);
        }
        let children = self.db.list_sessions(SessionFilter {
            parent_id: Some(Some(id.to_string())),
            ..Default::default()
        })?;
        for child in children {
            if let Some(child_id) = child.get("id").and_then(Value::as_str) {
                self.remove_tree(child_id)?;
            }
        }
        if let Some(legacy) = &self.legacy {
            let legacy_children = legacy.list_sessions(
                &SessionFilter {
                    parent_id: Some(Some(id.to_string())),
                    ..Default::default()
                },
                &self.config.directory(),
            );
            for child in legacy_children {
                if let Some(child_id) = child.get("id").and_then(Value::as_str) {
                    self.tombstone_legacy_tree(legacy, child_id);
                    if self.db.get_session(child_id)?.is_some() {
                        self.remove_tree(child_id)?;
                    }
                }
            }
        }
        self.abort_active(id);
        self.permissions.clear_session(id);
        let _ = self.db.release_claim(id);
        // Deleted is durable version 2 per the session event schema; the row (and its log) is removed
        // immediately afterwards, after subscribers see the event.
        self.publish_durable(id, "session.deleted", json!({ "sessionID": id }), 2)?;
        crate::jobs::delete_jobs_for_session(&self.db, &self.events, id);
        self.db.delete_session(id)?;
        Ok(())
    }

    pub async fn fork(&self, id: &str, before: Option<&str>) -> ApiResult<Value> {
        self.materialize_legacy(id)?;
        let parent = self.load_session(id)?;
        let messages = self.db.list_messages(id)?;
        let messages = if let Some(staged) = parent.pointer("/revert/messageID").and_then(Value::as_str) {
            let index = messages.iter().position(|m| m["id"] == staged)
                .ok_or_else(|| ApiError::message_not_found(staged))?;
            &messages[..index]
        } else { &messages[..] };
        let (boundary, copied): (Value, &[Value]) = match before {
            Some(before_id) => {
                let position = messages
                    .iter()
                    .position(|m| m.get("id").and_then(Value::as_str) == Some(before_id))
                    .ok_or_else(|| ApiError::message_not_found(before_id))?;
                (
                    json!({ "type": "before", "messageID": before_id }),
                    &messages[..position],
                )
            }
            None => {
                let last = messages
                    .last()
                    .and_then(|m| m.get("id").and_then(Value::as_str))
                    .ok_or_else(|| {
                        ApiError::bad_request("Cannot fork an empty session")
                            .with("kind", "empty_session")
                    })?;
                (
                    json!({ "type": "through", "messageID": last }),
                    &messages[..],
                )
            }
        };

        let fork_id = new_id("ses");
        let now = now_ms();
        let mut session = Map::new();
        session.insert("id".into(), json!(fork_id));
        session.insert(
            "fork".into(),
            json!({ "sessionID": id, "boundary": boundary }),
        );
        if let Some(project_id) = parent.get("projectID").cloned() {
            session.insert("projectID".into(), project_id);
        }
        insert_field(&mut session, "agent", parent.get("agent").cloned());
        insert_field(&mut session, "model", parent.get("model").cloned());
        session.insert("cost".into(), json!(0.0));
        session.insert("tokens".into(), zero_tokens());
        session.insert("time".into(), json!({ "created": now, "updated": now }));
        if let Some(title) = parent.get("title").and_then(Value::as_str) {
            session.insert("title".into(), json!(fork_title(title)));
        }
        insert_field(&mut session, "metadata", parent.get("metadata").cloned());
        insert_field(
            &mut session,
            "permissions",
            parent.get("permissions").cloned(),
        );
        if let Some(subpath) = parent.get("subpath").cloned() {
            session.insert("subpath".into(), subpath);
        }
        let location = parent
            .get("location")
            .cloned()
            .unwrap_or_else(|| json!({ "directory": self.default_directory() }));
        session.insert("location".into(), location);
        let session = Value::Object(session);
        self.db.upsert_session(&session)?;

        for message in copied {
            let mut copy = message.clone();
            set_field(&mut copy, "id", json!(new_id("msg")));
            // Stored messages are keyed by ID globally, so each fork copy gets a fresh ID.
            self.db.insert_message(&fork_id, &copy)?;
        }

        self.publish_durable(
            id,
            "session.forked",
            json!({
                "sessionID": fork_id,
                "parentID": id,
                "boundary": boundary,
            }),
            2,
        )?;

        Ok(session)
    }

    pub async fn switch_agent(&self, id: &str, agent: &str) -> ApiResult<()> {
        self.materialize_legacy(id)?;
        let mut session = self.load_session(id)?;
        let current = session
            .get("agent")
            .and_then(Value::as_str)
            .map(str::to_string);
        if current.as_deref() == Some(agent) {
            return Ok(());
        }
        let now = now_ms();
        set_field(&mut session, "agent", json!(agent));
        set_time_field(&mut session, "updated", json!(now));
        self.db.upsert_session(&session)?;

        let mut data = Map::new();
        data.insert("sessionID".into(), json!(id));
        data.insert("agent".into(), json!(agent));
        if let Some(previous) = current.as_ref() {
            data.insert("previous".into(), json!(previous));
        }
        let event = self.publish_durable(id, "session.agent.selected", Value::Object(data), 1)?;
        let created = event.get("created").and_then(Value::as_f64).unwrap_or(now);
        let mut message = Map::new();
        message.insert("id".into(), json!(msg_id_from_event(&event)));
        message.insert("time".into(), json!({ "created": created }));
        message.insert("type".into(), json!("agent-switched"));
        message.insert("agent".into(), json!(agent));
        if let Some(previous) = current {
            message.insert("previous".into(), json!(previous));
        }
        self.db.insert_message(id, &Value::Object(message))?;
        Ok(())
    }

    pub async fn switch_model(&self, id: &str, model: Value) -> ApiResult<()> {
        self.materialize_legacy(id)?;
        let model = normalize_model(&model)?;
        let mut session = self.load_session(id)?;
        let current = session.get("model").cloned();
        if let (Some(a), Some(b)) = (current.as_ref().and_then(model_key), model_key(&model)) {
            if a == b {
                return Ok(());
            }
        }
        let now = now_ms();
        set_field(&mut session, "model", model.clone());
        set_time_field(&mut session, "updated", json!(now));
        self.db.upsert_session(&session)?;

        let mut data = Map::new();
        data.insert("sessionID".into(), json!(id));
        data.insert("model".into(), model.clone());
        if let Some(previous) = current.as_ref() {
            data.insert("previous".into(), previous.clone());
        }
        let event = self.publish_durable(id, "session.model.selected", Value::Object(data), 1)?;
        let created = event.get("created").and_then(Value::as_f64).unwrap_or(now);
        let mut message = Map::new();
        message.insert("id".into(), json!(msg_id_from_event(&event)));
        message.insert("time".into(), json!({ "created": created }));
        message.insert("type".into(), json!("model-switched"));
        message.insert("model".into(), model);
        if let Some(previous) = current {
            message.insert("previous".into(), previous);
        }
        self.db.insert_message(id, &Value::Object(message))?;
        Ok(())
    }

    // -------------------------------------------------------------------------------------------------
    // Inbox / prompt admission
    // -------------------------------------------------------------------------------------------------

    pub async fn prompt(&self, id: &str, input: PromptRequest) -> ApiResult<Value> {
        self.materialize_legacy(id)?;
        self.load_session(id)?;
        let delivery = normalize_delivery(input.delivery.as_deref());
        let msg_id = input.id.clone().unwrap_or_else(|| new_id("msg"));

        if let Some(existing) = self.find_inbox_item(id, &msg_id)? {
            if existing.get("type").and_then(Value::as_str) == Some("user") {
                return Ok(existing);
            }
            return Err(ApiError::conflict(format!(
                "Prompt message ID conflicts with an existing durable record: {msg_id}"
            ))
            .with("resource", msg_id));
        }
        if let Some(existing) = self.db.get_message(id, &msg_id)? {
            if existing.get("type").and_then(Value::as_str) == Some("user") {
                let mut payload = Map::new();
                if let Some(text) = existing.get("text").cloned() {
                    payload.insert("text".into(), text);
                }
                for key in ["files", "agents", "skills", "metadata"] {
                    insert_optional(&mut payload, key, existing.get(key).cloned());
                }
                let time = existing
                    .get("time")
                    .cloned()
                    .unwrap_or_else(|| json!({ "created": now_ms() }));
                return Ok(json!({
                    "id": msg_id,
                    "sessionID": id,
                    "time": time,
                    "type": "user",
                    "payload": Value::Object(payload),
                    "delivery": delivery,
                }));
            }
            return Err(ApiError::conflict(format!(
                "Prompt message ID conflicts with an existing durable record: {msg_id}"
            ))
            .with("resource", msg_id));
        }

        let now = now_ms();
        let mut payload = Map::new();
        payload.insert("text".into(), json!(input.text));
        insert_optional(&mut payload, "files", input.files.clone());
        insert_optional(&mut payload, "agents", input.agents.clone());
        insert_optional(&mut payload, "skills", input.skills.clone());
        insert_optional(&mut payload, "metadata", input.metadata.clone());
        let payload = Value::Object(payload);
        let item = json!({
            "id": msg_id,
            "sessionID": id,
            "time": { "created": now },
            "type": "user",
            "payload": payload,
            "delivery": delivery,
        });

        self.enqueue_inbox(id, &msg_id, &item, delivery)?;

        if should_deliver_now(input.resume, delivery, self.is_active(id)) {
            let mut message = Map::new();
            message.insert("id".into(), json!(msg_id));
            message.insert("time".into(), json!({ "created": now }));
            message.insert("type".into(), json!("user"));
            message.insert("text".into(), json!(input.text));
            insert_field(
                &mut message,
                "metadata",
                input.metadata.as_ref().filter(|v| !v.is_null()).cloned(),
            );
            insert_field(
                &mut message,
                "files",
                input.files.as_ref().filter(|v| !v.is_null()).cloned(),
            );
            insert_field(
                &mut message,
                "agents",
                input.agents.as_ref().filter(|v| !v.is_null()).cloned(),
            );
            insert_field(
                &mut message,
                "skills",
                input.skills.as_ref().filter(|v| !v.is_null()).cloned(),
            );
            self.deliver_inbox(id, &msg_id, Value::Object(message))?;
        }

        Ok(item)
    }

    pub async fn synthetic(
        &self,
        id: &str,
        text: String,
        description: Option<String>,
        metadata: Option<Value>,
        delivery: Option<String>,
        resume: Option<bool>,
    ) -> ApiResult<Value> {
        self.synthetic_with_id(id, None, text, description, metadata, delivery, resume)
    }

    /// Admit a synthetic message, optionally with a caller-chosen stable ID. Existing messages or
    /// inbox items with that ID are returned idempotently instead of duplicating or failing.
    pub(crate) fn synthetic_with_id(
        &self,
        id: &str,
        message_id: Option<String>,
        text: String,
        description: Option<String>,
        metadata: Option<Value>,
        delivery: Option<String>,
        resume: Option<bool>,
    ) -> ApiResult<Value> {
        self.materialize_legacy(id)?;
        self.load_session(id)?;
        let delivery = normalize_delivery(delivery.as_deref());
        if let Some(existing_id) = message_id.as_deref() {
            if let Some(existing) = self.db.get_message(id, existing_id)? {
                return Ok(existing);
            }
            if let Some(existing) = self.find_inbox_item(id, existing_id)? {
                return Ok(existing);
            }
        }
        let msg_id = message_id.unwrap_or_else(|| new_id("msg"));
        let now = now_ms();
        let mut payload = Map::new();
        payload.insert("text".into(), json!(text));
        insert_optional(
            &mut payload,
            "description",
            description.as_ref().map(|d| json!(d)),
        );
        insert_optional(
            &mut payload,
            "metadata",
            metadata.clone().filter(|v| !v.is_null()),
        );
        let payload = Value::Object(payload);
        let item = json!({
            "id": msg_id,
            "sessionID": id,
            "time": { "created": now },
            "type": "synthetic",
            "payload": payload,
            "delivery": delivery,
        });

        self.enqueue_inbox(id, &msg_id, &item, delivery)?;

        if should_deliver_now(resume, delivery, self.is_active(id)) {
            let mut message = Map::new();
            message.insert("id".into(), json!(msg_id));
            message.insert("time".into(), json!({ "created": now }));
            message.insert("type".into(), json!("synthetic"));
            message.insert("text".into(), json!(text));
            insert_field(
                &mut message,
                "description",
                description.as_ref().map(|d| json!(d)),
            );
            insert_field(&mut message, "metadata", metadata.filter(|v| !v.is_null()));
            self.deliver_inbox(id, &msg_id, Value::Object(message))?;
        }

        Ok(item)
    }

    pub async fn compact(&self, id: &str) -> ApiResult<Value> {
        self.compact_with(id, false).await
    }

    /// Queue a compaction. With `trim`, the runner deletes the messages the new summary replaces once the summary
    /// completes (the compaction summary and all messages after it stay).
    pub async fn compact_with(&self, id: &str, trim: bool) -> ApiResult<Value> {
        self.materialize_legacy(id)?;
        self.load_session(id)?;
        let msg_id = new_id("msg");
        let now = now_ms();
        let delivery = "steer";
        let item = json!({
            "id": msg_id,
            "sessionID": id,
            "time": { "created": now },
            "type": "compaction",
            "payload": if trim { json!({ "trim": true }) } else { json!({}) },
            "delivery": delivery,
        });
        self.enqueue_inbox(id, &msg_id, &item, delivery)?;
        if !self.is_active(id) {
            crate::runner::start_control(self.clone(), id.to_string());
        }
        Ok(item)
    }

    /// Delete messages older than the newest completed compaction summary. The summary itself and every message
    /// after it are kept. Refuses while the session is running so an active turn cannot reference removed rows.
    pub async fn trim_history(&self, id: &str) -> ApiResult<Value> {
        self.materialize_legacy(id)?;
        self.load_session(id)?;
        if self.is_active(id) {
            return Err(ApiError::conflict(
                "Finish the running turn before trimming history",
            ));
        }
        self.trim_history_inner(id)
    }

    /// Trimming used by the runner right after a compaction, when the session is still active. Native state only.
    pub(crate) fn trim_history_inner(&self, id: &str) -> ApiResult<Value> {
        let Some((compaction_id, compaction_seq)) = self
            .db
            .last_completed_compaction(id)
            .map_err(|error| ApiError::internal(error.to_string()))?
        else {
            return Ok(json!({
                "removed": 0,
                "kept": self.db.message_count(id).unwrap_or(0),
                "compactionID": Value::Null,
                "trimmed": false,
                "message": "No completed compaction to trim before"
            }));
        };
        let removed = self
            .db
            .delete_messages_before(id, compaction_seq)
            .map_err(|error| ApiError::internal(error.to_string()))?;
        let kept = self.db.message_count(id).unwrap_or(0);
        if removed > 0 {
            if let Ok(mut session) = self.load_session(id) {
                if let Some(object) = session.as_object_mut() {
                    object.remove("revert");
                }
                set_time_field(&mut session, "updated", json!(now_ms()));
                let _ = self.db.upsert_session(&session);
            }
            let _ = self.publish_durable(
                id,
                "session.history.trimmed",
                json!({
                    "sessionID": id,
                    "removed": removed,
                    "kept": kept,
                    "compactionID": compaction_id,
                }),
                1,
            );
        }
        Ok(json!({
            "removed": removed,
            "kept": kept,
            "compactionID": compaction_id,
            "trimmed": removed > 0,
            "message": if removed > 0 { "Removed messages older than the latest compaction" } else { "Nothing older than the latest compaction" }
        }))
    }

    /// Compress every session inactive for at least `days`: delete messages older than its newest completed
    /// compaction summary. Nothing is deleted from chats without a completed compaction, and summaries are kept.
    pub fn compress_old(&self, days: u64) -> ApiResult<Value> {
        let cutoff = now_ms() - days.max(1) as f64 * 86_400_000.0;
        let sessions = self
            .db
            .list_sessions(SessionFilter {
                limit: None,
                ..Default::default()
            })
            .map_err(|error| ApiError::internal(error.to_string()))?;
        let mut compressed = 0usize;
        let mut removed_total = 0usize;
        let mut skipped_busy = 0usize;
        let mut candidates = 0usize;
        for session in sessions {
            let Some(id) = session.get("id").and_then(Value::as_str) else {
                continue;
            };
            let updated = session
                .pointer("/time/updated")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            if updated > cutoff {
                continue;
            }
            candidates += 1;
            if self.is_active(id) || !self.db.list_inbox(id).map(|items| items.is_empty()).unwrap_or(false) {
                skipped_busy += 1;
                continue;
            }
            let result = self.trim_history_inner(id)?;
            let removed = result.get("removed").and_then(Value::as_u64).unwrap_or(0) as usize;
            if removed > 0 {
                compressed += 1;
                removed_total += removed;
            }
        }
        let _ = self.db.optimize();
        Ok(json!({
            "days": days.max(1),
            "compressed": compressed,
            "removed": removed_total,
            "candidates": candidates,
            "skippedBusy": skipped_busy,
        }))
    }

    fn enqueue_inbox(
        &self,
        session_id: &str,
        inbox_id: &str,
        item: &Value,
        delivery: &str,
    ) -> ApiResult<()> {
        self.db.insert_inbox(session_id, item)?;
        let inbox_item = json!({
            "type": item.get("type").cloned().unwrap_or_else(|| json!("user")),
            "payload": item.get("payload").cloned().unwrap_or_else(|| json!({})),
            "delivery": delivery,
        });
        self.publish_durable(
            session_id,
            "session.inbox.enqueued",
            json!({
                "sessionID": session_id,
                "inboxID": inbox_id,
                "item": inbox_item,
            }),
            1,
        )?;
        self.touch_session(session_id, now_ms())?;
        Ok(())
    }

    fn deliver_inbox(&self, session_id: &str, inbox_id: &str, message: Value) -> ApiResult<()> {
        self.db.remove_inbox(session_id, inbox_id)?;
        self.db.insert_message(session_id, &message)?;
        self.publish_durable(
            session_id,
            "session.inbox.delivered",
            json!({ "sessionID": session_id, "inboxID": inbox_id }),
            1,
        )?;
        self.touch_session(session_id, now_ms())?;
        crate::runner::start(self.clone(), session_id.to_string());
        Ok(())
    }

    fn find_inbox_item(&self, session_id: &str, inbox_id: &str) -> ApiResult<Option<Value>> {
        let items = self.db.list_inbox(session_id)?;
        Ok(items
            .into_iter()
            .find(|item| item.get("id").and_then(Value::as_str) == Some(inbox_id)))
    }

    // -------------------------------------------------------------------------------------------------
    // Shell
    // -------------------------------------------------------------------------------------------------

    pub async fn shell(&self, id: &str, command: String) -> ApiResult<Value> {
        self.shell_with_id(id, command, None).await
    }

    /// Run a session shell command, honoring an optional message id supplied in the request payload.
    pub async fn shell_with_id(
        &self,
        id: &str,
        command: String,
        requested_id: Option<String>,
    ) -> ApiResult<Value> {
        self.materialize_legacy(id)?;
        let mut session = self.load_session(id)?;
        let _ = self.move_session_to_device(id, &mut session)?;
        let agent = session
            .get("agent")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("build")
            .to_string();
        let directory = self.effective_directory(
            session.pointer("/location/directory").and_then(Value::as_str),
        );
        let shell_id = new_id("sh");
        let started_at = now_ms();
        let configured = self
            .config
            .get("shell")
            .and_then(|value| value.as_str().map(str::to_owned));
        let (program, args) =
            crate::tools::shell::shell_command(&command, configured.as_deref());

        let running_info = json!({
            "id": shell_id,
            "status": "running",
            "command": command,
            "cwd": directory,
            "shell": program.clone(),
            "file": "",
            "metadata": {},
            "time": { "started": started_at },
        });
        let started_event = self.publish_durable(
            id,
            "session.shell.started",
            json!({ "sessionID": id, "shell": running_info }),
            1,
        )?;
        let msg_id = requested_id
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| msg_id_from_event(&started_event));
        let mut message = json!({
            "id": msg_id,
            "time": { "created": started_at },
            "type": "shell",
            "shellID": shell_id,
            "command": command,
            "status": "running",
        });
        self.db.insert_message(id, &message)?;

        let mut pid: Option<u32> = None;
        let mut timed_out = false;
        let remote_shell = self.ssh.clone();
        let (status, exit, raw_output) = if let Some(ssh) = remote_shell {
            let timeout = crate::ssh_device::tool_timeout_ms("shell", &json!({ "timeout": 120000 }));
            let input = json!({ "command": command, "workdir": directory, "timeout": 120000 });
            match ssh
                .execute("shell", input, Path::new(&directory), timeout)
                .await
            {
                Ok(output) => {
                    let metadata = output.metadata.unwrap_or(Value::Null);
                    let code = metadata.get("exitCode").and_then(Value::as_i64);
                    let timed = metadata.get("timedOut").and_then(Value::as_bool).unwrap_or(false);
                    timed_out = timed;
                    let status = if timed {
                        "timeout"
                    } else if code.is_some() {
                        "exited"
                    } else {
                        "killed"
                    };
                    let mut text = output.content;
                    if let Some(code) = code.filter(|code| *code != 0) {
                        let suffix = format!("\n\n[exit code: {code}]");
                        if text.ends_with(&suffix) {
                            text.truncate(text.len() - suffix.len());
                        }
                    }
                    if timed {
                        let suffix = "\n\n[command timed out after 120s]";
                        if text.ends_with(suffix) {
                            text.truncate(text.len() - suffix.len());
                        }
                    }
                    if text == "(no output)" {
                        text.clear();
                    }
                    (status, code.map(|code| code as f64), text)
                }
                Err(error) => ("killed", None, format!("failed to run command: {error}")),
            }
        } else {
            let mut child = tokio::process::Command::new(&program);
            crate::util::hide_console(&mut child);
            let environment = self.environment(id);
            crate::tools::shell::configure_shell_env(&mut child, &environment, id, &agent);
            child
                .args(&args)
                .current_dir(&directory)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            match child.spawn() {
                Ok(mut spawned) => {
                    pid = spawned.id();
                    let result = tokio::time::timeout(Duration::from_secs(120), async {
                        let mut stdout = spawned.stdout.take();
                        let mut stderr = spawned.stderr.take();
                        let mut out = Vec::new();
                        let mut err = Vec::new();
                        let read_out = async {
                            if let Some(pipe) = stdout.as_mut() {
                                use tokio::io::AsyncReadExt;
                                let _ = pipe.read_to_end(&mut out).await;
                            }
                        };
                        let read_err = async {
                            if let Some(pipe) = stderr.as_mut() {
                                use tokio::io::AsyncReadExt;
                                let _ = pipe.read_to_end(&mut err).await;
                            }
                        };
                        let (wait, _, _) = tokio::join!(spawned.wait(), read_out, read_err);
                        (wait, out, err)
                    })
                    .await;
                    match result {
                        Ok((Ok(exit_status), out, err)) => {
                            let code = exit_status.code();
                            let status = if code.is_some() { "exited" } else { "killed" };
                            let mut text = String::from_utf8_lossy(&out).into_owned();
                            let stderr = String::from_utf8_lossy(&err);
                            if !stderr.is_empty() {
                                if !text.is_empty() {
                                    text.push('\n');
                                }
                                text.push_str(&stderr);
                            }
                            (status, code.map(|c| c as f64), text)
                        }
                        Ok((Err(error), _, _)) => {
                            ("killed", None, format!("failed to run command: {error}"))
                        }
                        Err(_) => {
                            timed_out = true;
                            crate::tools::shell::kill_process_tree(&mut spawned).await;
                            ("timeout", None, String::new())
                        }
                    }
                }
                Err(error) => ("killed", None, format!("failed to run command: {error}")),
            }
        };
        let completed_at = now_ms();
        let size = raw_output.len() as i64;
        let truncated = raw_output.len() > crate::tools::MAX_OUTPUT_BYTES;
        let output_text = if truncated {
            crate::tools::truncate_utf8(&raw_output, crate::tools::MAX_OUTPUT_BYTES)
        } else {
            raw_output
        };
        let output = json!({
            "output": output_text,
            "cursor": size,
            "size": size,
            "truncated": truncated,
        });

        set_field(&mut message, "status", json!(status));
        set_time_field(&mut message, "completed", json!(completed_at));
        set_field(&mut message, "output", output.clone());
        if let Some(code) = exit {
            set_field(&mut message, "exit", json!(code));
        }
        self.db.update_message(id, &message)?;

        let mut ended_info = json!({
            "id": shell_id,
            "status": status,
            "command": command,
            "cwd": directory,
            "shell": program.clone(),
            "file": "",
            "metadata": if timed_out { json!({ "timedOut": true }) } else { json!({}) },
            "time": { "started": started_at, "completed": completed_at },
        });
        if let Some(pid) = pid {
            set_field(&mut ended_info, "pid", json!(pid));
        }
        if let Some(code) = exit {
            set_field(&mut ended_info, "exit", json!(code));
        }
        self.publish_durable(
            id,
            "session.shell.ended",
            json!({ "sessionID": id, "shell": ended_info, "output": output }),
            1,
        )?;
        self.touch_session(id, completed_at)?;
        Ok(message)
    }

    // -------------------------------------------------------------------------------------------------
    // Interrupt / active state
    // -------------------------------------------------------------------------------------------------

    /// Stops `id` and every descendant session (deepest first), cancelling pending inbox items,
    /// clearing pending permission requests, releasing claims and settling open messages. Returns whether
    /// any active execution or stale in-flight state was found/cleaned.
    pub async fn stop_tree(&self, id: &str, reason: &str) -> ApiResult<bool> {
        self.load_session(id)?;
        let mut descendants = self.db.descendant_ids(id)?;
        if let Some(legacy) = &self.legacy {
            let mut queue = vec![id.to_string()];
            while let Some(current) = queue.pop() {
                let children = legacy.list_sessions(
                    &SessionFilter {
                        parent_id: Some(Some(current)),
                        ..Default::default()
                    },
                    &self.config.directory(),
                );
                for child in children {
                    if let Some(child_id) = child.get("id").and_then(Value::as_str)
                        && !descendants.iter().any(|known| known == child_id)
                    {
                        descendants.push(child_id.to_string());
                        queue.push(child_id.to_string());
                    }
                }
            }
        }
        descendants.push(id.to_string());
        // Stop tracking background jobs before interrupting children so their watchers cannot
        // deliver late reports; stop-tree cancellation is quiet by contract.
        let stopped: HashSet<String> = descendants.iter().cloned().collect();
        crate::jobs::cancel_jobs_for_sessions(&self.db, &self.events, &stopped, true);
        let mut interrupted = false;
        for target in descendants {
            interrupted |= crate::runner::stop_session(self, &target, reason).await;
        }
        Ok(interrupted)
    }

    /// Stops only `id` (never its descendants). Callers that want a cascade walk their own tree explicitly.
    pub async fn stop_session(&self, id: &str, reason: &str) -> ApiResult<bool> {
        self.load_session(id)?;
        Ok(crate::runner::stop_session(self, id, reason).await)
    }

    /// `session.interrupt`: stops only this session. `resume=true` keeps parked inbox items and re-delivers the
    /// first one after the turn settles; `resume=false`/absent cancels them, as before.
    pub async fn interrupt_session(&self, id: &str, resume: Option<bool>) -> ApiResult<bool> {
        self.load_session(id)?;
        let resume = resume.unwrap_or(false);
        let interrupted = crate::runner::stop_session_with(self, id, "user", resume).await;
        if resume && !self.is_active(id) {
            let _ = self.deliver_next_inbox(id);
        }
        Ok(interrupted)
    }

    pub async fn interrupt(&self, id: &str) -> ApiResult<()> {
        self.stop_tree(id, "user").await?;
        Ok(())
    }

    /// Settles work left behind by a killed/restarted process. Runs once at startup before serving. Sessions with
    /// an execution claim are resumed with a continuation prompt up to the configured attempt cap (default 2), then
    /// left interrupted; each run counts its attempt on `execution_claims.attempts`.
    pub fn recover_on_startup(&self) -> usize {
        let mut attempts_by_session: HashMap<String, i64> = HashMap::new();
        let mut affected: HashSet<String> = HashSet::new();
        for claim in self.db.list_claims().unwrap_or_default() {
            if let Some(id) = claim
                .get("sessionID")
                .or_else(|| claim.get("session_id"))
                .and_then(Value::as_str)
                .map(str::to_string)
            {
                let attempts = claim.get("attempts").and_then(Value::as_i64).unwrap_or(0);
                attempts_by_session.insert(id.clone(), attempts);
                affected.insert(id);
            }
        }
        if let Ok(sessions) = self.db.list_sessions(SessionFilter {
            limit: None,
            ..Default::default()
        }) {
            for session in sessions {
                let Some(id) = session.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let outcome_missing = session.get("outcome").is_none_or(Value::is_null);
                let busy = session
                    .pointer("/time/busy")
                    .is_some_and(|value| !value.is_null());
                if outcome_missing && busy {
                    affected.insert(id.to_string());
                }
            }
        }
        let (resume_enabled, max_resumes) = self.restart_resume_settings();
        let can_start = tokio::runtime::Handle::try_current().is_ok();
        let mut recovered = 0usize;
        for id in affected {
            let attempts = attempts_by_session.get(&id).copied().unwrap_or(0);
            if crate::runner::settle_interrupted(
                self,
                &id,
                "restart",
                "Interrupted by server restart",
            ) {
                recovered += 1;
            }
            if !resume_enabled || !can_start || attempts >= max_resumes {
                continue;
            }
            let Ok(Some(session)) = self.db.get_session(&id) else {
                continue;
            };
            if session
                .pointer("/time/archived")
                .is_some_and(|value| !value.is_null())
            {
                continue;
            }
            let text = "Your previous execution was interrupted by a server restart. Continue the task where you \
left off; do not repeat work that already finished. Check your messages and current files before acting."
                .to_string();
            let metadata = json!({
                "source": "restart",
                "attempt": attempts + 1,
                "maxAttempts": max_resumes,
            });
            let message_id = new_id("msg");
            let queued = self.synthetic_with_id(
                &id,
                Some(message_id),
                text,
                Some("Continue after restart".to_string()),
                Some(metadata),
                Some("steer".to_string()),
                Some(false),
            );
            if queued.is_err() {
                continue;
            }
            let start_seq = self.db.last_message_seq(&id).unwrap_or(0);
            let _ = self.db.seed_claim_attempts(
                &id,
                self.instance_owner(),
                std::process::id(),
                now_ms(),
                start_seq,
                attempts,
            );
            crate::runner::start(self.clone(), id);
        }
        let _ = self.db.clear_stale_claims(self.instance_owner());
        recovered
    }

    /// `reallyopencode.resume_on_restart` (default true) and `max_restart_resumes` (default 2, capped at 10).
    fn restart_resume_settings(&self) -> (bool, i64) {
        let root = self.config.get("reallyopencode").unwrap_or(Value::Null);
        let experimental = self.config.get("experimental");
        let enabled = root
            .get("resume_on_restart")
            .and_then(Value::as_bool)
            .or_else(|| {
                experimental
                    .as_ref()
                    .and_then(|value| value.get("restart_resume"))
                    .and_then(Value::as_bool)
            })
            .unwrap_or(true);
        let max = root
            .get("max_restart_resumes")
            .and_then(Value::as_u64)
            .unwrap_or(2)
            .min(10) as i64;
        (enabled, max)
    }

    /// Interrupts every locally active session during graceful shutdown.
    pub async fn shutdown_all(&self) {
        let mut ids = self.active_ids();
        if let Ok(claims) = self.db.list_claims() {
            for claim in claims {
                if let Some(id) = claim.get("sessionID").and_then(Value::as_str) {
                    if !ids.iter().any(|active| active == id) {
                        ids.push(id.to_string());
                    }
                }
            }
        }
        for id in ids {
            let _ = self.stop_tree(&id, "shutdown").await;
        }
    }

    pub fn active(&self) -> Value {
        let ids = self.active_ids();
        let mut data = Map::new();
        for id in ids {
            data.insert(id, json!({ "type": "running" }));
        }
        json!({ "data": Value::Object(data) })
    }

    // -------------------------------------------------------------------------------------------------
    // Transcripts / inbox / permissions
    // -------------------------------------------------------------------------------------------------

    /// The full transcript of a session (native store or legacy bridge), oldest first.
    pub fn raw_messages(&self, id: &str) -> ApiResult<Vec<Value>> {
        self.refresh_copy(id)?;
        if self.db.get_session(id)?.is_some() {
            return Ok(self.db.list_messages_with_seq(id)?);
        }
        self.load_session(id)?;
        Ok(self
            .legacy
            .as_ref()
            .filter(|_| !self.legacy_is_deleted(id))
            .map(|legacy| legacy.messages(id))
            .transpose()?
            .unwrap_or_default())
    }

    pub fn messages(&self, id: &str, query: MessagesQuery) -> ApiResult<Value> {
        if query.cursor.is_none() {
            self.refresh_copy(id)?;
        }
        let native = self.db.get_session(id)?.is_some();
        self.load_session(id)?;
        // OpenCode lists newest first unless the caller asks for `asc`; a cursor token carries its own direction.
        let default_desc = query
            .order
            .as_deref()
            .map(|order| !order.eq_ignore_ascii_case("asc"))
            .unwrap_or(true);
        let limit = query.limit.unwrap_or(200).max(1);
        let type_filter = query.type_filter.as_deref().filter(|t| !t.is_empty());
        let legacy = self
            .legacy
            .as_ref()
            .filter(|_| !native && !self.legacy_is_deleted(id));
        let (order_desc, pivot) = match query.cursor.as_deref().filter(|c| !c.is_empty()) {
            Some(cursor) => {
                let (order_desc, after, pivot_id) = decode_message_cursor(cursor, default_desc);
                (order_desc, Some((pivot_id, after)))
            }
            None => (default_desc, None),
        };
        let messages = if native {
            self.db.list_messages_cursor(
                id,
                order_desc,
                pivot.as_ref().map(|(pivot, after)| (pivot.as_str(), *after)),
                limit,
                type_filter,
            )?
        } else {
            legacy
                .map(|legacy| {
                    legacy.messages_cursor(
                        id,
                        order_desc,
                        pivot.as_ref().map(|(pivot, after)| (pivot.as_str(), *after)),
                        limit,
                        type_filter,
                    )
                })
                .unwrap_or_default()
        };
        let mut cursor = Map::new();
        if let (Some(first), Some(last)) = (messages.first(), messages.last()) {
            let id_of = |message: &Value| {
                message
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            };
            if let Some(last_id) = id_of(last) {
                let has_after = if native {
                    self.db
                        .has_messages_relative(id, order_desc, true, &last_id, type_filter)?
                } else {
                    legacy.is_some_and(|legacy| {
                        legacy.has_messages_relative(id, order_desc, true, &last_id, type_filter)
                    })
                };
                if has_after {
                    cursor.insert(
                        "next".into(),
                        json!(encode_message_cursor(order_desc, true, &last_id)),
                    );
                }
            }
            if let Some(first_id) = id_of(first) {
                let has_before = if native {
                    self.db
                        .has_messages_relative(id, order_desc, false, &first_id, type_filter)?
                } else {
                    legacy.is_some_and(|legacy| {
                        legacy.has_messages_relative(id, order_desc, false, &first_id, type_filter)
                    })
                };
                if has_before {
                    cursor.insert(
                        "previous".into(),
                        json!(encode_message_cursor(order_desc, false, &first_id)),
                    );
                }
            }
        }
        Ok(json!({ "data": messages, "cursor": cursor }))
    }

    pub fn message(&self, id: &str, message_id: &str) -> ApiResult<Value> {
        let native = self.db.get_session(id)?.is_some();
        self.load_session(id)?;
        if let Some(message) = self.db.get_message(id, message_id)? {
            return Ok(message);
        }
        if !native
            && let Some(message) = self
                .legacy
                .as_ref()
                .filter(|_| !self.legacy_is_deleted(id))
                .and_then(|legacy| legacy.message(id, message_id))
        {
            return Ok(message);
        }
        Err(ApiError::message_not_found(message_id))
    }

    pub fn inbox(&self, id: &str) -> ApiResult<Value> {
        self.load_session(id)?;
        let items = self.db.list_inbox(id)?;
        Ok(json!({ "data": items }))
    }

    pub fn cancel_inbox(&self, id: &str, inbox_id: &str) -> ApiResult<()> {
        self.load_session(id)?;
        if self.db.remove_inbox(id, inbox_id)? {
            self.publish_durable(
                id,
                "session.inbox.cancelled",
                json!({ "sessionID": id, "inboxID": inbox_id }),
                1,
            )?;
            self.touch_session(id, now_ms())?;
        }
        Ok(())
    }

    pub fn permissions_pending(&self, id: &str) -> Value {
        json!({ "data": self.permissions.pending(Some(id)) })
    }

    pub async fn reply_permission(
        &self,
        id: &str,
        request_id: &str,
        reply: &str,
        remember: bool,
    ) -> ApiResult<()> {
        if !matches!(reply, "once" | "always" | "reject") {
            return Err(ApiError::bad_request(format!(
                "Invalid permission decision: {reply}"
            )));
        }
        self.permissions
            .reply(id, request_id, reply, remember)
            .map_err(|error| {
                let message = error.to_string();
                if message.contains("invalid permission reply") {
                    ApiError::bad_request(message)
                } else {
                    ApiError::not_found("PermissionNotFoundError", message)
                        .with("requestID", request_id)
                }
            })?;
        Ok(())
    }

    // -------------------------------------------------------------------------------------------------
    // Helpers used by the runner and API
    // -------------------------------------------------------------------------------------------------

    pub fn session_exists(&self, id: &str) -> bool {
        self.db.get_session(id).ok().flatten().is_some()
    }

    pub fn set_active(&self, id: &str, abort: AbortHandle) {
        self.set_active_with_gen(id, abort, 0);
    }

    pub fn set_active_with_gen(&self, id: &str, abort: AbortHandle, generation: u64) {
        let mut guard = self.active_guard();
        guard.insert(
            id.to_string(),
            ActiveRun {
                abort,
                started: now_ms(),
                generation,
            },
        );
    }

    pub fn clear_active(&self, id: &str) {
        let mut guard = self.active_guard();
        guard.remove(id);
    }

    /// Clears the active entry only when it still belongs to `generation`, so an old aborted task
    /// cannot erase a replacement run.
    pub fn clear_active_if(&self, id: &str, generation: u64) {
        let mut guard = self.active_guard();
        if guard
            .get(id)
            .is_some_and(|run| run.generation == generation)
        {
            guard.remove(id);
        }
    }

    pub fn active_ids(&self) -> Vec<String> {
        let guard = self.active_guard();
        guard.keys().cloned().collect()
    }

    pub fn is_active(&self, id: &str) -> bool {
        let guard = self.active_guard();
        guard.contains_key(id)
    }

    /// A receiver that wakes once per execution that finished or was stopped. Job watchers wait on this
    /// instead of polling the database for every running subagent.
    pub fn subscribe_finished(&self) -> broadcast::Receiver<String> {
        self.finished.subscribe()
    }

    pub fn notify_finished(&self, session_id: &str) {
        let _ = self.finished.send(session_id.to_string());
    }

    fn abort_active(&self, id: &str) {
        let mut guard = self.active_guard();
        if let Some(run) = guard.remove(id) {
            run.abort.abort();
        }
    }

    fn active_guard(&self) -> MutexGuard<'_, HashMap<String, ActiveRun>> {
        self.active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn load_session(&self, id: &str) -> ApiResult<Value> {
        if let Some(session) = self.db.get_session(id)? {
            return Ok(session);
        }
        if let Some(session) = self.legacy_session(id) {
            return Ok(session);
        }
        Err(ApiError::session_not_found(id))
    }

    fn resolve_directory(&self, directory: &str) -> String {
        if self.ssh.is_some() {
            // Remote POSIX paths: keep forward slashes even when the local client/server runs on Windows.
            let root = self.default_directory();
            let raw = directory.trim().replace('\\', "/");
            let joined = if raw.starts_with('/') {
                raw
            } else if raw.is_empty() {
                root
            } else {
                format!("{}/{}", root.trim_end_matches('/'), raw)
            };
            return normalize_remote_path(&joined);
        }
        let candidate = PathBuf::from(directory);
        let joined = if candidate.is_absolute() {
            candidate
        } else {
            self.config.directory().join(candidate)
        };
        crate::util::clean_path(std::fs::canonicalize(&joined).unwrap_or(joined))
            .to_string_lossy()
            .into_owned()
    }

    fn default_model_json(&self) -> Option<Value> {
        self.providers
            .default_model()
            .map(|(provider, model)| json!({ "providerID": provider, "id": model }))
    }

    /// Configured `reallyopencode.models.chat`, when it resolves in the current catalog.
    fn chat_default_model_json(&self) -> Option<Value> {
        let preferences = crate::model_settings::ModelPreferences::read(&self.config);
        preferences
            .chat
            .as_ref()
            .and_then(|model| crate::model_settings::validated_model(&self.providers, model))
    }

    fn touch_session(&self, id: &str, now: f64) -> ApiResult<()> {
        self.db.touch_session(id, now)?;
        Ok(())
    }

    /// Append a durable event to the session log and publish it on the bus with its durable envelope.
    fn publish_durable(
        &self,
        session_id: &str,
        event_type: &str,
        data: Value,
        version: i64,
    ) -> ApiResult<Value> {
        let event = self
            .db
            .append_durable_event(session_id, event_type, data, version)?;
        self.events.publish(event.clone());
        Ok(event)
    }
}

// -----------------------------------------------------------------------------------------------------
// Pure helpers
// -----------------------------------------------------------------------------------------------------

fn zero_tokens() -> Value {
    json!({
        "input": 0.0,
        "output": 0.0,
        "reasoning": 0.0,
        "cache": { "read": 0.0, "write": 0.0 },
    })
}

fn normalize_delivery(value: Option<&str>) -> &'static str {
    match value {
        Some("queue") => "queue",
        _ => "steer",
    }
}

fn should_deliver_now(resume: Option<bool>, _delivery: &str, active: bool) -> bool {
    if resume == Some(false) {
        return false;
    }
    // While a turn runs, prompts stay in the inbox until the runner promotes them at a step or turn boundary.
    // Inserting a steer message directly here left it unanswered when the running step ended without a tool call.
    !active
}

fn normalize_model(model: &Value) -> ApiResult<Value> {
    let object = model
        .as_object()
        .ok_or_else(|| ApiError::bad_request("model must be an object"))?;
    let provider = object
        .get("providerID")
        .or_else(|| object.get("provider_id"))
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request("model.providerID is required"))?;
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request("model.id is required"))?;
    let mut out = Map::new();
    out.insert("id".into(), json!(id));
    out.insert("providerID".into(), json!(provider));
    if let Some(variant) = object.get("variant").and_then(Value::as_str) {
        out.insert("variant".into(), json!(variant));
    }
    Ok(Value::Object(out))
}

fn model_key(model: &Value) -> Option<(String, String, String)> {
    let provider = model.get("providerID").and_then(Value::as_str)?;
    let id = model.get("id").and_then(Value::as_str)?;
    let variant = model
        .get("variant")
        .and_then(Value::as_str)
        .unwrap_or("default");
    Some((provider.to_string(), id.to_string(), variant.to_string()))
}

fn msg_id_from_event(event: &Value) -> String {
    let id = event.get("id").and_then(Value::as_str).unwrap_or("");
    match id.strip_prefix("evt_") {
        Some(rest) => format!("msg_{rest}"),
        None => new_id("msg"),
    }
}

fn fork_title(title: &str) -> String {
    if let Some(open) = title.rfind(" (fork #") {
        if title.ends_with(')') {
            let digits = &title[open + " (fork #".len()..title.len() - 1];
            if let Ok(number) = digits.parse::<u32>() {
                return format!("{} (fork #{})", &title[..open], number + 1);
            }
        }
    }
    format!("{title} (fork #1)")
}

fn insert_field(map: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(value) = value {
        if !value.is_null() {
            map.insert(key.to_string(), value);
        }
    }
}

fn insert_optional(map: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    insert_field(map, key, value);
}

fn set_field(root: &mut Value, key: &str, value: Value) {
    if let Some(object) = root.as_object_mut() {
        object.insert(key.to_string(), value);
    }
}

fn set_time_field(root: &mut Value, key: &str, value: Value) {
    if let Some(object) = root.as_object_mut() {
        let time = object
            .entry("time")
            .or_insert_with(|| Value::Object(Map::new()));
        if !time.is_object() {
            *time = Value::Object(Map::new());
        }
        if let Some(time) = time.as_object_mut() {
            time.insert(key.to_string(), value);
        }
    }
}

/// Encodes a message list cursor: the order it pages in and the edge message it continues from.
fn encode_message_cursor(order_desc: bool, after: bool, message_id: &str) -> String {
    format!(
        "{}:{}:{}",
        if order_desc { "desc" } else { "asc" },
        if after { "after" } else { "before" },
        message_id
    )
}

/// Decodes a cursor token. A plain message ID (an older client or fixture) means the messages older than it in the
/// requested order, as OpenCode cursor IDs do.
fn decode_message_cursor(cursor: &str, default_desc: bool) -> (bool, bool, String) {
    let mut parts = cursor.splitn(3, ':');
    if let (Some(direction), Some(side), Some(message_id)) =
        (parts.next(), parts.next(), parts.next())
        && !message_id.is_empty()
    {
        let order_desc = match direction {
            "desc" => Some(true),
            "asc" => Some(false),
            _ => None,
        };
        let after = match side {
            "after" => Some(true),
            "before" => Some(false),
            _ => None,
        };
        if let (Some(order_desc), Some(after)) = (order_desc, after) {
            return (order_desc, after, message_id.to_string());
        }
    }
    (default_desc, default_desc, cursor.to_string())
}

/// Clean a remote POSIX path string without touching the local filesystem.
pub(crate) fn normalize_remote_path(input: &str) -> String {
    let absolute = input.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in input.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if absolute { format!("/{joined}") } else if joined.is_empty() { ".".to_owned() } else { joined }
}

fn remove_time_field(root: &mut Value, key: &str) {
    if let Some(time) = root.get_mut("time").and_then(Value::as_object_mut) {
        time.remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestEnv {
        service: SessionService,
        store: Store,
        _dir: tempfile::TempDir,
    }

    fn service() -> TestEnv {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_memory().unwrap();
        let config = ConfigService::load(dir.path()).unwrap();
        let events = EventBus::new();
        let providers = Providers::new(config.clone());
        let tools = ToolRegistry::with_builtins();
        let permissions = PermissionService::new(config.clone(), events.clone());
        let service =
            SessionService::new(store.clone(), config, events, providers, tools, permissions);
        TestEnv {
            service,
            store,
            _dir: dir,
        }
    }

    fn create_input(id: &str, dir: &str) -> CreateSessionInput {
        CreateSessionInput {
            id: Some(id.to_string()),
            title: Some("First session".to_string()),
            agent: Some("build".to_string()),
            directory: Some(dir.to_string()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn create_get_list_and_idempotency() {
        let env = service();
        let dir = env._dir.path().to_string_lossy().into_owned();
        let created = env
            .service
            .create(create_input("ses_test", &dir))
            .await
            .unwrap();
        assert_eq!(created["id"], json!("ses_test"));
        assert_eq!(created["agent"], json!("build"));
        assert_eq!(created["cost"], json!(0.0));
        assert_eq!(created["tokens"]["cache"]["read"], json!(0.0));
        assert_eq!(created["location"]["directory"], json!(dir));
        assert!(created["projectID"].as_str().unwrap().starts_with("proj_"));
        assert!(created["time"]["created"].as_f64().unwrap() > 0.0);

        // Reusing the ID returns the existing session unchanged.
        let again = env
            .service
            .create(create_input("ses_test", "/other"))
            .await
            .unwrap();
        assert_eq!(again, created);
        let got = env.service.get("ses_test").unwrap();
        assert_eq!(got, created);

        let listed = env.service.list(ListQuery::default()).unwrap();
        assert_eq!(listed["data"].as_array().unwrap().len(), 1);
        assert_eq!(listed["cursor"], json!({}));

        let filtered = env
            .service
            .list(ListQuery {
                search: Some("first".to_string()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(filtered["data"].as_array().unwrap().len(), 1);
        let missing = env
            .service
            .list(ListQuery {
                search: Some("nope".to_string()),
                ..Default::default()
            })
            .unwrap();
        assert!(missing["data"].as_array().unwrap().is_empty());

        let err = env.service.get("ses_missing").unwrap_err();
        assert_eq!(err.tag, "SessionNotFoundError");
        let events = env.store.list_events("ses_test", 0).unwrap();
        assert!(
            events
                .iter()
                .any(|(_, event)| event["type"] == json!("session.created"))
        );
    }

    #[tokio::test]
    async fn child_inherits_parent_location_metadata_and_permissions() {
        let env = service();
        let dir = env._dir.path().to_string_lossy().into_owned();
        let parent = env
            .service
            .create(CreateSessionInput {
                id: Some("ses_parent".to_string()),
                title: Some("Parent".to_string()),
                directory: Some(dir.clone()),
                metadata: Some(json!({ "k": "v" })),
                permissions: Some(
                    json!([{ "permission": "edit", "pattern": "*", "action": "ask" }]),
                ),
                ..Default::default()
            })
            .await
            .unwrap();
        let child = env
            .service
            .create(CreateSessionInput {
                id: Some("ses_child".to_string()),
                parent_id: Some("ses_parent".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(child["parentID"], json!("ses_parent"));
        assert_eq!(
            child["location"]["directory"],
            parent["location"]["directory"]
        );
        assert_eq!(child["metadata"], parent["metadata"]);
        assert_eq!(child["permissions"], parent["permissions"]);

        let missing_parent = env
            .service
            .create(CreateSessionInput {
                id: Some("ses_orphan".to_string()),
                parent_id: Some("ses_unknown".to_string()),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(missing_parent.tag, "SessionNotFoundError");
    }

    #[tokio::test]
    async fn update_renames_and_archives() {
        let env = service();
        let dir = env._dir.path().to_string_lossy().into_owned();
        env.service
            .create(create_input("ses_u", &dir))
            .await
            .unwrap();

        env.service
            .update(
                "ses_u",
                Some("Renamed".to_string()),
                Some(json!({ "flag": true })),
                Some(json!([{ "permission": "bash", "pattern": "*", "action": "allow" }])),
                Some(true),
            )
            .await
            .unwrap();
        let updated = env.service.get("ses_u").unwrap();
        assert_eq!(updated["title"], json!("Renamed"));
        assert_eq!(updated["metadata"], json!({ "flag": true }));
        assert_eq!(updated["permissions"].as_array().unwrap().len(), 1);
        assert!(updated["time"]["archived"].as_f64().is_some());

        let archived = env
            .service
            .list(ListQuery {
                archived: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(archived["data"].as_array().unwrap().len(), 1);
        let active = env
            .service
            .list(ListQuery {
                archived: Some(false),
                ..Default::default()
            })
            .unwrap();
        assert!(active["data"].as_array().unwrap().is_empty());

        env.service
            .update("ses_u", None, None, None, Some(false))
            .await
            .unwrap();
        let unarchived = env.service.get("ses_u").unwrap();
        assert!(unarchived["time"].get("archived").is_none());

        let types: Vec<String> = env
            .store
            .list_events("ses_u", 0)
            .unwrap()
            .into_iter()
            .filter_map(|(_, event)| event["type"].as_str().map(str::to_string))
            .collect();
        assert!(types.contains(&"session.renamed".to_string()));
        assert!(types.contains(&"session.metadata.updated".to_string()));
        assert!(types.contains(&"session.permissions".to_string()));
        assert!(types.contains(&"session.archived".to_string()));
        assert!(types.contains(&"session.unarchived".to_string()));
    }

    #[tokio::test]
    async fn prompt_enqueues_and_cancel_removes_inbox() {
        let env = service();
        let dir = env._dir.path().to_string_lossy().into_owned();
        env.service
            .create(create_input("ses_p", &dir))
            .await
            .unwrap();

        let item = env
            .service
            .prompt(
                "ses_p",
                PromptRequest {
                    id: Some("msg_fixed".to_string()),
                    text: "hello".to_string(),
                    metadata: Some(json!({ "source": "test" })),
                    resume: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(item["id"], json!("msg_fixed"));
        assert_eq!(item["type"], json!("user"));
        assert_eq!(item["delivery"], json!("steer"));
        assert_eq!(item["payload"]["text"], json!("hello"));
        assert_eq!(item["payload"]["metadata"], json!({ "source": "test" }));

        // Replaying the same prompt ID returns the same inbox item without duplicating it.
        let replay = env
            .service
            .prompt(
                "ses_p",
                PromptRequest {
                    id: Some("msg_fixed".to_string()),
                    text: "different".to_string(),
                    resume: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(replay, item);

        let inbox = env.service.inbox("ses_p").unwrap();
        assert_eq!(inbox["data"].as_array().unwrap().len(), 1);
        let messages = env
            .service
            .messages("ses_p", MessagesQuery::default())
            .unwrap();
        assert!(messages["data"].as_array().unwrap().is_empty());

        env.service.cancel_inbox("ses_p", "msg_fixed").unwrap();
        let inbox = env.service.inbox("ses_p").unwrap();
        assert!(inbox["data"].as_array().unwrap().is_empty());
        // Cancelling an already gone item is a no-op.
        env.service.cancel_inbox("ses_p", "msg_fixed").unwrap();

        let events = env.store.list_events("ses_p", 0).unwrap();
        assert!(
            events
                .iter()
                .any(|(_, event)| event["type"] == json!("session.inbox.enqueued"))
        );
        assert!(
            events
                .iter()
                .any(|(_, event)| event["type"] == json!("session.inbox.cancelled"))
        );
    }

    #[tokio::test]
    async fn synthetic_and_compact_enqueue_without_runner() {
        let env = service();
        let dir = env._dir.path().to_string_lossy().into_owned();
        env.service
            .create(create_input("ses_s", &dir))
            .await
            .unwrap();
        let synthetic = env
            .service
            .synthetic(
                "ses_s",
                "note".to_string(),
                Some("desc".to_string()),
                None,
                None,
                Some(false),
            )
            .await
            .unwrap();
        assert_eq!(synthetic["type"], json!("synthetic"));
        assert_eq!(synthetic["payload"]["text"], json!("note"));
        let compaction = env.service.compact("ses_s").await.unwrap();
        assert_eq!(compaction["type"], json!("compaction"));
        assert_eq!(compaction["payload"], json!({}));
        let inbox = env.service.inbox("ses_s").unwrap();
        assert_eq!(inbox["data"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn effective_directory_adapts_chats_between_local_and_ssh_devices() {
        let env = service();
        let local_root = env._dir.path().to_string_lossy().into_owned();
        let missing = "/definitely-not-an-existing-opencode-dir/project";
        assert_eq!(env.service.effective_directory(Some(missing)), local_root);
        assert_eq!(env.service.effective_directory(Some(&local_root)), local_root);
        let mut session = json!({
            "location": { "directory": missing },
            "projectID": "proj_old",
        });
        assert!(env.service.adapt_session_location(&mut session));
        assert_eq!(session["location"]["directory"], json!(local_root));
        assert_ne!(session["projectID"], json!("proj_old"));

        let ssh = std::sync::Arc::new(crate::ssh_device::SshExecutor::new(
            crate::ssh_device::SshConfig {
                target: "ubuntu@example".to_string(),
                port: None,
                key: None,
                root: "/home/ubuntu".to_string(),
                name: "vps".to_string(),
            },
        ));
        let remote = env.service.with_ssh(Some(ssh));
        assert_eq!(
            remote.effective_directory(Some("C:\\Users\\me\\project")),
            "/home/ubuntu"
        );
        assert_eq!(
            remote.effective_directory(Some("/home/ubuntu/work/")),
            "/home/ubuntu/work"
        );
        let mut moved = json!({
            "location": { "directory": "C:\\Users\\me\\project" },
            "projectID": "proj_old",
        });
        assert!(remote.adapt_session_location(&mut moved));
        assert_eq!(moved["location"]["directory"], json!("/home/ubuntu"));
    }

    #[tokio::test]
    async fn trim_history_keeps_latest_compaction_summary_and_messages_after_it() {
        let env = service();
        let dir = env._dir.path().to_string_lossy().into_owned();
        env.service
            .create(create_input("ses_trim", &dir))
            .await
            .unwrap();
        for (id, kind, extra) in [
            ("msg_1", "user", json!({ "text": "old prompt" })),
            ("msg_2", "assistant", json!({ "agent": "build", "model": { "providerID": "p", "id": "m" }, "content": [] })),
            (
                "msg_compact",
                "compaction",
                json!({ "status": "completed", "summary": "## Objective\nsummary", "reason": "manual" }),
            ),
            ("msg_3", "user", json!({ "text": "new prompt" })),
            ("msg_4", "assistant", json!({ "agent": "build", "model": { "providerID": "p", "id": "m" }, "content": [] })),
        ] {
            let mut message = json!({ "id": id, "type": kind, "time": { "created": 1.0 } });
            for (key, value) in extra.as_object().unwrap() {
                message[key] = value.clone();
            }
            env.service.db.insert_message("ses_trim", &message).unwrap();
        }
        // A trim without any completed compaction is a no-op.
        env.service.db.insert_message("ses_trim", &json!({ "id": "msg_extra", "type": "user", "text": "extra", "time": { "created": 2.0 } })).unwrap();
        let result = env.service.trim_history("ses_trim").await.unwrap();
        assert_eq!(result["removed"], json!(2));
        assert_eq!(result["kept"], json!(4));
        assert_eq!(result["compactionID"], json!("msg_compact"));
        let remaining = env.service.db.list_messages("ses_trim").unwrap();
        let ids: Vec<&str> = remaining.iter().filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(ids, vec!["msg_compact", "msg_3", "msg_4", "msg_extra"]);

        // Queueing a trimming compaction records the flag in the inbox payload for the runner.
        let item = env.service.compact_with("ses_trim", true).await.unwrap();
        assert_eq!(item["payload"]["trim"], json!(true));
        let inbox = env.service.inbox("ses_trim").unwrap();
        assert_eq!(inbox["data"][0]["payload"]["trim"], json!(true));
    }

    #[tokio::test]
    async fn trim_history_is_a_noop_without_completed_compaction() {
        let env = service();
        let dir = env._dir.path().to_string_lossy().into_owned();
        env.service
            .create(create_input("ses_nocompact", &dir))
            .await
            .unwrap();
        env.service.db.insert_message("ses_nocompact", &json!({ "id": "m1", "type": "user", "text": "hi", "time": { "created": 1.0 } })).unwrap();
        env.service.db.insert_message("ses_nocompact", &json!({ "id": "m2", "type": "compaction", "status": "failed", "reason": "manual", "time": { "created": 2.0 } })).unwrap();
        let result = env.service.trim_history("ses_nocompact").await.unwrap();
        assert_eq!(result["removed"], json!(0));
        assert_eq!(result["compactionID"], Value::Null);
        assert_eq!(env.service.db.list_messages("ses_nocompact").unwrap().len(), 2);
    }

    #[tokio::test]
    async fn compress_old_trims_only_inactive_sessions_with_completed_compaction() {
        let env = service();
        let dir = env._dir.path().to_string_lossy().into_owned();
        for (id, old) in [("ses_old", true), ("ses_new", false)] {
            let session = env.service.create(create_input(id, &dir)).await.unwrap();
            let messages = [
                json!({ "id": format!("{id}_1"), "type": "user", "text": "old", "time": { "created": 1.0 } }),
                json!({ "id": format!("{id}_c"), "type": "compaction", "status": "completed", "summary": "summary", "reason": "manual", "time": { "created": 2.0 } }),
                json!({ "id": format!("{id}_2"), "type": "user", "text": "kept", "time": { "created": 3.0 } }),
            ];
            for message in messages {
                env.service.db.insert_message(id, &message).unwrap();
            }
            if old {
                let mut updated = session;
                updated["time"]["updated"] = json!(now_ms() - 40.0 * 86_400_000.0);
                env.service.db.upsert_session(&updated).unwrap();
            }
        }
        let report = env.service.compress_old(30).unwrap();
        assert_eq!(report["compressed"], json!(1));
        assert_eq!(report["removed"], json!(1));
        let old_ids: Vec<String> = env.service.db.list_messages("ses_old").unwrap().into_iter().filter_map(|m| m["id"].as_str().map(str::to_owned)).collect();
        assert_eq!(old_ids, vec!["ses_old_c", "ses_old_2"]);
        assert_eq!(env.service.db.list_messages("ses_new").unwrap().len(), 3);
    }

    #[tokio::test]
    async fn messages_filter_order_limit_and_get() {
        let env = service();
        let dir = env._dir.path().to_string_lossy().into_owned();
        env.service
            .create(create_input("ses_m", &dir))
            .await
            .unwrap();
        env.store
            .insert_message(
                "ses_m",
                &json!({
                    "id": "msg_1",
                    "type": "user",
                    "text": "one",
                    "time": { "created": 1.0 }
                }),
            )
            .unwrap();
        env.store
            .insert_message(
                "ses_m",
                &json!({
                    "id": "msg_2",
                    "type": "assistant",
                    "agent": "build",
                    "model": { "providerID": "p", "id": "m" },
                    "content": [],
                    "time": { "created": 2.0 }
                }),
            )
            .unwrap();
        env.store
            .insert_message(
                "ses_m",
                &json!({
                    "id": "msg_3",
                    "type": "user",
                    "text": "three",
                    "time": { "created": 3.0 }
                }),
            )
            .unwrap();

        // OpenCode lists the newest page first unless `order=asc` is requested.
        let all = env
            .service
            .messages("ses_m", MessagesQuery::default())
            .unwrap();
        assert_eq!(all["data"].as_array().unwrap().len(), 3);
        assert_eq!(all["data"][0]["id"], json!("msg_3"));
        assert_eq!(all["data"][2]["id"], json!("msg_1"));
        assert_eq!(all["cursor"], json!({}));

        let desc = env
            .service
            .messages(
                "ses_m",
                MessagesQuery {
                    order: Some("desc".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(desc["data"][0]["id"], json!("msg_3"));

        let asc = env
            .service
            .messages(
                "ses_m",
                MessagesQuery {
                    order: Some("asc".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(asc["data"][0]["id"], json!("msg_1"));
        assert_eq!(asc["data"][2]["id"], json!("msg_3"));

        // A head page carries the cursor to its older messages; following the cursor pages through history.
        let first_page = env
            .service
            .messages(
                "ses_m",
                MessagesQuery {
                    limit: Some(2),
                    order: Some("desc".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(first_page["data"][0]["id"], json!("msg_3"));
        assert_eq!(first_page["data"][1]["id"], json!("msg_2"));
        let next = first_page["cursor"]["next"].as_str().expect("older cursor");
        assert_eq!(next, "desc:after:msg_2");
        assert!(first_page["cursor"].get("previous").is_none());
        let second_page = env
            .service
            .messages(
                "ses_m",
                MessagesQuery {
                    limit: Some(2),
                    cursor: Some(next.to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(second_page["data"].as_array().unwrap().len(), 1);
        assert_eq!(second_page["data"][0]["id"], json!("msg_1"));
        assert!(second_page["cursor"].get("next").is_none());
        assert_eq!(
            second_page["cursor"]["previous"],
            json!("desc:before:msg_1")
        );
        let newer_page = env
            .service
            .messages(
                "ses_m",
                MessagesQuery {
                    limit: Some(1),
                    cursor: Some(second_page["cursor"]["previous"].as_str().unwrap().to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(newer_page["data"][0]["id"], json!("msg_3"));

        // An unknown cursor token yields an empty page rather than restarting from the tail.
        let unknown = env
            .service
            .messages(
                "ses_m",
                MessagesQuery {
                    cursor: Some("desc:after:msg_missing".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(unknown["data"].as_array().unwrap().is_empty());
        assert_eq!(unknown["cursor"], json!({}));

        let only_users = env
            .service
            .messages(
                "ses_m",
                MessagesQuery {
                    type_filter: Some("user".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(only_users["data"].as_array().unwrap().len(), 2);

        let limited = env
            .service
            .messages(
                "ses_m",
                MessagesQuery {
                    limit: Some(1),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(limited["data"].as_array().unwrap().len(), 1);

        assert_eq!(
            env.service.message("ses_m", "msg_2").unwrap()["type"],
            json!("assistant")
        );
        let missing = env.service.message("ses_m", "msg_nope").unwrap_err();
        assert_eq!(missing.tag, "MessageNotFoundError");
    }

    #[tokio::test]
    async fn remove_deletes_children_recursively() {
        let env = service();
        let dir = env._dir.path().to_string_lossy().into_owned();
        env.service
            .create(create_input("ses_root", &dir))
            .await
            .unwrap();
        env.service
            .create(CreateSessionInput {
                id: Some("ses_kid".to_string()),
                parent_id: Some("ses_root".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        env.service
            .create(CreateSessionInput {
                id: Some("ses_grandkid".to_string()),
                parent_id: Some("ses_kid".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();

        env.service.remove("ses_root").unwrap();
        for id in ["ses_root", "ses_kid", "ses_grandkid"] {
            assert!(!env.service.session_exists(id));
            assert_eq!(env.service.get(id).unwrap_err().tag, "SessionNotFoundError");
        }
        assert!(env.store.list_messages("ses_kid").unwrap().is_empty());
    }

    #[tokio::test]
    async fn fork_copies_messages_up_to_boundary() {
        let env = service();
        let dir = env._dir.path().to_string_lossy().into_owned();
        env.service
            .create(CreateSessionInput {
                id: Some("ses_f".to_string()),
                title: Some("Original".to_string()),
                directory: Some(dir),
                ..Default::default()
            })
            .await
            .unwrap();
        for (id, created) in [("msg_a", 1.0), ("msg_b", 2.0), ("msg_c", 3.0)] {
            env.store
                .insert_message(
                    "ses_f",
                    &json!({
                        "id": id,
                        "type": "user",
                        "text": id,
                        "time": { "created": created }
                    }),
                )
                .unwrap();
        }
        let forked = env.service.fork("ses_f", Some("msg_b")).await.unwrap();
        let fork_id = forked["id"].as_str().unwrap().to_string();
        assert_eq!(forked["fork"]["sessionID"], json!("ses_f"));
        assert_eq!(
            forked["fork"]["boundary"],
            json!({ "type": "before", "messageID": "msg_b" })
        );
        assert_eq!(forked["title"], json!("Original (fork #1)"));
        let copied = env
            .service
            .messages(&fork_id, MessagesQuery::default())
            .unwrap();
        let items = copied["data"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["text"], json!("msg_a"));
        assert_ne!(items[0]["id"], json!("msg_a"));

        let through = env.service.fork("ses_f", None).await.unwrap();
        let through_id = through["id"].as_str().unwrap();
        assert_eq!(through["fork"]["boundary"]["type"], json!("through"));
        let copied = env
            .service
            .messages(through_id, MessagesQuery::default())
            .unwrap();
        assert_eq!(copied["data"].as_array().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn shell_records_message_and_events() {
        let env = service();
        let dir = env._dir.path().to_string_lossy().into_owned();
        env.service
            .create(create_input("ses_sh", &dir))
            .await
            .unwrap();
        let message = env
            .service
            .shell("ses_sh", "echo hello".to_string())
            .await
            .unwrap();
        assert_eq!(message["type"], json!("shell"));
        assert_eq!(message["status"], json!("exited"));
        assert!(
            message["output"]["output"]
                .as_str()
                .unwrap()
                .contains("hello")
        );
        let stored = env
            .service
            .message("ses_sh", message["id"].as_str().unwrap())
            .unwrap();
        assert_eq!(stored["status"], json!("exited"));
        let types: Vec<String> = env
            .store
            .list_events("ses_sh", 0)
            .unwrap()
            .into_iter()
            .filter_map(|(_, event)| event["type"].as_str().map(str::to_string))
            .collect();
        assert!(types.contains(&"session.shell.started".to_string()));
        assert!(types.contains(&"session.shell.ended".to_string()));
    }

    #[tokio::test]
    async fn switch_agent_and_model_record_messages() {
        let env = service();
        let dir = env._dir.path().to_string_lossy().into_owned();
        env.service
            .create(create_input("ses_sw", &dir))
            .await
            .unwrap();
        env.service.switch_agent("ses_sw", "plan").await.unwrap();
        assert_eq!(env.service.get("ses_sw").unwrap()["agent"], json!("plan"));
        // Selecting the same agent again is a no-op.
        env.service.switch_agent("ses_sw", "plan").await.unwrap();
        env.service
            .switch_model(
                "ses_sw",
                json!({ "providerID": "test-provider", "id": "test-model" }),
            )
            .await
            .unwrap();
        let session = env.service.get("ses_sw").unwrap();
        assert_eq!(
            session["model"],
            json!({ "id": "test-model", "providerID": "test-provider" })
        );
        let messages = env
            .service
            .messages("ses_sw", MessagesQuery::default())
            .unwrap();
        let items = messages["data"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["type"], json!("model-switched"));
        assert_eq!(items[1]["type"], json!("agent-switched"));
    }

    #[tokio::test]
    async fn active_map_roundtrip() {
        let env = service();
        let dir = env._dir.path().to_string_lossy().into_owned();
        env.service
            .create(create_input("ses_a", &dir))
            .await
            .unwrap();
        let handle = tokio::spawn(async {}).abort_handle();
        env.service.set_active("ses_a", handle);
        assert_eq!(env.service.active_ids(), vec!["ses_a".to_string()]);
        assert_eq!(
            env.service.active(),
            json!({ "data": { "ses_a": { "type": "running" } } })
        );
        env.service.clear_active("ses_a");
        assert!(env.service.active_ids().is_empty());
        assert_eq!(env.service.active(), json!({ "data": {} }));
    }

    // -------------------------------------------------------------------------------------------------
    // Legacy TypeScript database bridge and client environment
    // -------------------------------------------------------------------------------------------------

    const LEGACY_SCHEMA: &str = r#"
        CREATE TABLE session_v2 (
            id TEXT PRIMARY KEY, project_id TEXT NOT NULL, workspace_id TEXT, parent_id TEXT,
            fork_session_id TEXT, fork_boundary TEXT, slug TEXT NOT NULL, directory TEXT NOT NULL,
            path TEXT, title TEXT, version TEXT NOT NULL, share_url TEXT,
            summary_additions INTEGER, summary_deletions INTEGER, summary_files INTEGER, summary_diffs TEXT,
            metadata TEXT, cost REAL DEFAULT 0 NOT NULL,
            tokens_input INTEGER DEFAULT 0 NOT NULL, tokens_output INTEGER DEFAULT 0 NOT NULL,
            tokens_reasoning INTEGER DEFAULT 0 NOT NULL, tokens_cache_read INTEGER DEFAULT 0 NOT NULL,
            tokens_cache_write INTEGER DEFAULT 0 NOT NULL, revert TEXT, permission TEXT, agent TEXT,
            model TEXT, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL,
            time_compacting INTEGER, time_archived INTEGER, time_suspended INTEGER,
            resume_attempts INTEGER, time_idle INTEGER, time_viewed INTEGER, idle_outcome TEXT,
            time_busy INTEGER
        );
        CREATE TABLE session_message (
            id TEXT PRIMARY KEY, session_id TEXT NOT NULL, type TEXT NOT NULL, seq INTEGER NOT NULL,
            time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL
        );
        CREATE TABLE session_part (
            message_id TEXT NOT NULL, session_id TEXT NOT NULL, ordinal INTEGER NOT NULL,
            type TEXT NOT NULL, call_id TEXT, time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL, data TEXT NOT NULL, PRIMARY KEY (message_id, ordinal)
        );
        CREATE INDEX session_message_session_seq_idx ON session_message(session_id, seq);
    "#;

    struct LegacyFixture {
        dir: tempfile::TempDir,
        path: PathBuf,
        legacy: Arc<crate::legacy::LegacyDb>,
    }

    fn legacy_file(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join("legacy-opencode.db")
    }

    fn open_legacy(path: &Path) -> rusqlite::Connection {
        rusqlite::Connection::open(path).unwrap()
    }

    fn init_legacy_schema(path: &Path) {
        let conn = open_legacy(path);
        conn.execute_batch(LEGACY_SCHEMA).unwrap();
    }

    fn insert_legacy_session(
        conn: &rusqlite::Connection,
        id: &str,
        parent: Option<&str>,
        title: &str,
        directory: &str,
        updated: i64,
    ) {
        conn.execute(
            "INSERT INTO session_v2 (id, project_id, parent_id, slug, directory, title, version, agent, model, permission, metadata, revert, cost, tokens_input, tokens_output, tokens_reasoning, tokens_cache_read, tokens_cache_write, time_created, time_updated, idle_outcome)
             VALUES (?1, 'tsproj', ?2, 'slug', ?3, ?4, '2.5.1', 'build', ?5, ?6, ?7, ?8, 0.25, 10, 20, 3, 4, 5, ?9, ?10, 'succeeded')",
            rusqlite::params![
                id,
                parent,
                directory,
                title,
                json!({ "providerID": "fake", "id": "m" }).to_string(),
                json!([{ "permission": "edit", "pattern": "*", "action": "ask" }]).to_string(),
                json!({ "legacy": true }).to_string(),
                json!({ "messageID": "msg_legacy_a" }).to_string(),
                updated - 1000,
                updated
            ],
        )
        .unwrap();
    }

    fn insert_legacy_message(
        conn: &rusqlite::Connection,
        session_id: &str,
        id: &str,
        kind: &str,
        seq: i64,
        created: i64,
        data: Value,
    ) {
        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
            rusqlite::params![id, session_id, kind, seq, created, data.to_string()],
        )
        .unwrap();
    }

    fn insert_legacy_part(
        conn: &rusqlite::Connection,
        session_id: &str,
        message_id: &str,
        ordinal: i64,
        data: Value,
    ) {
        conn.execute(
            "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data) VALUES (?1, ?2, ?3, ?4, NULL, 1, 1, ?5)",
            rusqlite::params![message_id, session_id, ordinal, data["type"].as_str().unwrap_or("text"), data.to_string()],
        )
        .unwrap();
    }

    fn legacy_fixture() -> LegacyFixture {
        let dir = tempfile::tempdir().unwrap();
        let path = legacy_file(&dir);
        init_legacy_schema(&path);
        let legacy = Arc::new(crate::legacy::LegacyDb::open(&path).unwrap());
        let conn = open_legacy(&path);
        let work = dir.path().join("work").to_string_lossy().into_owned();
        insert_legacy_session(&conn, "ses_legacy_a", None, "Old chat alpha", &work, 2_000);
        insert_legacy_session(&conn, "ses_legacy_b", Some("ses_legacy_a"), "Old child beta", &work, 1_500);
        insert_legacy_session(&conn, "ses_legacy_archived", None, "Archived gamma", &work, 1_900);
        conn.execute(
            "UPDATE session_v2 SET time_archived = 1900 WHERE id = 'ses_legacy_archived'",
            [],
        )
        .unwrap();
        insert_legacy_message(
            &conn,
            "ses_legacy_a",
            "msg_legacy_u",
            "user",
            1,
            1_000,
            json!({ "time": { "created": 1000 }, "text": "old question", "files": [], "agents": [] }),
        );
        insert_legacy_message(
            &conn,
            "ses_legacy_a",
            "msg_legacy_a",
            "assistant",
            2,
            1_100,
            json!({
                "time": { "created": 1100, "completed": 1200 },
                "agent": "build",
                "model": { "providerID": "fake", "id": "m" },
                "content": [],
                "finish": "stop"
            }),
        );
        insert_legacy_part(
            &conn,
            "ses_legacy_a",
            "msg_legacy_a",
            1,
            json!({ "type": "text", "text": "old answer" }),
        );
        insert_legacy_part(
            &conn,
            "ses_legacy_a",
            "msg_legacy_a",
            0,
            json!({ "type": "reasoning", "text": "old thinking" }),
        );
        LegacyFixture { dir, path, legacy }
    }

    fn service_with_legacy(
        fixture: &LegacyFixture,
        store: Store,
    ) -> SessionService {
        let config = ConfigService::load(fixture.dir.path()).unwrap();
        let events = EventBus::new();
        let providers = Providers::new(config.clone());
        let tools = ToolRegistry::with_builtins();
        let permissions = PermissionService::new(config.clone(), events.clone());
        SessionService::new(store, config, events, providers, tools, permissions)
            .with_legacy(Some(fixture.legacy.clone()))
    }

    fn reload_legacy(fixture: &LegacyFixture) -> Arc<crate::legacy::LegacyDb> {
        Arc::new(crate::legacy::LegacyDb::open(&fixture.path).unwrap())
    }

    fn file_digest(path: &Path) -> Vec<u8> {
        std::fs::read(path).unwrap()
    }

    #[test]
    fn legacy_sessions_list_get_and_messages_pages() {
        let fixture = legacy_fixture();
        let service = service_with_legacy(&fixture, Store::open_memory().unwrap());

        let listed = service.list(ListQuery::default()).unwrap();
        let ids: Vec<&str> = listed["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|session| session["id"].as_str())
            .collect();
        assert!(ids.contains(&"ses_legacy_a"));
        assert!(ids.contains(&"ses_legacy_b"));
        assert!(ids.contains(&"ses_legacy_archived"));
        assert!(ids.windows(2).all(|pair| {
            let updated = |value: &str| {
                listed["data"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|session| session["id"] == value)
                    .and_then(|session| session["time"]["updated"].as_f64())
                    .unwrap()
            };
            updated(pair[0]) >= updated(pair[1])
        }));

        let active = service
            .list(ListQuery {
                archived: Some(false),
                ..Default::default()
            })
            .unwrap();
        assert!(
            active["data"]
                .as_array()
                .unwrap()
                .iter()
                .all(|session| session["id"] != "ses_legacy_archived")
        );
        let archived = service
            .list(ListQuery {
                archived: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(archived["data"].as_array().unwrap().len(), 1);

        let searched = service
            .list(ListQuery {
                search: Some("alpha".to_string()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(searched["data"].as_array().unwrap().len(), 1);
        assert_eq!(searched["data"][0]["id"], "ses_legacy_a");

        let children = service
            .list(ListQuery {
                parent_id: Some(Some("ses_legacy_a".to_string())),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(children["data"].as_array().unwrap().len(), 1);
        assert_eq!(children["data"][0]["id"], "ses_legacy_b");

        let session = service.get("ses_legacy_a").unwrap();
        assert_eq!(session["title"], "Old chat alpha");
        assert_eq!(session["model"]["providerID"], "fake");
        assert_eq!(session["tokens"]["input"], 10.0);
        assert_eq!(session["tokens"]["cache"]["write"], 5.0);
        assert_eq!(session["outcome"], "succeeded");
        assert_eq!(session["permissions"][0]["permission"], "edit");
        assert_eq!(session["metadata"]["legacy"], true);
        assert_eq!(session["revert"]["messageID"], "msg_legacy_a");
        assert_eq!(session["location"]["directory"], fixture.dir.path().join("work").to_string_lossy().as_ref());

        let messages = service
            .messages("ses_legacy_a", MessagesQuery::default())
            .unwrap();
        let items = messages["data"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["id"], "msg_legacy_a");
        assert_eq!(items[0]["content"][0]["type"], "reasoning");
        assert_eq!(items[0]["content"][1]["type"], "text");
        assert_eq!(items[0]["content"][1]["text"], "old answer");
        assert_eq!(items[1]["id"], "msg_legacy_u");
        assert_eq!(items[1]["type"], "user");
        assert_eq!(items[1]["text"], "old question");

        let ascending = service
            .messages(
                "ses_legacy_a",
                MessagesQuery {
                    order: Some("asc".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        let items = ascending["data"].as_array().unwrap();
        assert_eq!(items[0]["id"], "msg_legacy_u");
        assert_eq!(items[1]["id"], "msg_legacy_a");

        let legacy_head = service
            .messages(
                "ses_legacy_a",
                MessagesQuery {
                    limit: Some(1),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(legacy_head["data"][0]["id"], "msg_legacy_a");
        let legacy_next = legacy_head["cursor"]["next"]
            .as_str()
            .expect("legacy older cursor");
        assert_eq!(legacy_next, "desc:after:msg_legacy_a");
        let legacy_older = service
            .messages(
                "ses_legacy_a",
                MessagesQuery {
                    limit: Some(1),
                    cursor: Some(legacy_next.to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(legacy_older["data"][0]["id"], "msg_legacy_u");
        assert!(legacy_older["cursor"].get("next").is_none());
        assert_eq!(
            legacy_older["cursor"]["previous"],
            json!("desc:before:msg_legacy_u")
        );

        let newest = service
            .messages(
                "ses_legacy_a",
                MessagesQuery {
                    limit: Some(1),
                    order: Some("desc".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(newest["data"].as_array().unwrap().len(), 1);
        assert_eq!(newest["data"][0]["id"], "msg_legacy_a");

        let oldest = service
            .messages(
                "ses_legacy_a",
                MessagesQuery {
                    limit: Some(1),
                    order: Some("asc".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(oldest["data"][0]["id"], "msg_legacy_u");

        let assistant_only = service
            .messages(
                "ses_legacy_a",
                MessagesQuery {
                    type_filter: Some("assistant".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(assistant_only["data"].as_array().unwrap().len(), 1);
        assert_eq!(assistant_only["data"][0]["id"], "msg_legacy_a");

        let one = service.message("ses_legacy_a", "msg_legacy_a").unwrap();
        assert_eq!(one["content"][1]["text"], "old answer");
        let missing = service.message("ses_legacy_a", "msg_missing").unwrap_err();
        assert_eq!(missing.tag, "MessageNotFoundError");
    }

    #[tokio::test]
    async fn legacy_prompt_materializes_once_without_touching_typescript_database() {
        let fixture = legacy_fixture();
        let before = file_digest(&fixture.path);
        let store = Store::open_memory().unwrap();
        let service = service_with_legacy(&fixture, store.clone());

        let item = service
            .prompt(
                "ses_legacy_a",
                PromptRequest {
                    id: Some("msg_new".to_string()),
                    text: "continue this chat".to_string(),
                    resume: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(item["id"], "msg_new");
        assert_eq!(item["type"], "user");

        let native = service.db.get_session("ses_legacy_a").unwrap().unwrap();
        assert_eq!(native["title"], "Old chat alpha");
        assert_eq!(service.db.list_messages("ses_legacy_a").unwrap().len(), 2);

        // A second write does not duplicate the imported transcript.
        service
            .prompt(
                "ses_legacy_a",
                PromptRequest {
                    id: Some("msg_new_2".to_string()),
                    text: "again".to_string(),
                    resume: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(service.db.list_messages("ses_legacy_a").unwrap().len(), 2);
        assert_eq!(file_digest(&fixture.path), before);

        // Synthetic/compact/shell writes materialize a legacy session before writing too.
        service
            .compact("ses_legacy_b")
            .await
            .unwrap();
        assert!(service.db.get_session("ses_legacy_b").unwrap().is_some());
        assert_eq!(file_digest(&fixture.path), before);
    }

    #[tokio::test]
    async fn legacy_parent_children_and_environment_upload() {
        let fixture = legacy_fixture();
        let before = file_digest(&fixture.path);
        let store = Store::open_memory().unwrap();
        let service = service_with_legacy(&fixture, store);

        let child = service
            .create(CreateSessionInput {
                id: Some("ses_child_of_legacy".to_string()),
                parent_id: Some("ses_legacy_a".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(child["parentID"], "ses_legacy_a");
        let expected = fixture.dir.path().join("work").to_string_lossy().into_owned();
        assert_eq!(child["location"]["directory"], expected);

        let variables = HashMap::from([
            ("OPENCODE_E2E_VAR".to_string(), "legacy-env".to_string()),
            ("SECOND".to_string(), "two".to_string()),
        ]);
        service
            .set_environment("ses_legacy_a", variables.clone())
            .unwrap();
        let mut loaded = service.environment("ses_legacy_a");
        loaded.sort();
        assert_eq!(
            loaded,
            vec![
                ("OPENCODE_E2E_VAR".to_string(), "legacy-env".to_string()),
                ("SECOND".to_string(), "two".to_string()),
            ]
        );
        let missing = service
            .set_environment("ses_missing", variables)
            .unwrap_err();
        assert_eq!(missing.tag, "SessionNotFoundError");
        assert_eq!(file_digest(&fixture.path), before);
    }

    #[tokio::test]
    async fn removing_legacy_sessions_tombstones_them_across_restarts() {
        let fixture = legacy_fixture();
        let before = file_digest(&fixture.path);
        let dir = tempfile::tempdir().unwrap();
        let native_path = dir.path().join("native.db");
        let store = Store::open(&native_path).unwrap();
        let service = service_with_legacy(&fixture, store);

        // Materialize a copy first: deleting it must not resurrect the legacy row.
        service
            .prompt(
                "ses_legacy_a",
                PromptRequest {
                    text: "hi".to_string(),
                    resume: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        service.remove("ses_legacy_a").unwrap();
        assert_eq!(service.get("ses_legacy_a").unwrap_err().tag, "SessionNotFoundError");
        let listed = service.list(ListQuery::default()).unwrap();
        let ids: Vec<&str> = listed["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|session| session["id"].as_str())
            .collect();
        assert!(!ids.contains(&"ses_legacy_a"));
        assert!(!ids.contains(&"ses_legacy_b"), "legacy descendants are hidden too");
        assert!(ids.contains(&"ses_legacy_archived"));
        assert_eq!(file_digest(&fixture.path), before);

        // The tombstone lives in the native KV store and survives a fresh service instance.
        let reopened = Store::open(&native_path).unwrap();
        let config = ConfigService::load(fixture.dir.path()).unwrap();
        let events = EventBus::new();
        let providers = Providers::new(config.clone());
        let tools = ToolRegistry::with_builtins();
        let permissions = PermissionService::new(config.clone(), events.clone());
        let next = SessionService::new(reopened, config, events, providers, tools, permissions)
            .with_legacy(Some(reload_legacy(&fixture)));
        assert_eq!(next.get("ses_legacy_a").unwrap_err().tag, "SessionNotFoundError");
        let listed = next.list(ListQuery::default()).unwrap();
        assert!(
            listed["data"]
                .as_array()
                .unwrap()
                .iter()
                .all(|session| session["id"] != "ses_legacy_a")
        );
    }

    #[tokio::test]
    async fn stopping_clean_or_legacy_sessions_still_emits_idle_status() {
        let fixture = legacy_fixture();
        let service = service_with_legacy(&fixture, Store::open_memory().unwrap());
        let mut events = service.events.subscribe();
        // Legacy parent + child are not native rows, so there is nothing in the native store to clean.
        service.stop_tree("ses_legacy_a", "user").await.unwrap();
        let mut idle = HashSet::new();
        while let Ok(raw) = events.try_recv() {
            if let Ok(event) = serde_json::from_str::<Value>(&raw)
                && event.get("type").and_then(Value::as_str) == Some("session.status")
                && event.pointer("/data/status/type").and_then(Value::as_str) == Some("idle")
                && let Some(id) = event.pointer("/data/sessionID").and_then(Value::as_str)
            {
                idle.insert(id.to_string());
            }
        }
        assert!(idle.contains("ses_legacy_a"));
        assert!(idle.contains("ses_legacy_b"));
    }

    #[tokio::test]
    async fn uploaded_environment_reaches_session_shell() {
        let env = service();
        let dir = env._dir.path().to_string_lossy().into_owned();
        env.service
            .create(create_input("ses_env", &dir))
            .await
            .unwrap();
        env.service
            .set_environment(
                "ses_env",
                HashMap::from([("OPENCODE_TEST_ENV".to_string(), "value-from-client".to_string())]),
            )
            .unwrap();
        #[cfg(windows)]
        let command = "Write-Output \"$env:OPENCODE_TEST_ENV $env:OPENCODE_SESSION_ID\"".to_string();
        #[cfg(not(windows))]
        let command = "printf '%s %s' \"$OPENCODE_TEST_ENV\" \"$OPENCODE_SESSION_ID\"".to_string();
        let message = env.service.shell("ses_env", command).await.unwrap();
        let output = message["output"]["output"].as_str().unwrap();
        assert!(output.contains("value-from-client"), "output was: {output}");
        assert!(output.contains("ses_env"), "output was: {output}");

        env.service
            .set_environment("ses_env", HashMap::new())
            .unwrap();
        assert!(env.service.environment("ses_env").is_empty());
    }

    #[test]
    fn legacy_message_pages_use_message_id_index_not_session_part_scan() {
        let dir = tempfile::tempdir().unwrap();
        let path = legacy_file(&dir);
        init_legacy_schema(&path);
        {
            let mut conn = open_legacy(&path);
            let tx = conn.transaction().unwrap();
            let work = dir.path().to_string_lossy().into_owned();
            insert_legacy_session(&tx, "ses_small", None, "Small", &work, 5_000);
            insert_legacy_session(&tx, "ses_bulk", None, "Bulk", &work, 4_000);
            for i in 0..5_000i64 {
                let id = format!("msg_bulk_{i}");
                tx.execute(
                    "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES (?1, 'ses_bulk', 'assistant', ?2, 1, 1, ?3)",
                    rusqlite::params![id, i, json!({ "time": { "created": i }, "content": [] }).to_string()],
                )
                .unwrap();
                tx.execute(
                    "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data) VALUES (?1, 'ses_bulk', 0, 'text', NULL, 1, 1, ?2)",
                    rusqlite::params![id, json!({ "type": "text", "text": "bulk" }).to_string()],
                )
                .unwrap();
            }
            for i in 0..30i64 {
                let id = format!("msg_small_{i}");
                tx.execute(
                    "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) VALUES (?1, 'ses_small', 'assistant', ?2, 1, 1, ?3)",
                    rusqlite::params![id, i, json!({ "time": { "created": i }, "content": [] }).to_string()],
                )
                .unwrap();
                tx.execute(
                    "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data) VALUES (?1, 'ses_small', 0, 'text', NULL, 1, 1, ?2)",
                    rusqlite::params![id, json!({ "type": "text", "text": format!("small {i}") }).to_string()],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        let fixture = LegacyFixture {
            legacy: Arc::new(crate::legacy::LegacyDb::open(&path).unwrap()),
            path,
            dir,
        };
        let started = std::time::Instant::now();
        let page = fixture.legacy.messages_page("ses_small", Some(10), true, None);
        assert_eq!(page.len(), 10);
        assert_eq!(page[0]["id"], "msg_small_29");
        assert_eq!(page[9]["id"], "msg_small_20");
        assert_eq!(page[0]["content"][0]["text"], "small 29");
        let one = fixture.legacy.message("ses_small", "msg_small_15").unwrap();
        assert_eq!(one["content"][0]["text"], "small 15");
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "legacy page read took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn fake_update_accepts_normalized_original_from_api() {
        let env = service();
        env.service.db.upsert_session(&json!({"id":"s"})).unwrap();
        let stored = json!({"id":"a","type":"user","text":"real","time":{"created":1.0}});
        env.service.db.insert_message("s", &stored).unwrap();
        let from_api = json!({"id":"a","type":"user","text":"real","time":{"created":1}});
        let edited = env
            .service
            .fake_update_message("s", "a", json!({"text":"one","__original":from_api}))
            .unwrap();
        assert_eq!(edited["text"], "one");
        assert_eq!(edited["time"]["created"], 1.0);
    }

    #[tokio::test]
    async fn team_chat_channels_messages_and_toggles_are_scoped_to_root() {
        let env = service();
        let svc = &env.service;
        svc.db
            .upsert_session(&json!({"id":"root","agent":"build"}))
            .unwrap();
        svc.db
            .upsert_session(&json!({"id":"child","agent":"explore","parentID":"root"}))
            .unwrap();
        let listed = svc.team_chats("child").unwrap();
        assert_eq!(listed["rootSessionID"], "root");
        assert_eq!(listed["data"].as_array().unwrap().len(), 1);
        assert_eq!(listed["data"][0]["kind"], "global");
        let global_id = listed["data"][0]["id"].as_str().unwrap().to_owned();
        let branch = svc
            .team_chat_create("root", &json!({"kind":"branch","branchKey":"root/child","title":"Child branch"}))
            .unwrap();
        let branch_id = branch["data"]["id"].as_str().unwrap().to_owned();
        let sent = svc
            .team_chat_send("child", &global_id, &json!({"text":"hello team","senderKind":"user"}))
            .unwrap();
        assert_eq!(sent["data"]["text"], "hello team");
        let messages = svc.team_chat_messages("root", &global_id, 50).unwrap();
        assert_eq!(messages["data"].as_array().unwrap().len(), 1);
        let updated = svc
            .team_chat_update("root", &branch_id, &json!({"muted": true}))
            .unwrap();
        assert_eq!(updated["data"]["muted"], true);
        assert_eq!(svc.team_chat_update("root", &branch_id, &json!({"enabled": false})).unwrap()["data"]["enabled"], false);
        assert_eq!(
            svc.team_chat_send("root", &branch_id, &json!({"text":"blocked"})).unwrap_err().status.as_u16(),
            409
        );
        assert_eq!(
            svc.team_chat_send("root", "missing", &json!({"text":"x"})).unwrap_err().status.as_u16(),
            404
        );
        svc.team_chat_update("root", &branch_id, &json!({"enabled": true})).unwrap();
        let delivered = svc.take_team_chat_messages("child").expect("pending team messages");
        assert!(delivered.contains("hello team"), "{delivered}");
        assert!(svc.take_team_chat_messages("child").is_none());
        assert!(svc.take_team_chat_messages("root").unwrap().contains("hello team"));
    }

    #[tokio::test]
    async fn pause_and_resume_require_an_active_session() {
        let env = service();
        let svc = &env.service;
        svc.db.upsert_session(&json!({"id":"s"})).unwrap();
        assert_eq!(svc.pause_session("s").unwrap_err().status.as_u16(), 409);
        svc.set_active("s", tokio::spawn(async {}).abort_handle());
        assert_eq!(svc.pause_session("s").unwrap()["data"]["paused"], true);
        assert_eq!(svc.resume_session("s").unwrap()["data"]["paused"], false);
        svc.clear_active("s");
    }

    #[tokio::test]
    async fn live_edit_queues_only_for_active_sessions() {
        let env = service();
        let svc = &env.service;
        svc.db.upsert_session(&json!({"id":"s"})).unwrap();
        assert_eq!(
            svc.live_edit_message("s", "m", &json!({"type":"reasoning","text":"x"}))
                .unwrap_err()
                .status
                .as_u16(),
            409
        );
        svc.set_active("s", tokio::spawn(async {}).abort_handle());
        let queued = svc
            .live_edit_message("s", "m", &json!({"type":"reasoning","ordinal":0,"text":"new thought"}))
            .unwrap();
        assert_eq!(queued["data"]["queued"], true);
        assert_eq!(
            svc.live_edit_message("s", "m", &json!({"type":"tool","text":"x"}))
                .unwrap_err()
                .status
                .as_u16(),
            400
        );
        svc.clear_active("s");
    }

    #[tokio::test]
    async fn continue_requires_idle_assistant_and_prefill_capability() {
        let env = service();
        let svc = &env.service;
        svc.db
            .upsert_session(&json!({"id":"s","model":{"providerID":"anthropic","id":"claude"}}))
            .unwrap();
        svc.db
            .insert_message("s", &json!({"id":"u","type":"user","text":"hi"}))
            .unwrap();
        assert_eq!(svc.continue_assistant("s", "u").unwrap_err().status.as_u16(), 400);
        assert_eq!(svc.continue_assistant("s", "missing").unwrap_err().status.as_u16(), 404);
        svc.db
            .upsert_session(&json!({"id":"o","model":{"providerID":"openai","id":"gpt"}}))
            .unwrap();
        svc.db
            .insert_message(
                "o",
                &json!({"id":"a","type":"assistant","content":[{"type":"text","text":"hello"}]}),
            )
            .unwrap();
        let unsupported = svc.continue_assistant("o", "a").unwrap_err();
        assert_eq!(unsupported.status.as_u16(), 422);
        assert_eq!(unsupported.tag, "PrefillUnsupported");
    }

    #[tokio::test]
    async fn continue_clears_interrupted_error_marker_before_regenerating() {
        let env = service();
        let svc = &env.service;
        let sid = "ses_prefill_clear_test";
        svc.db
            .upsert_session(&json!({"id": sid, "model": {"providerID": "anthropic", "id": "claude"}}))
            .unwrap();
        svc.db
            .insert_message(
                sid,
                &json!({
                    "id": "a",
                    "type": "assistant",
                    "finish": "error",
                    "error": {"type": "aborted", "message": "Step interrupted"},
                    "content": [{"type": "text", "text": "partial"}],
                }),
            )
            .unwrap();
        svc.continue_assistant(sid, "a").unwrap();
        let message = svc.db.get_message(sid, "a").unwrap().unwrap();
        assert!(message.get("error").is_none(), "interrupted marker must disappear when regeneration starts");
        assert!(message.get("retry").is_none());
    }

    #[tokio::test]
    async fn fake_undo_survives_reopen_and_reset_keeps_new_messages() {
        let mut env = service();
        let path = env._dir.path().join("fake.sqlite");
        let store = Store::open(&path).unwrap();
        let model = json!({"id":"test-model","providerID":"test-provider"});
        store
            .upsert_session(&json!({"id":"s","agent":"plan","model":model}))
            .unwrap();
        let first = json!({"id":"a","type":"user","text":"real","time":{"created":1}});
        store.insert_message("s", &first).unwrap();
        env.service.db = store;
        let edited = env
            .service
            .fake_update_message("s", "a", json!({"text":"one","__original":first}))
            .unwrap();
        assert!(edited.get("__original").is_none());
        env.service.fake_delete_message("s", "a").unwrap();
        let later = json!({"id":"b","type":"user","text":"later","time":{"created":2}});
        env.service.db.insert_message("s", &later).unwrap();
        env.service.db = Store::open_memory().unwrap();
        env.service.db = Store::open(&path).unwrap();
        env.service.fake_undo("s").unwrap();
        assert_eq!(
            env.service.db.list_messages("s").unwrap(),
            [edited, later.clone()]
        );
        let reply = env
            .service
            .fake_insert_message("s", json!({"type":"assistant","text":"ok"}), Some("a"))
            .unwrap();
        assert_eq!(reply["model"], model);
        assert_eq!(reply["agent"], "plan");
        assert!(reply["time"]["completed"].is_number());
        assert_eq!(reply["content"][0]["text"], "ok");
        env.service.fake_reset("s").unwrap();
        env.service.fake_undo("s").unwrap();
        assert_eq!(env.service.db.list_messages("s").unwrap(), [first, later]);
    }

    #[tokio::test]
    async fn fake_rejects_invalid_stale_active_and_foreign_edits_atomically() {
        let env = service();
        let svc = &env.service;
        let db = &env.store;
        for id in ["s", "other"] {
            db.upsert_session(&json!({"id":id})).unwrap();
        }
        let first = json!({"id":"a","type":"user","text":"initial"});
        db.insert_message("s", &first).unwrap();
        for invalid in [
            json!(null),
            json!({"type":"unknown"}),
            json!({"type":"user","text":2}),
            json!({"type":"assistant","content":[{"type":"text","text":false}]}),
        ] {
            assert_eq!(
                svc.fake_insert_message("s", invalid, None)
                    .unwrap_err()
                    .status,
                400
            );
        }
        assert_eq!(
            svc.fake_insert_message("other", first.clone(), None)
                .unwrap_err()
                .status,
            409
        );
        assert_eq!(
            svc.fake_update_message("s", "a", json!({"__original":{},"text":"stale"}))
                .unwrap_err()
                .status,
            409
        );
        svc.set_active("s", tokio::spawn(async {}).abort_handle());
        assert_eq!(svc.fake_delete_message("s", "a").unwrap_err().status, 409);
        svc.clear_active("s");
        assert!(db.list_events("s", 0).unwrap().is_empty());
        svc.fake_delete_message("s", "a").unwrap();
        let fake = svc
            .fake_insert_message("s", json!({"text":"second"}), None)
            .unwrap();
        db.insert_message("other", &first).unwrap();
        let events = db.list_events("s", 0).unwrap();
        assert_eq!(svc.fake_reset("s").unwrap_err().status, 409);
        assert_eq!(db.list_events("s", 0).unwrap(), events);
        assert_eq!(db.list_messages("s").unwrap(), [fake]);
        assert_eq!(db.list_messages("other").unwrap(), [first.clone()]);
        db.delete_message("other", "a").unwrap();
        svc.fake_reset("s").unwrap();
        assert_eq!(db.list_messages("s").unwrap(), [first]);
    }

    #[tokio::test]
    async fn fake_insert_after_and_reset_restore_and_clean_kv() {
        let env = service();
        let dir = env._dir.path().to_string_lossy().into_owned();
        env.service
            .create(create_input("ses_fake", &dir))
            .await
            .unwrap();
        for (id, created) in [("msg_a", 1.0), ("msg_b", 2.0), ("msg_c", 3.0)] {
            env.store
                .insert_message(
                    "ses_fake",
                    &json!({
                        "id": id,
                        "type": "user",
                        "text": id,
                        "time": { "created": created }
                    }),
                )
                .unwrap();
        }
        env.service
            .fake_insert_message(
                "ses_fake",
                json!({ "id": "msg_mid", "type": "user", "text": "between" }),
                Some("msg_a"),
            )
            .unwrap();
        let ids = |store: &Store| -> Vec<String> {
            store
                .list_messages("ses_fake")
                .unwrap()
                .iter()
                .filter_map(|message| message["id"].as_str().map(str::to_owned))
                .collect()
        };
        assert_eq!(
            ids(&env.store),
            vec!["msg_a", "msg_mid", "msg_b", "msg_c"]
        );
        env.service.fake_reset("ses_fake").unwrap();
        assert_eq!(ids(&env.store), vec!["msg_a", "msg_b", "msg_c"]);
        let kv = env.store.kv_get("fake_originals").unwrap().unwrap();
        assert!(!kv.as_object().unwrap().contains_key("ses_fake"));
        let events = env.store.list_events("ses_fake", 0).unwrap();
        assert!(events.iter().any(|(_, event)| {
            event["type"] == json!("message.deleted")
                && event["data"]["messageID"] == json!("msg_mid")
        }));
    }

    #[tokio::test]
    async fn fake_update_delete_and_reset_restore_messages() {
        let env = service();
        let dir = env._dir.path().to_string_lossy().into_owned();
        env.service
            .create(create_input("ses_fake2", &dir))
            .await
            .unwrap();
        for (id, created) in [("msg_a", 1.0), ("msg_b", 2.0), ("msg_c", 3.0)] {
            env.store
                .insert_message(
                    "ses_fake2",
                    &json!({
                        "id": id,
                        "type": "user",
                        "text": id,
                        "time": { "created": created }
                    }),
                )
                .unwrap();
        }
        env.service
            .fake_update_message(
                "ses_fake2",
                "msg_a",
                json!({ "type": "user", "text": "edited" }),
            )
            .unwrap();
        env.service
            .fake_delete_message("ses_fake2", "msg_b")
            .unwrap();
        let fake_messages = env.store.list_messages("ses_fake2").unwrap();
        assert_eq!(fake_messages.len(), 2);
        assert_eq!(fake_messages[0]["text"], json!("edited"));
        assert_eq!(fake_messages[0]["fake"], json!(true));

        env.service.fake_reset("ses_fake2").unwrap();
        let restored = env.store.list_messages("ses_fake2").unwrap();
        let restored_ids: Vec<&str> = restored
            .iter()
            .filter_map(|message| message["id"].as_str())
            .collect();
        assert_eq!(restored_ids, vec!["msg_a", "msg_b", "msg_c"]);
        assert_eq!(restored[0]["text"], json!("msg_a"));
        assert!(restored[0].get("fake").is_none());
        let kv = env.store.kv_get("fake_originals").unwrap().unwrap();
        assert!(!kv.as_object().unwrap().contains_key("ses_fake2"));
        let events = env.store.list_events("ses_fake2", 0).unwrap();
        assert!(events.iter().any(|(_, event)| {
            event["type"] == json!("message.updated")
                && event["data"]["messageID"] == json!("msg_a")
                && event["data"]["message"]["text"] == json!("msg_a")
        }));
    }

    #[tokio::test]
    async fn view_and_revert_stage_clear_commit() {
        let env = service();
        let dir = env._dir.path().to_string_lossy().into_owned();
        env.service
            .create(create_input("ses_rev", &dir))
            .await
            .unwrap();
        for (id, created) in [("msg_1", 1.0), ("msg_2", 2.0), ("msg_3", 3.0)] {
            env.store
                .insert_message(
                    "ses_rev",
                    &json!({
                        "id": id,
                        "type": "user",
                        "text": id,
                        "time": { "created": created }
                    }),
                )
                .unwrap();
        }
        env.service.view("ses_rev", Some(123.0)).unwrap();
        assert_eq!(env.store.get_session("ses_rev").unwrap().unwrap()["time"]["viewed"], json!(123.0));

        let staged = env.service.revert_stage("ses_rev", "msg_2", None).unwrap();
        assert_eq!(staged["messageID"], json!("msg_2"));
        assert_eq!(env.service.get("ses_rev").unwrap()["revert"]["messageID"], json!("msg_2"));
        assert_eq!(env.store.list_messages("ses_rev").unwrap().len(), 3);
        let fork = env.service.fork("ses_rev", None).await.unwrap();
        assert_eq!(env.store.list_messages(fork["id"].as_str().unwrap()).unwrap().len(), 1);

        env.service.revert_clear("ses_rev").unwrap();
        assert!(env.service.get("ses_rev").unwrap().get("revert").is_none());

        env.service.revert_stage("ses_rev", "msg_2", Some(true)).unwrap();
        let committed = env.service.revert_commit("ses_rev").unwrap();
        assert_eq!(committed["removed"], json!(2));
        assert_eq!(committed["to"], json!("msg_2"));
        let remaining: Vec<String> = env
            .store
            .list_messages("ses_rev")
            .unwrap()
            .iter()
            .filter_map(|message| message["id"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(remaining, vec!["msg_1"]);
        assert!(env.service.get("ses_rev").unwrap().get("revert").is_none());
        let events = env.store.list_events("ses_rev", 0).unwrap();
        let types: Vec<&str> = events
            .iter()
            .filter_map(|(_, event)| event["type"].as_str())
            .collect();
        assert!(types.contains(&"session.viewed"));
        assert!(types.contains(&"session.revert.staged"));
        assert!(types.contains(&"session.revert.cleared"));
        assert!(types.contains(&"session.revert.committed"));
    }

    #[tokio::test]
    async fn storage_delete_native_tombstones_legacy_copy() {
        let fixture = legacy_fixture();
        let before = file_digest(&fixture.path);
        let service = service_with_legacy(&fixture, Store::open_memory().unwrap());
        service
            .prompt(
                "ses_legacy_a",
                PromptRequest {
                    text: "hi".to_string(),
                    resume: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(service.session_exists("ses_legacy_a"));
        let deleted = service
            .storage_delete_native(&["ses_legacy_a".to_string()])
            .unwrap();
        assert_eq!(deleted, 1);
        assert!(!service.session_exists("ses_legacy_a"));
        assert_eq!(
            service.get("ses_legacy_a").unwrap_err().tag,
            "SessionNotFoundError"
        );
        let listed = service.list(ListQuery::default()).unwrap();
        let ids: Vec<&str> = listed["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|session| session["id"].as_str())
            .collect();
        assert!(!ids.contains(&"ses_legacy_a"));
        assert!(!ids.contains(&"ses_legacy_b"));
        assert_eq!(file_digest(&fixture.path), before);
    }

    async fn settled_legacy_service(fixture: &LegacyFixture) -> SessionService {
        let service = service_with_legacy(fixture, Store::open_memory().unwrap());
        service.materialize_legacy("ses_legacy_a").unwrap();
        service
    }

    #[tokio::test]
    async fn legacy_sync_pulls_external_opencode_changes_into_native() {
        let fixture = legacy_fixture();
        let service = settled_legacy_service(&fixture).await;
        {
            let conn = open_legacy(&fixture.path);
            conn.execute(
                "UPDATE session_v2 SET title = 'Edited in OpenCode', time_updated = 5000
                 WHERE id = 'ses_legacy_a'",
                [],
            )
            .unwrap();
            insert_legacy_message(
                &conn,
                "ses_legacy_a",
                "msg_external",
                "assistant",
                20,
                4500,
                json!({
                    "time": { "created": 4500, "completed": 4600 },
                    "agent": "build",
                    "content": []
                }),
            );
            insert_legacy_part(
                &conn,
                "ses_legacy_a",
                "msg_external",
                0,
                json!({ "type": "text", "text": "external answer" }),
            );
        }

        // Reading through the fork automatically pulls the newer legacy transcript (no stale copy).
        let session = service.get("ses_legacy_a").unwrap();
        assert_eq!(session["title"], json!("Edited in OpenCode"));
        let messages = service
            .messages(
                "ses_legacy_a",
                MessagesQuery {
                    order: Some("asc".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        let items = messages["data"].as_array().unwrap();
        let external = items
            .iter()
            .find(|message| message["id"] == json!("msg_external"))
            .expect("pulled legacy message");
        assert_eq!(external["content"][0]["text"], json!("external answer"));
        let stored = service.db.list_messages("ses_legacy_a").unwrap();
        assert_eq!(stored.len(), 3);
        assert!(stored.iter().any(|message| message["id"] == json!("msg_external")));

        // Pulling only refreshes the native copy; the legacy row keeps its timestamp.
        let conn = open_legacy(&fixture.path);
        let legacy_updated: i64 = conn
            .query_row(
                "SELECT time_updated FROM session_v2 WHERE id = 'ses_legacy_a'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(legacy_updated, 5000);
        let legacy_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM session_message WHERE session_id = 'ses_legacy_a'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(legacy_count, 3);

        // A second read is a no-op (baseline was updated, no flip-flop writes).
        let before_second_read = file_digest(&fixture.path);
        let again = service.get("ses_legacy_a").unwrap();
        assert_eq!(again["title"], json!("Edited in OpenCode"));
        assert_eq!(file_digest(&fixture.path), before_second_read);
    }

    #[tokio::test]
    async fn native_edits_never_write_through() {
        let fixture = legacy_fixture();
        let service = settled_legacy_service(&fixture).await;

        let before = file_digest(&fixture.path);
        service
            .fake_update_message(
                "ses_legacy_a",
                "msg_legacy_u",
                json!({ "type": "user", "text": "edited in fork" }),
            )
            .unwrap();
        service
            .fake_insert_message(
                "ses_legacy_a",
                json!({
                    "id": "msg_fork_new",
                    "type": "user",
                    "text": "from fork",
                    "time": { "created": 6000 }
                }),
                None,
            )
            .unwrap();

        assert_eq!(file_digest(&fixture.path), before);
        assert_eq!(service.db.list_messages("ses_legacy_a").unwrap().len(), 3);
    }

    #[tokio::test]
    async fn legacy_part_only_refresh_and_native_path_guard() {
        let fixture = legacy_fixture();
        let before = file_digest(&fixture.path);
        assert!(Store::open(&fixture.path).is_err());
        assert_eq!(file_digest(&fixture.path), before);
        let service = settled_legacy_service(&fixture).await;
        let id = "ses_legacy_a";
        let conn = open_legacy(&fixture.path);
        conn.execute("UPDATE session_part SET data=?1 WHERE ordinal=1",
            [json!({"type":"text","text":"revised"}).to_string()]).unwrap();
        let data = service.messages(id, MessagesQuery::default()).unwrap();
        assert_eq!(data["data"][0]["content"][1]["text"], "revised");
        conn.execute("UPDATE session_message SET data='['", []).unwrap();
        assert!(service.refresh_copy(id).is_err());
        assert_eq!(service.db.list_messages(id).unwrap()[1]["content"][1]["text"], "revised");
    }

    #[tokio::test]
    async fn legacy_refresh_preserves_in_place_native_edits() {
        let fixture = legacy_fixture();
        let service = settled_legacy_service(&fixture).await;
        let id = "ses_legacy_a";
        service.db.update_message(id, &json!({"id":"msg_legacy_u","type":"user","text":"local"})).unwrap();
        let conn = open_legacy(&fixture.path);
        conn.execute("UPDATE session_v2 SET time_updated=9999, title='external'", []).unwrap();
        let before = file_digest(&fixture.path);
        assert_eq!(service.get(id).unwrap()["title"], "Old chat alpha");
        assert_eq!(service.db.list_messages(id).unwrap()[0]["text"], "local");
        assert_eq!(file_digest(&fixture.path), before);
    }

    #[tokio::test]
    async fn legacy_import_is_atomic_on_corruption_or_id_collision() {
        let fixture = legacy_fixture();
        let service = service_with_legacy(&fixture, Store::open_memory().unwrap());
        let id = "ses_legacy_a";
        let conn = open_legacy(&fixture.path);
        conn.execute("UPDATE session_part SET data='{' WHERE ordinal=1", []).unwrap();
        assert!(service.materialize_legacy(id).is_err());
        assert!(service.db.get_session(id).unwrap().is_none());
        conn.execute("UPDATE session_part SET data='{}' WHERE ordinal=1", []).unwrap();
        service.db.insert_message("other", &json!({"id":"msg_legacy_a","type":"user"})).unwrap();
        assert!(service.materialize_legacy(id).is_err());
        assert!(service.db.get_session(id).unwrap().is_none());
        assert!(service.db.list_messages(id).unwrap().is_empty());
        assert_eq!(service.db.list_messages("other").unwrap().len(), 1);
    }

}
