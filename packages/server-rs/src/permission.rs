//! Permission evaluation, pending approval requests, and in-memory "allow always" approvals.
//!
//! A request is evaluated against the configured rules (last matching rule wins). `allow` and `deny`
//! settle immediately. `ask` consults the session's in-memory always approvals, and otherwise emits
//! `permission.asked` and waits for a reply delivered through [`PermissionService::reply`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::bail;
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;

use crate::config::ConfigService;
use crate::events::EventBus;
use crate::store::Store;
use crate::util::{new_id, now_ms};

const SAVED_PERMISSIONS_KEY: &str = "permission_saved";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Effect {
    Allow,
    Ask,
    Deny,
}

impl Effect {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "allow" => Some(Self::Allow),
            "ask" => Some(Self::Ask),
            "deny" => Some(Self::Deny),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Rule {
    action: String,
    resource: String,
    effect: Effect,
}

struct Pending {
    info: Value,
    tx: Option<oneshot::Sender<String>>,
}

/// Removes the pending entry if the `ask` future is dropped/aborted before a reply arrives.
struct PendingGuard {
    inner: Arc<Inner>,
    request_id: String,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        let mut state = lock_state(&self.inner.state);
        state.pending.remove(&self.request_id);
    }
}

#[derive(Default)]
struct State {
    pending: HashMap<String, Pending>,
    always: HashMap<String, Vec<(String, String)>>,
}

impl State {
    fn new() -> Self {
        Self::default()
    }
}

struct Inner {
    config: ConfigService,
    events: EventBus,
    state: Mutex<State>,
    store: Mutex<Option<Store>>,
}

#[derive(Clone)]
pub struct PermissionService {
    inner: Arc<Inner>,
}

impl PermissionService {
    pub fn new(config: ConfigService, events: EventBus) -> Self {
        Self {
            inner: Arc::new(Inner {
                config,
                events,
                state: Mutex::new(State::new()),
                store: Mutex::new(Store::open_memory().ok()),
            }),
        }
    }

    pub fn new_with_store(config: ConfigService, events: EventBus, store: Store) -> Self {
        Self::new(config, events).with_store(store)
    }

    /// Persist "allow always" permissions in the shared KV store (per project).
    pub fn with_store(self, store: Store) -> Self {
        match self.inner.store.lock() {
            Ok(mut guard) => *guard = Some(store),
            Err(poisoned) => *poisoned.into_inner() = Some(store),
        }
        self
    }

    /// Evaluate rules and, if the result is "ask", publish `permission.asked` and await the reply.
    /// `action` examples: "read", "edit", "write", "bash", "grep", "glob", "list", "webfetch", "external_directory".
    /// `resources` are the patterns/resources being asked for.
    pub async fn authorize(
        &self,
        session_id: &str,
        agent: &str,
        action: &str,
        resources: &[String],
        metadata: Option<Value>,
    ) -> Decision {
        self.authorize_in(session_id, agent, action, resources, metadata, None)
            .await
    }

    /// Same as [`authorize`], but resolves path resources against `directory` so relative and
    /// absolute spellings of the same file match the same rules.
    pub async fn authorize_in(
        &self,
        session_id: &str,
        agent: &str,
        action: &str,
        resources: &[String],
        metadata: Option<Value>,
        directory: Option<&str>,
    ) -> Decision {
        let action = canonical_action(action);
        let rules = self.rules_for(session_id, agent);
        match evaluate_in(&rules, action, resources, directory) {
            Effect::Allow => Decision::Allow,
            Effect::Deny => Decision::Deny,
            Effect::Ask => self.ask(session_id, action, resources, metadata).await,
        }
    }

    /// Rules in evaluation order (last matching rule wins):
    /// built-in agent defaults, config `permission`/`permissions`, agent config rules,
    /// session permissions, persisted always approvals, and in-memory session approvals.
    fn rules_for(&self, session_id: &str, agent: &str) -> Vec<Rule> {
        let mut rules = parse_config_rules(&crate::api::handlers::default_agent_permissions_for(agent));
        rules.extend(self.config_rules());
        rules.extend(self.agent_config_rules(agent));
        rules.extend(self.session_rules(session_id));
        rules.extend(self.persisted_saved_rules());
        let state = self.state();
        if let Some(entries) = state.always.get(session_id) {
            for (action, resource) in entries {
                rules.push(Rule {
                    action: canonical_action(action).to_string(),
                    resource: resource.clone(),
                    effect: Effect::Allow,
                });
            }
        }
        rules
    }

    fn agent_config_rules(&self, agent: &str) -> Vec<Rule> {
        let agents = self.inner.config.agents_config();
        let entry = agents.get(agent).cloned().or_else(|| {
            agents
                .iter()
                .find(|(_, value)| {
                    value
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| name == agent)
                })
                .map(|(_, value)| value.clone())
        });
        let Some(entry) = entry else {
            return Vec::new();
        };
        let mut rules = Vec::new();
        if let Some(value) = entry.get("permissions") {
            rules.extend(parse_config_rules(value));
        }
        if let Some(value) = entry.get("permission") {
            rules.extend(parse_config_rules(value));
        }
        rules
    }

    fn session_rules(&self, session_id: &str) -> Vec<Rule> {
        let Some(session) = self.session_value(session_id) else {
            return Vec::new();
        };
        let mut rules = Vec::new();
        if let Some(value) = session.get("permissions") {
            rules.extend(parse_config_rules(value));
        }
        if let Some(value) = session.get("permission") {
            rules.extend(parse_config_rules(value));
        }
        rules
    }

    fn session_value(&self, session_id: &str) -> Option<Value> {
        let store = self.store();
        let store = store.as_ref()?;
        store.get_session(session_id).ok().flatten()
    }

    fn store(&self) -> Option<Store> {
        match self.inner.store.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn project_id(&self) -> String {
        ConfigService::project_id(&self.inner.config.directory())
    }

    fn persisted_saved_rules(&self) -> Vec<Rule> {
        let Some(store) = self.store() else {
            return Vec::new();
        };
        let project_id = self.project_id();
        load_saved(&store)
            .into_iter()
            .filter(|entry| {
                entry
                    .get("projectID")
                    .and_then(Value::as_str)
                    .is_none_or(|id| id == project_id)
            })
            .filter_map(|entry| {
                let action = entry.get("action").and_then(Value::as_str)?.to_string();
                let resource = entry
                    .get("resource")
                    .and_then(Value::as_str)
                    .unwrap_or("*")
                    .to_string();
                Some(Rule {
                    action: canonical_action(&action).to_string(),
                    resource,
                    effect: Effect::Allow,
                })
            })
            .collect()
    }

    /// Project-level saved "always" permissions (`GET /api/permission/saved`).
    pub fn saved_list(&self, project_id: Option<&str>) -> Vec<Value> {
        let Some(store) = self.store() else {
            return Vec::new();
        };
        let mut entries: Vec<Value> = load_saved(&store)
            .into_iter()
            .filter(|entry| match project_id {
                Some(project) if !project.is_empty() => {
                    entry.get("projectID").and_then(Value::as_str) == Some(project)
                }
                _ => true,
            })
            .collect();
        entries.sort_by(|left, right| {
            left.get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .cmp(right.get("id").and_then(Value::as_str).unwrap_or(""))
        });
        entries
    }

    pub fn saved_update(
        &self,
        id: &str,
        action: Option<&str>,
        resource: Option<&str>,
    ) -> anyhow::Result<Option<Value>> {
        let Some(store) = self.store() else {
            return Ok(None);
        };
        let mut entries = load_saved(&store);
        let Some(entry) = entries
            .iter_mut()
            .find(|entry| entry.get("id").and_then(Value::as_str) == Some(id))
        else {
            return Ok(None);
        };
        if let Some(action) = action {
            if let Some(obj) = entry.as_object_mut() {
                obj.insert(
                    "action".into(),
                    json!(canonical_action(action).to_string()),
                );
            }
        }
        if let Some(resource) = resource {
            if let Some(obj) = entry.as_object_mut() {
                obj.insert("resource".into(), json!(resource));
            }
        }
        let now = now_ms();
        if let Some(obj) = entry.as_object_mut() {
            let time = obj.entry("time").or_insert_with(|| json!({}));
            if let Some(time) = time.as_object_mut() {
                time.insert("updated".into(), json!(now));
            } else {
                *time = json!({ "created": now, "updated": now });
            }
        }
        let updated = entry.clone();
        store.kv_set(SAVED_PERMISSIONS_KEY, &Value::Array(entries))?;
        // Drop stale in-memory shortcuts so the updated saved rule is what gets evaluated.
        self.state().always.clear();
        Ok(Some(updated))
    }

    pub fn saved_remove(&self, id: &str) -> anyhow::Result<bool> {
        let Some(store) = self.store() else {
            return Ok(false);
        };
        let mut entries = load_saved(&store);
        let before = entries.len();
        entries.retain(|entry| entry.get("id").and_then(Value::as_str) != Some(id));
        if entries.len() == before {
            return Ok(false);
        }
        store.kv_set(SAVED_PERMISSIONS_KEY, &Value::Array(entries))?;
        self.state().always.clear();
        Ok(true)
    }

    async fn ask(
        &self,
        session_id: &str,
        action: &str,
        resources: &[String],
        metadata: Option<Value>,
    ) -> Decision {
        {
            let state = self.state();
            if always_allows(&state, session_id, action, resources) {
                return Decision::Allow;
            }
        }

        let request_id = new_id("per");
        let mut fields = Map::new();
        fields.insert("id".to_string(), json!(request_id));
        fields.insert("sessionID".to_string(), json!(session_id));
        fields.insert("action".to_string(), json!(action));
        fields.insert("resources".to_string(), json!(resources));
        fields.insert("save".to_string(), json!(["*"]));
        if let Some(metadata) = metadata {
            fields.insert("metadata".to_string(), metadata);
        }
        let info = Value::Object(fields);

        let (tx, rx) = oneshot::channel();
        {
            let mut state = self.state();
            state.pending.insert(
                request_id.clone(),
                Pending {
                    info: info.clone(),
                    tx: Some(tx),
                },
            );
        }
        let guard = PendingGuard {
            inner: self.inner.clone(),
            request_id: request_id.clone(),
        };
        self.inner.events.emit("permission.asked", info);

        let reply = rx.await;
        drop(guard);
        match reply {
            Ok(reply) if reply == "once" || reply == "always" => Decision::Allow,
            _ => Decision::Deny,
        }
    }

    /// Reply to a pending request ("once" | "always" | "reject"). Returns Err if unknown request or invalid reply.
    pub fn reply(
        &self,
        session_id: &str,
        request_id: &str,
        reply: &str,
        _remember: bool,
    ) -> anyhow::Result<()> {
        let store = self.store();
        let project_id = self.project_id();
        resolve_reply_inner(
            &self.inner.state,
            &self.inner.events,
            session_id,
            request_id,
            reply,
            store.as_ref().map(|store| (store, project_id.as_str())),
        )
    }

    /// Pending requests, optionally filtered by session.
    pub fn pending(&self, session_id: Option<&str>) -> Vec<Value> {
        let state = self.state();
        let mut items: Vec<Value> = state
            .pending
            .values()
            .filter(|pending| match session_id {
                Some(session_id) => {
                    pending.info.get("sessionID").and_then(Value::as_str) == Some(session_id)
                }
                None => true,
            })
            .map(|pending| pending.info.clone())
            .collect();
        items.sort_by(|left, right| {
            let left_id = left.get("id").and_then(Value::as_str).unwrap_or("");
            let right_id = right.get("id").and_then(Value::as_str).unwrap_or("");
            left_id.cmp(right_id)
        });
        items
    }

    /// Rules that apply to a session (config rules + saved/in-memory always-allowed rules).
    pub fn list_rules(&self) -> Vec<Value> {
        let configured = self.config_rules();
        let mut rules: Vec<Value> = configured.iter().map(rule_to_json).collect();
        rules.extend(self.persisted_saved_rules().iter().map(rule_to_json));
        let state = self.state();
        for entries in state.always.values() {
            for (action, resource) in entries {
                rules.push(json!({
                    "action": canonical_action(action),
                    "resource": resource,
                    "effect": "allow",
                }));
            }
        }
        rules
    }

    /// Drop pending requests of a session (called when a session is deleted/interrupted).
    pub fn clear_session(&self, session_id: &str) {
        // Remove every pending request under the lock first, then emit. Emitting before removing let a concurrent
        // reply() resolve and emit the same request twice.
        let mut closed: Vec<(String, String)> = Vec::new();
        {
            let mut state = self.state();
            let ids: Vec<String> = state
                .pending
                .iter()
                .filter(|(_, pending)| {
                    pending.info.get("sessionID").and_then(Value::as_str) == Some(session_id)
                })
                .map(|(id, _)| id.clone())
                .collect();
            for id in ids {
                if let Some(mut pending) = state.pending.remove(&id) {
                    let owner = pending
                        .info
                        .get("sessionID")
                        .and_then(Value::as_str)
                        .unwrap_or(session_id)
                        .to_string();
                    if let Some(tx) = pending.tx.take() {
                        let _ = tx.send("reject".to_string());
                    }
                    closed.push((owner, id));
                }
            }
            state.always.remove(session_id);
        }
        for (owner, request_id) in closed {
            self.inner.events.emit(
                "permission.replied",
                json!({
                    "sessionID": owner,
                    "requestID": request_id,
                    "reply": "reject",
                }),
            );
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock_state(&self.inner.state)
    }

    fn config_rules(&self) -> Vec<Rule> {
        self.inner
            .config
            .permission_values()
            .iter()
            .flat_map(parse_config_rules)
            .collect()
    }
}

fn lock_state(state: &Mutex<State>) -> MutexGuard<'_, State> {
    match state.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn resolve_reply(
    state: &Mutex<State>,
    events: &EventBus,
    session_id: &str,
    request_id: &str,
    reply: &str,
) -> anyhow::Result<()> {
    resolve_reply_inner(state, events, session_id, request_id, reply, None)
}

fn resolve_reply_inner(
    state: &Mutex<State>,
    events: &EventBus,
    session_id: &str,
    request_id: &str,
    reply: &str,
    persist: Option<(&Store, &str)>,
) -> anyhow::Result<()> {
    match reply {
        "once" | "always" | "reject" => {}
        other => bail!("invalid permission reply: {other}"),
    }

    let mut guard = lock_state(state);
    let owned = match guard.pending.get(request_id) {
        Some(pending) => pending.info.get("sessionID").and_then(Value::as_str) == Some(session_id),
        None => false,
    };
    if !owned {
        bail!("unknown permission request: {request_id}");
    }
    let Some(mut pending) = guard.pending.remove(request_id) else {
        bail!("unknown permission request: {request_id}");
    };
    let mut remembered: Option<(String, Vec<String>)> = None;
    if reply == "always" {
        let action = pending
            .info
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let resources: Vec<String> = pending
            .info
            .get("resources")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        remember_always(&mut guard, session_id, &action, &resources);
        remembered = Some((action, resources));
    }
    let tx = pending.tx.take();
    drop(guard);

    if let Some((action, resources)) = remembered {
        if let Some((store, project_id)) = persist {
            persist_saved_permissions(store, project_id, &action, &resources);
        }
    }

    events.emit(
        "permission.replied",
        json!({
            "sessionID": session_id,
            "requestID": request_id,
            "reply": reply,
        }),
    );
    if let Some(tx) = tx {
        let _ = tx.send(reply.to_string());
    }
    Ok(())
}

fn load_saved(store: &Store) -> Vec<Value> {
    store
        .kv_get(SAVED_PERMISSIONS_KEY)
        .ok()
        .flatten()
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default()
}

fn persist_saved_permissions(
    store: &Store,
    project_id: &str,
    action: &str,
    resources: &[String],
) {
    let action = canonical_action(action);
    let patterns: Vec<String> = if resources.is_empty() {
        vec!["*".to_string()]
    } else {
        resources.to_vec()
    };
    let mut entries = load_saved(store);
    let now = now_ms();
    for pattern in patterns {
        let existing = entries.iter_mut().find(|entry| {
            entry.get("projectID").and_then(Value::as_str) == Some(project_id)
                && entry.get("action").and_then(Value::as_str) == Some(action)
                && entry.get("resource").and_then(Value::as_str) == Some(pattern.as_str())
        });
        if let Some(entry) = existing {
            if let Some(time) = entry.get_mut("time").and_then(Value::as_object_mut) {
                time.insert("updated".into(), json!(now));
            }
        } else {
            entries.push(json!({
                "id": new_id("pms"),
                "projectID": project_id,
                "action": action,
                "resource": pattern,
                "time": { "created": now, "updated": now },
            }));
        }
    }
    if let Err(error) = store.kv_set(SAVED_PERMISSIONS_KEY, &Value::Array(entries)) {
        tracing::warn!(%error, "failed to persist saved permission");
    }
}

fn parse_config_rules(value: &Value) -> Vec<Rule> {
    match value {
        Value::String(effect) => match Effect::parse(effect) {
            Some(effect) => vec![Rule {
                action: "*".to_string(),
                resource: "*".to_string(),
                effect,
            }],
            None => Vec::new(),
        },
        Value::Array(items) => items.iter().flat_map(parse_ruleset_entry).collect(),
        Value::Object(map) => map
            .iter()
            .flat_map(|(action, raw)| parse_action_entry(action, raw))
            .collect(),
        _ => Vec::new(),
    }
}

/// Parse one modern `Permission.Ruleset` entry: `{ action, resource, effect }`.
/// Also accepts legacy `{ permission, pattern, action }` entries where `action` is the effect.
fn parse_ruleset_entry(entry: &Value) -> Vec<Rule> {
    let Value::Object(map) = entry else {
        return Vec::new();
    };
    let legacy = !map.contains_key("effect")
        && (map.contains_key("permission") || map.contains_key("pattern"));
    let effect_raw = if legacy {
        map.get("action").and_then(Value::as_str)
    } else {
        map.get("effect").and_then(Value::as_str)
    };
    let Some(effect) = effect_raw.and_then(Effect::parse) else {
        return Vec::new();
    };
    let actions = if legacy {
        string_or_array(map.get("permission").or_else(|| map.get("action")))
    } else {
        string_or_array(map.get("action").or_else(|| map.get("permission")))
    };
    let resources = string_or_array(map.get("resource").or_else(|| map.get("pattern")));
    let actions = if actions.is_empty() {
        vec!["*".to_string()]
    } else {
        actions
    };
    let resources = if resources.is_empty() {
        vec!["*".to_string()]
    } else {
        resources
    };
    actions
        .into_iter()
        .flat_map(|action| {
            let resources = resources.clone();
            let action = action.clone();
            resources.into_iter().map(move |resource| Rule {
                action: action.clone(),
                resource,
                effect,
            })
        })
        .collect()
}

fn string_or_array(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(item)) => vec![item.clone()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_action_entry(action: &str, raw: &Value) -> Vec<Rule> {
    match raw {
        Value::String(effect) => match Effect::parse(effect) {
            Some(effect) => {
                vec![Rule {
                    action: action.to_string(),
                    resource: "*".to_string(),
                    effect,
                }]
            }
            None => Vec::new(),
        },
        Value::Object(map) => {
            let mut rules = Vec::new();
            for (key, raw) in map {
                let Value::String(effect) = raw else { continue };
                let Some(effect) = Effect::parse(effect) else {
                    continue;
                };
                if action == "*" {
                    // `{ "*": { "bash": "allow" } }` names actions in the nested object.
                    rules.push(Rule {
                        action: key.clone(),
                        resource: "*".to_string(),
                        effect,
                    });
                } else {
                    // `{ "edit": { "docs/**": "allow" } }` names resource patterns for the action.
                    rules.push(Rule {
                        action: action.to_string(),
                        resource: key.clone(),
                        effect,
                    });
                }
            }
            rules
        }
        _ => Vec::new(),
    }
}

fn rule_to_json(rule: &Rule) -> Value {
    let effect = match rule.effect {
        Effect::Allow => "allow",
        Effect::Ask => "ask",
        Effect::Deny => "deny",
    };
    json!({
        "action": rule.action.clone(),
        "resource": rule.resource.clone(),
        "effect": effect,
    })
}

/// Map tool action names to canonical permission actions.
fn canonical_action(action: &str) -> &str {
    match action {
        "write" | "edit" | "patch" => "edit",
        "bash" | "shell" => "shell",
        other => other,
    }
}

/// Evaluate explicit ruleset values (for example an agent's or session's `permissions` array).
/// Returns `None` when the rules yield "ask" or no rules were supplied.
pub fn evaluate_rules(rules: &[Value], action: &str, resources: &[String]) -> Option<Decision> {
    let parsed: Vec<Rule> = rules
        .iter()
        .flat_map(|value| match value {
            Value::Object(map) if map.contains_key("effect") => parse_ruleset_entry(value),
            _ => parse_config_rules(value),
        })
        .collect();
    if parsed.is_empty() {
        return None;
    }
    match evaluate(&parsed, action, resources) {
        Effect::Allow => Some(Decision::Allow),
        Effect::Deny => Some(Decision::Deny),
        Effect::Ask => None,
    }
}

fn evaluate(rules: &[Rule], action: &str, resources: &[String]) -> Effect {
    evaluate_in(rules, action, resources, None)
}

fn evaluate_in(
    rules: &[Rule],
    action: &str,
    resources: &[String],
    directory: Option<&str>,
) -> Effect {
    let action = canonical_action(action);
    if resources.is_empty() {
        return evaluate_resource(rules, action, "", directory);
    }
    let mut has_deny = false;
    let mut has_ask = false;
    for resource in resources {
        match evaluate_resource(rules, action, resource, directory) {
            Effect::Deny => has_deny = true,
            Effect::Ask => has_ask = true,
            Effect::Allow => {}
        }
    }
    if has_deny {
        Effect::Deny
    } else if has_ask {
        Effect::Ask
    } else {
        Effect::Allow
    }
}

fn evaluate_resource(
    rules: &[Rule],
    action: &str,
    resource: &str,
    directory: Option<&str>,
) -> Effect {
    let candidates = normalize_resource(resource, directory);
    let mut matched = None;
    for rule in rules {
        if action_matches(&rule.action, action)
            && candidates
                .iter()
                .any(|candidate| resource_matches(&rule.resource, candidate))
        {
            matched = Some(rule.effect);
        }
    }
    match matched {
        Some(effect) => effect,
        None => default_effect(action),
    }
}

fn default_effect(action: &str) -> Effect {
    match canonical_action(action) {
        "read" | "grep" | "glob" | "list" | "todowrite" | "skill" | "context" => Effect::Allow,
        _ => Effect::Ask,
    }
}

fn action_matches(pattern: &str, action: &str) -> bool {
    let pattern = canonical_action(pattern);
    let action = canonical_action(action);
    if pattern == "*" || pattern == action {
        return true;
    }
    match action.strip_prefix(pattern) {
        Some(rest) => rest.starts_with('.'),
        None => false,
    }
}

fn resource_matches(pattern: &str, resource: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if pattern.is_empty() {
        return resource.is_empty();
    }
    if wildcard_match(resource, pattern) {
        return true;
    }
    let normalized = lexical_normalize(pattern);
    normalized != pattern && wildcard_match(resource, &normalized)
}

/// Expand a resource into the normalized spellings that rules may refer to: the original value,
/// a slash-normalized lexically collapsed form, an absolute form when `directory` is given, and a
/// relative-to-directory form when the path is inside it. Existing paths are canonicalized
/// (best effort) so symlinks resolve to the same spelling.
pub fn normalize_resource(resource: &str, directory: Option<&str>) -> Vec<String> {
    let mut candidates: Vec<String> = Vec::new();
    push_unique(&mut candidates, resource.to_string());
    if resource.is_empty() {
        return candidates;
    }
    let dir = directory
        .filter(|dir| !dir.is_empty())
        .map(resolve_directory);
    let slashed = slash_path(resource);
    if is_absolute_path(&slashed) {
        let normalized = lexical_normalize(&slashed);
        push_unique(&mut candidates, normalized.clone());
        let canonical = canonicalize_best_effort(&normalized);
        if let Some(canonical) = &canonical {
            push_unique(&mut candidates, canonical.clone());
        }
        if let Some(dir) = dir.as_deref() {
            for absolute in [Some(normalized.as_str()), canonical.as_deref()]
                .into_iter()
                .flatten()
            {
                if let Some(relative) = relative_to(absolute, dir) {
                    push_unique(&mut candidates, relative);
                }
            }
        }
    } else {
        let relative = lexical_normalize(&slashed);
        push_unique(&mut candidates, relative.clone());
        if let Some(dir) = dir.as_deref() {
            let absolute = join_lexical(dir, &relative);
            push_unique(&mut candidates, absolute.clone());
            let canonical = canonicalize_best_effort(&absolute);
            if let Some(canonical) = &canonical {
                push_unique(&mut candidates, canonical.clone());
            }
            for absolute in [Some(absolute.as_str()), canonical.as_deref()]
                .into_iter()
                .flatten()
            {
                if let Some(relative) = relative_to(absolute, dir) {
                    push_unique(&mut candidates, relative);
                }
            }
        }
    }
    candidates
}

fn push_unique(items: &mut Vec<String>, value: String) {
    if !items.contains(&value) {
        items.push(value);
    }
}

fn resolve_directory(directory: &str) -> String {
    let slashed = slash_path(directory);
    let absolute = if is_absolute_path(&slashed) {
        lexical_normalize(&slashed)
    } else {
        let current = std::env::current_dir()
            .ok()
            .map(|path| slash_path(&path.to_string_lossy()))
            .unwrap_or_else(|| "/".to_string());
        join_lexical(&current, &slashed)
    };
    canonicalize_best_effort(&absolute).unwrap_or(absolute)
}

fn slash_path(input: &str) -> String {
    let replaced = input.replace('\\', "/");
    if let Some(rest) = replaced.strip_prefix("//?/UNC/") {
        return format!("//{rest}");
    }
    if let Some(rest) = replaced.strip_prefix("//?/") {
        return rest.to_string();
    }
    replaced
}

fn is_absolute_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with('/')
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'/')
}

fn lexical_normalize(input: &str) -> String {
    let path = slash_path(input);
    let (root, rest) = if path.starts_with('/') {
        ("/".to_string(), path.trim_start_matches('/'))
    } else {
        let bytes = path.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            let drive = path[..2].to_string();
            let rest = path[2..].trim_start_matches('/');
            (format!("{drive}/"), rest)
        } else {
            (String::new(), path.as_str())
        }
    };
    let mut stack: Vec<&str> = Vec::new();
    for segment in rest.split('/') {
        match segment {
            "" | "." => {}
            ".." => match stack.last().copied() {
                Some("..") => stack.push(".."),
                Some(_) => {
                    stack.pop();
                }
                None => {
                    if root.is_empty() {
                        stack.push("..");
                    }
                }
            },
            other => stack.push(other),
        }
    }
    let joined = stack.join("/");
    if root.is_empty() {
        if joined.is_empty() {
            ".".to_string()
        } else {
            joined
        }
    } else if root == "/" {
        if joined.is_empty() {
            "/".to_string()
        } else {
            format!("/{joined}")
        }
    } else if joined.is_empty() {
        root
    } else {
        format!("{root}{joined}")
    }
}

fn join_lexical(base: &str, relative: &str) -> String {
    let base = base.trim_end_matches('/');
    let relative = relative.trim_start_matches('/');
    if base.is_empty() {
        return lexical_normalize(&format!("/{relative}"));
    }
    lexical_normalize(&format!("{base}/{relative}"))
}

fn relative_to(path: &str, directory: &str) -> Option<String> {
    let path = path.trim_end_matches('/');
    let directory = directory.trim_end_matches('/');
    let rest = path.strip_prefix(directory)?;
    let rest = rest.strip_prefix('/')?;
    if rest.is_empty() {
        return None;
    }
    Some(rest.to_string())
}

fn canonicalize_best_effort(path: &str) -> Option<String> {
    let path_buf = PathBuf::from(path);
    if let Ok(canonical) = std::fs::canonicalize(&path_buf) {
        return Some(slash_path(&canonical.to_string_lossy()));
    }
    let mut suffix: Vec<String> = Vec::new();
    let mut current = path_buf.as_path();
    while let Some(parent) = current.parent() {
        let Some(name) = current.file_name() else {
            break;
        };
        suffix.push(name.to_string_lossy().into_owned());
        if let Ok(canonical) = std::fs::canonicalize(parent) {
            suffix.reverse();
            let mut result = slash_path(&canonical.to_string_lossy());
            for part in suffix {
                result = format!("{}/{}", result.trim_end_matches('/'), part);
            }
            return Some(lexical_normalize(&result));
        }
        current = parent;
    }
    None
}

fn wildcard_match(input: &str, pattern: &str) -> bool {
    let input: Vec<char> = input.replace('\\', "/").chars().collect();
    let pattern: Vec<char> = pattern.replace('\\', "/").chars().collect();
    let mut input_index = 0;
    let mut pattern_index = 0;
    let mut star: Option<usize> = None;
    let mut star_input = 0;
    while input_index < input.len() {
        if pattern_index < pattern.len()
            && (pattern[pattern_index] == '?' || pattern[pattern_index] == input[input_index])
        {
            input_index += 1;
            pattern_index += 1;
        } else if pattern_index < pattern.len() && pattern[pattern_index] == '*' {
            star = Some(pattern_index);
            star_input = input_index;
            pattern_index += 1;
        } else if let Some(star_index) = star {
            pattern_index = star_index + 1;
            star_input += 1;
            input_index = star_input;
        } else {
            return false;
        }
    }
    while pattern_index < pattern.len() && pattern[pattern_index] == '*' {
        pattern_index += 1;
    }
    pattern_index == pattern.len()
}

fn requested_resources(resources: &[String]) -> Vec<&str> {
    if resources.is_empty() {
        vec![""]
    } else {
        resources.iter().map(String::as_str).collect()
    }
}

fn always_allows(state: &State, session_id: &str, action: &str, resources: &[String]) -> bool {
    let Some(entries) = state.always.get(session_id) else {
        return false;
    };
    let action = canonical_action(action);
    requested_resources(resources).into_iter().all(|resource| {
        let candidates = normalize_resource(resource, None);
        entries.iter().any(|(remembered_action, pattern)| {
            action_matches(remembered_action, action)
                && candidates
                    .iter()
                    .any(|candidate| resource_matches(pattern, candidate))
        })
    })
}

fn remember_always(state: &mut State, session_id: &str, action: &str, resources: &[String]) {
    let action = canonical_action(action);
    let patterns: Vec<String> = if resources.is_empty() {
        vec!["*".to_string()]
    } else {
        resources.to_vec()
    };
    let entries = state.always.entry(session_id.to_string()).or_default();
    for pattern in patterns {
        let exists = entries
            .iter()
            .any(|(remembered_action, remembered_pattern)| {
                canonical_action(remembered_action) == action && remembered_pattern == &pattern
            });
        if !exists {
            entries.push((action.to_string(), pattern));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_object_evaluates_allow_deny_and_ask() {
        let config = json!({
            "read": "allow",
            "edit": { "*": "ask", "docs/**": "allow" },
            "bash": { "*": "ask", "rm *": "deny" }
        });
        let rules = parse_config_rules(&config);
        assert_eq!(
            evaluate(&rules, "read", &["src/main.rs".to_string()]),
            Effect::Allow
        );
        assert_eq!(
            evaluate(&rules, "edit", &["docs/a.md".to_string()]),
            Effect::Allow
        );
        assert_eq!(
            evaluate(&rules, "edit", &["src/a.rs".to_string()]),
            Effect::Ask
        );
        assert_eq!(
            evaluate(&rules, "bash", &["rm -rf build".to_string()]),
            Effect::Deny
        );
        assert_eq!(evaluate(&rules, "bash", &["ls".to_string()]), Effect::Ask);
        assert_eq!(evaluate(&rules, "webfetch", &[]), Effect::Ask);
        assert_eq!(evaluate(&rules, "grep", &[]), Effect::Allow);
        assert_eq!(
            evaluate(&rules, "read.extra", &["file".to_string()]),
            Effect::Allow
        );
    }

    #[test]
    fn config_string_and_wildcard_action_forms() {
        let deny_all = parse_config_rules(&json!("deny"));
        assert_eq!(evaluate(&deny_all, "read", &[]), Effect::Deny);
        let allow_all = parse_config_rules(&json!("allow"));
        assert_eq!(
            evaluate(&allow_all, "bash", &["anything".to_string()]),
            Effect::Allow
        );
        let wildcard_actions = parse_config_rules(&json!({ "*": { "bash": "allow" } }));
        assert_eq!(evaluate(&wildcard_actions, "bash", &[]), Effect::Allow);
        assert_eq!(evaluate(&wildcard_actions, "edit", &[]), Effect::Ask);
    }

    #[test]
    fn wildcard_matches_stars_and_question_marks() {
        assert!(wildcard_match("docs/deep/a.md", "docs/**"));
        assert!(wildcard_match("rm -rf build", "rm *"));
        assert!(wildcard_match("file1.txt", "file?.txt"));
        assert!(!wildcard_match("ls", "rm *"));
        assert!(!wildcard_match("file10.txt", "file?.txt"));
    }

    #[test]
    fn always_remember_allows_matching_resource_per_session() {
        let mut state = State::new();
        let resources = vec!["git status".to_string()];
        remember_always(&mut state, "ses_1", "bash", &resources);
        remember_always(&mut state, "ses_1", "bash", &resources);
        assert_eq!(state.always.get("ses_1").map(Vec::len), Some(1));
        assert!(always_allows(&state, "ses_1", "bash", &resources));
        assert!(!always_allows(
            &state,
            "ses_1",
            "bash",
            &["rm -rf /".to_string()]
        ));
        assert!(!always_allows(&state, "ses_2", "bash", &resources));
    }

    #[tokio::test]
    async fn reply_resolves_pending_request() {
        let state = Mutex::new(State::new());
        let events = EventBus::new();
        let mut subscriber = events.subscribe();
        let (tx, rx) = oneshot::channel();
        let info = json!({
            "id": "per_1",
            "sessionID": "ses_1",
            "action": "bash",
            "resources": ["git status"],
            "save": ["*"]
        });
        state
            .lock()
            .unwrap()
            .pending
            .insert("per_1".to_string(), Pending { info, tx: Some(tx) });

        resolve_reply(&state, &events, "ses_1", "per_1", "once").unwrap();
        assert_eq!(rx.await.unwrap(), "once");
        assert!(state.lock().unwrap().pending.is_empty());

        let frame: Value = serde_json::from_str(&subscriber.try_recv().unwrap()).unwrap();
        assert_eq!(frame["type"], "permission.replied");
        assert_eq!(frame["data"]["sessionID"], "ses_1");
        assert_eq!(frame["data"]["requestID"], "per_1");
        assert_eq!(frame["data"]["reply"], "once");

        assert!(resolve_reply(&state, &events, "ses_1", "per_1", "once").is_err());
        assert!(resolve_reply(&state, &events, "ses_1", "missing", "once").is_err());
        assert!(resolve_reply(&state, &events, "ses_1", "missing", "bogus").is_err());
    }

    #[tokio::test]
    async fn always_reply_remembers_rule() {
        let state = Mutex::new(State::new());
        let events = EventBus::new();
        let (tx, rx) = oneshot::channel();
        let info = json!({
            "id": "per_2",
            "sessionID": "ses_1",
            "action": "bash",
            "resources": ["git *"]
        });
        state
            .lock()
            .unwrap()
            .pending
            .insert("per_2".to_string(), Pending { info, tx: Some(tx) });

        resolve_reply(&state, &events, "ses_1", "per_2", "always").unwrap();
        assert_eq!(rx.await.unwrap(), "always");
        let guard = state.lock().unwrap();
        assert!(always_allows(
            &guard,
            "ses_1",
            "bash",
            &["git status".to_string()]
        ));
        assert!(!always_allows(&guard, "ses_1", "bash", &["ls".to_string()]));
    }

    #[test]
    fn array_rules_support_modern_rulesets() {
        let rules = parse_config_rules(&json!([
            { "action": "edit", "resource": "docs/**", "effect": "allow" },
            { "action": "bash", "resource": "*", "effect": "ask" },
            { "action": "bash", "resource": "rm *", "effect": "deny" },
            { "action": "*", "resource": "secrets/**", "effect": "deny" }
        ]));
        assert_eq!(
            evaluate(&rules, "edit", &["docs/a.md".to_string()]),
            Effect::Allow
        );
        assert_eq!(
            evaluate(&rules, "edit", &["src/a.rs".to_string()]),
            Effect::Ask
        );
        assert_eq!(evaluate(&rules, "bash", &["ls".to_string()]), Effect::Ask);
        assert_eq!(
            evaluate(&rules, "bash", &["rm -rf build".to_string()]),
            Effect::Deny
        );
        assert_eq!(
            evaluate(&rules, "read", &["secrets/key".to_string()]),
            Effect::Deny
        );
        assert_eq!(
            evaluate_rules(
                &[json!({ "action": "read", "resource": "*", "effect": "deny" })],
                "read",
                &[]
            ),
            Some(Decision::Deny)
        );
        assert_eq!(evaluate_rules(&[], "read", &[]), None);
    }

    #[test]
    fn context_is_a_read_only_default_allow_tool() {
        assert_eq!(evaluate(&[], "context", &[String::new()]), Effect::Allow);
        assert_eq!(evaluate(&[], "bash", &[String::new()]), Effect::Ask);
    }

    #[test]
    fn modern_permissions_override_legacy_permission() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("opencode.json"),
            r#"{
                "permission": { "edit": "deny" },
                "permissions": [
                    { "action": "edit", "resource": "docs/**", "effect": "allow" }
                ]
            }"#,
        )
        .unwrap();
        let config = ConfigService::load(dir.path()).unwrap();
        let service = PermissionService::new(config, EventBus::new());
        let rules = service.config_rules();
        assert_eq!(
            evaluate(&rules, "edit", &["docs/a.md".to_string()]),
            Effect::Allow
        );
        assert_eq!(
            evaluate(&rules, "edit", &["src/a.rs".to_string()]),
            Effect::Deny
        );
    }

    #[test]
    fn write_edit_patch_map_to_canonical_edit_action() {
        let rules = parse_config_rules(&json!({
            "edit": { "*": "ask", "docs/**": "allow" },
            "bash": "allow"
        }));
        for action in ["write", "edit", "patch"] {
            assert_eq!(
                evaluate(&rules, action, &["docs/a.md".to_string()]),
                Effect::Allow
            );
            assert_eq!(
                evaluate(&rules, action, &["src/a.rs".to_string()]),
                Effect::Ask
            );
        }
        assert_eq!(evaluate(&rules, "bash", &[]), Effect::Allow);

        let deny = parse_config_rules(&json!([
            { "action": "edit", "resource": "*", "effect": "deny" }
        ]));
        assert_eq!(evaluate(&deny, "write", &[]), Effect::Deny);

        let mut state = State::new();
        remember_always(&mut state, "ses_1", "write", &["docs/a.md".to_string()]);
        assert!(always_allows(
            &state,
            "ses_1",
            "edit",
            &["docs/a.md".to_string()]
        ));
        assert!(always_allows(
            &state,
            "ses_1",
            "patch",
            &["docs/a.md".to_string()]
        ));
    }

    #[test]
    fn path_normalization_matches_relative_and_absolute_variants() {
        let directory = Some("/project");
        for input in [
            "secrets/a",
            "./secrets/a",
            "secrets/../secrets/a",
            "secrets\\a",
            "/project/secrets/a",
            "/project/./secrets/../secrets/a",
        ] {
            let rules = parse_config_rules(&json!([
                { "action": "edit", "resource": "secrets/**", "effect": "deny" }
            ]));
            assert_eq!(
                evaluate_in(&rules, "write", &[input.to_string()], directory),
                Effect::Deny,
                "expected deny for {input}"
            );
        }
        let candidates = normalize_resource("secrets\\a", directory);
        assert!(candidates.contains(&"secrets/a".to_string()));
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate.ends_with("/project/secrets/a"))
        );

        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("secrets").join("a");
        std::fs::create_dir_all(secret.parent().unwrap()).unwrap();
        std::fs::write(&secret, "x").unwrap();
        let dir_text = dir.path().to_string_lossy().to_string();
        let absolute = secret.to_string_lossy().to_string();
        let rules = parse_config_rules(&json!([
            { "action": "read", "resource": "secrets/**", "effect": "deny" }
        ]));
        for input in [
            absolute.clone(),
            "./secrets/a".to_string(),
            format!("{dir_text}/./secrets/../secrets/a"),
        ] {
            assert_eq!(
                evaluate_in(&rules, "read", &[input.clone()], Some(&dir_text)),
                Effect::Deny,
                "expected deny for {input}"
            );
        }
    }

    #[tokio::test]
    async fn clear_session_emits_replied_and_removes_pending() {
        let dir = tempfile::tempdir().unwrap();
        let service =
            PermissionService::new(ConfigService::load(dir.path()).unwrap(), EventBus::new());
        let events = service.inner.events.clone();
        let mut subscriber = events.subscribe();
        let (tx, rx) = oneshot::channel();
        service.state().pending.insert(
            "per_clear".to_string(),
            Pending {
                info: json!({
                    "id": "per_clear",
                    "sessionID": "ses_clear",
                    "action": "bash",
                    "resources": ["ls"]
                }),
                tx: Some(tx),
            },
        );
        let (other_tx, _other_rx) = oneshot::channel();
        service.state().pending.insert(
            "per_other".to_string(),
            Pending {
                info: json!({
                    "id": "per_other",
                    "sessionID": "ses_other",
                    "action": "bash",
                    "resources": ["ls"]
                }),
                tx: Some(other_tx),
            },
        );

        service.clear_session("ses_clear");

        let frame: Value = serde_json::from_str(&subscriber.try_recv().unwrap()).unwrap();
        assert_eq!(frame["type"], "permission.replied");
        assert_eq!(frame["data"]["sessionID"], "ses_clear");
        assert_eq!(frame["data"]["requestID"], "per_clear");
        assert_eq!(frame["data"]["reply"], "reject");
        // The pending entry is removed before the event, so a late reply cannot resolve it twice.
        assert!(service.reply("ses_clear", "per_clear", "once", false).is_err());
        assert_eq!(rx.await.unwrap(), "reject");
        assert!(service.pending(Some("ses_clear")).is_empty());
        assert_eq!(service.pending(Some("ses_other")).len(), 1);
    }

    #[tokio::test]
    async fn aborted_ask_removes_pending_entry() {
        let dir = tempfile::tempdir().unwrap();
        let events = EventBus::new();
        let service =
            PermissionService::new(ConfigService::load(dir.path()).unwrap(), events.clone());
        let mut subscriber = events.subscribe();
        let asking = service.clone();
        let handle = tokio::spawn(async move {
            asking
                .ask("ses_abort", "bash", &["ls".to_string()], None)
                .await
        });
        let asked = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let payload = subscriber.recv().await.unwrap();
                let event: Value = serde_json::from_str(&payload).unwrap();
                if event["type"] == "permission.asked" {
                    return event;
                }
            }
        })
        .await
        .expect("permission.asked timed out");
        assert_eq!(asked["data"]["sessionID"], "ses_abort");
        assert_eq!(service.pending(Some("ses_abort")).len(), 1);

        handle.abort();
        let _ = handle.await;
        assert!(service.pending(Some("ses_abort")).is_empty());
    }

    #[tokio::test]
    async fn chat_agent_denies_every_tool_action() {
        let dir = tempfile::tempdir().unwrap();
        let service =
            PermissionService::new(ConfigService::load(dir.path()).unwrap(), EventBus::new());
        for action in ["read", "write", "edit", "bash", "subagent", "webfetch"] {
            let decision = service
                .authorize_in(
                    "ses_chat",
                    "chat",
                    action,
                    &["*".to_string()],
                    None,
                    Some("/project"),
                )
                .await;
            assert_eq!(
                decision,
                Decision::Deny,
                "{action} should be denied in chat mode"
            );
        }
        // Swarm keeps build's permissions.
        assert_eq!(
            service
                .authorize_in(
                    "ses_swarm",
                    "swarm",
                    "read",
                    &["src/lib.rs".to_string()],
                    None,
                    Some("/project"),
                )
                .await,
            Decision::Allow
        );
    }
}
