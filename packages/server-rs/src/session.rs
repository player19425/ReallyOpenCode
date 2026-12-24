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

#[derive(Clone)]
pub struct SessionService {
    pub(crate) db: Store,
    pub(crate) config: ConfigService,
    pub(crate) events: EventBus,
    pub(crate) providers: Providers,
    pub(crate) tools: ToolRegistry,
    pub(crate) permissions: PermissionService,
    pub(crate) workers: WorkerRegistry,
    pub(crate) active: Arc<Mutex<HashMap<String, ActiveRun>>>,
    /// Identity of this server process recorded in durable execution claims.
    pub(crate) instance: Arc<String>,
    /// Session IDs whose execution task just finished or was stopped; consumed by job watchers.
    finished: broadcast::Sender<String>,
    /// Read-only bridge to the TypeScript OpenCode database, when the native server uses its default database.
    legacy: Option<Arc<crate::legacy::LegacyDb>>,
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
        Self {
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
        }
    }

    /// Attach the read-only bridge to the TypeScript database (standalone mode with the default native database).
    pub fn with_legacy(mut self, legacy: Option<Arc<crate::legacy::LegacyDb>>) -> Self {
        self.legacy = legacy;
        self
    }

    /// Copy a legacy session into the native store before a write so it can be continued/deleted natively.
    fn materialize_legacy(&self, id: &str) -> ApiResult<()> {
        if let Some(legacy) = &self.legacy {
            crate::legacy::materialize(legacy, &self.db, id)?;
        }
        Ok(())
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

        let parent = match input.parent_id.as_deref() {
            Some(parent_id) => Some(
                self.db
                    .get_session(parent_id)?
                    .ok_or_else(|| ApiError::session_not_found(parent_id))?,
            ),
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
                None => self.config.directory().to_string_lossy().into_owned(),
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
            None => self.default_model_json(),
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
            let mut base = filter;
            base.limit = None;
            let mut list = self.db.list_sessions(base.clone())?;
            if let Some(legacy) = &self.legacy {
                for session in legacy.list_sessions(&base, &self.config.directory()) {
                    let id = session.get("id").and_then(Value::as_str).map(str::to_owned);
                    if !list
                        .iter()
                        .any(|existing| existing.get("id").and_then(Value::as_str) == id.as_deref())
                    {
                        list.push(session);
                    }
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
                let id = |value: &Value| {
                    value
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned()
                };
                let ordering = updated(a).total_cmp(&updated(b)).then_with(|| id(a).cmp(&id(b)));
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
            sessions.retain(|session| {
                if session.get("subpath").and_then(Value::as_str) == Some(trimmed) {
                    return true;
                }
                session
                    .pointer("/location/directory")
                    .and_then(Value::as_str)
                    .map(|dir| {
                        let normalized = dir.replace('\\', "/");
                        normalized.ends_with(&format!("/{trimmed}")) || normalized == trimmed
                    })
                    .unwrap_or(false)
            });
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
        // Verify existence first so removing an unknown session is a 404.
        self.load_session(id)?;
        self.remove_tree(id)
    }

    fn remove_tree(&self, id: &str) -> ApiResult<()> {
        let children = self.db.list_sessions(SessionFilter {
            parent_id: Some(Some(id.to_string())),
            ..Default::default()
        })?;
        for child in children {
            if let Some(child_id) = child.get("id").and_then(Value::as_str) {
                self.remove_tree(child_id)?;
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
            .unwrap_or_else(|| json!({ "directory": self.config.directory().to_string_lossy() }));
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
        self.load_session(id)?;
        let msg_id = new_id("msg");
        let now = now_ms();
        let delivery = "steer";
        let item = json!({
            "id": msg_id,
            "sessionID": id,
            "time": { "created": now },
            "type": "compaction",
            "payload": {},
            "delivery": delivery,
        });
        self.enqueue_inbox(id, &msg_id, &item, delivery)?;
        Ok(item)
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
        let session = self.load_session(id)?;
        let directory = session
            .pointer("/location/directory")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| self.config.directory().to_string_lossy().into_owned());
        let shell_id = new_id("sh");
        let started_at = now_ms();
        let (program, args): (&str, Vec<String>) = if cfg!(windows) {
            ("cmd", vec!["/C".to_string(), command.clone()])
        } else {
            ("sh", vec!["-c".to_string(), command.clone()])
        };

        let running_info = json!({
            "id": shell_id,
            "status": "running",
            "command": command,
            "cwd": directory,
            "shell": program,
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
        let msg_id = msg_id_from_event(&started_event);
        let mut message = json!({
            "id": msg_id,
            "time": { "created": started_at },
            "type": "shell",
            "shellID": shell_id,
            "command": command,
            "status": "running",
        });
        self.db.insert_message(id, &message)?;

        let mut child = tokio::process::Command::new(program);
        crate::util::hide_console(&mut child);
        child
            .args(&args)
            .current_dir(&directory)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let result = tokio::time::timeout(Duration::from_secs(120), async {
            let child = child.spawn()?;
            child.wait_with_output().await
        })
        .await;

        let (status, exit, raw_output) = match result {
            Ok(Ok(output)) => {
                let code = output.status.code();
                let status = if code.is_some() { "exited" } else { "killed" };
                let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&output.stderr);
                if !stderr.is_empty() {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&stderr);
                }
                (status, code.map(|c| c as f64), text)
            }
            Ok(Err(error)) => ("killed", None, format!("failed to run command: {error}")),
            Err(_) => ("timeout", None, String::new()),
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
            "shell": program,
            "file": "",
            "metadata": {},
            "time": { "started": started_at, "completed": completed_at },
        });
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

    pub async fn interrupt(&self, id: &str) -> ApiResult<()> {
        self.stop_tree(id, "user").await?;
        Ok(())
    }

    /// Settles work left behind by a killed/restarted process. Runs once at startup before serving.
    pub fn recover_on_startup(&self) -> usize {
        let mut affected: HashSet<String> = self
            .db
            .list_claims()
            .unwrap_or_default()
            .iter()
            .filter_map(|claim| {
                claim
                    .get("sessionID")
                    .or_else(|| claim.get("session_id"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect();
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
        let mut recovered = 0usize;
        for id in affected {
            if crate::runner::settle_interrupted(
                self,
                &id,
                "restart",
                "Interrupted by server restart",
            ) {
                recovered += 1;
            }
        }
        let _ = self.db.clear_stale_claims(self.instance_owner());
        recovered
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

    pub fn messages(&self, id: &str, query: MessagesQuery) -> ApiResult<Value> {
        let native = self.db.get_session(id)?.is_some();
        self.load_session(id)?;
        let mut messages = if native {
            self.db.list_messages(id)?
        } else {
            self.legacy
                .as_ref()
                .map(|legacy| legacy.messages(id))
                .unwrap_or_default()
        };
        if let Some(type_filter) = query.type_filter.as_deref().filter(|t| !t.is_empty()) {
            messages.retain(|m| m.get("type").and_then(Value::as_str) == Some(type_filter));
        }
        if query
            .order
            .as_deref()
            .map(|o| o.eq_ignore_ascii_case("desc"))
            .unwrap_or(false)
        {
            messages.reverse();
        }
        let limit = query.limit.unwrap_or(200);
        messages.truncate(limit);
        Ok(json!({ "data": messages, "cursor": {} }))
    }

    pub fn message(&self, id: &str, message_id: &str) -> ApiResult<Value> {
        let native = self.db.get_session(id)?.is_some();
        self.load_session(id)?;
        if let Some(message) = self.db.get_message(id, message_id)? {
            return Ok(message);
        }
        if !native
            && let Some(message) = self.legacy.as_ref().and_then(|legacy| legacy.message(id, message_id))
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
        if let Some(session) = self.legacy.as_ref().and_then(|legacy| legacy.get_session(id)) {
            return Ok(session);
        }
        Err(ApiError::session_not_found(id))
    }

    fn resolve_directory(&self, directory: &str) -> String {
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

fn should_deliver_now(resume: Option<bool>, delivery: &str, active: bool) -> bool {
    if resume == Some(false) {
        return false;
    }
    if delivery == "queue" && active {
        return false;
    }
    true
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

        let all = env
            .service
            .messages("ses_m", MessagesQuery::default())
            .unwrap();
        assert_eq!(all["data"].as_array().unwrap().len(), 3);
        assert_eq!(all["data"][0]["id"], json!("msg_1"));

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
        assert_eq!(items[0]["type"], json!("agent-switched"));
        assert_eq!(items[1]["type"], json!("model-switched"));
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
}
