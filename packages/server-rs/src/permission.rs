//! Permission evaluation, pending approval requests, and in-memory "allow always" approvals.
//!
//! A request is evaluated against the configured rules (last matching rule wins). `allow` and `deny`
//! settle immediately. `ask` consults the session's in-memory always approvals, and otherwise emits
//! `permission.asked` and waits for a reply delivered through [`PermissionService::reply`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::bail;
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;

use crate::config::ConfigService;
use crate::events::EventBus;
use crate::util::new_id;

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
            }),
        }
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
        let _ = agent;
        let rules = self.config_rules();
        match evaluate(&rules, action, resources) {
            Effect::Allow => Decision::Allow,
            Effect::Deny => Decision::Deny,
            Effect::Ask => self.ask(session_id, action, resources, metadata).await,
        }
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
        self.inner.events.emit("permission.asked", info);

        let reply = rx.await;
        {
            let mut state = self.state();
            state.pending.remove(&request_id);
        }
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
        resolve_reply(
            &self.inner.state,
            &self.inner.events,
            session_id,
            request_id,
            reply,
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

    /// Rules that apply to a session (config rules + in-memory always-allowed rules).
    pub fn list_rules(&self) -> Vec<Value> {
        let configured = self.config_rules();
        let mut rules: Vec<Value> = configured.iter().map(rule_to_json).collect();
        let state = self.state();
        for entries in state.always.values() {
            for (action, resource) in entries {
                rules.push(json!({
                    "action": action,
                    "resource": resource,
                    "effect": "allow",
                }));
            }
        }
        rules
    }

    /// Drop pending requests of a session (called when a session is deleted/interrupted).
    pub fn clear_session(&self, session_id: &str) {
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
            // Dropping the pending entry drops its sender, so the awaiting authorize resolves to Deny.
            state.pending.remove(&id);
        }
        state.always.remove(session_id);
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock_state(&self.inner.state)
    }

    fn config_rules(&self) -> Vec<Rule> {
        let raw = self.inner.config.permission();
        parse_config_rules(&raw)
    }
}

fn lock_state(state: &Mutex<State>) -> MutexGuard<'_, State> {
    match state.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn resolve_reply(
    state: &Mutex<State>,
    events: &EventBus,
    session_id: &str,
    request_id: &str,
    reply: &str,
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
    }
    let tx = pending.tx.take();
    drop(guard);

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
        Value::Object(map) => map
            .iter()
            .flat_map(|(action, raw)| parse_action_entry(action, raw))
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

fn evaluate(rules: &[Rule], action: &str, resources: &[String]) -> Effect {
    if resources.is_empty() {
        return evaluate_resource(rules, action, "");
    }
    let mut has_deny = false;
    let mut has_ask = false;
    for resource in resources {
        match evaluate_resource(rules, action, resource) {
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

fn evaluate_resource(rules: &[Rule], action: &str, resource: &str) -> Effect {
    let mut matched = None;
    for rule in rules {
        if action_matches(&rule.action, action) && resource_matches(&rule.resource, resource) {
            matched = Some(rule.effect);
        }
    }
    match matched {
        Some(effect) => effect,
        None => default_effect(action),
    }
}

fn default_effect(action: &str) -> Effect {
    match action {
        "read" | "grep" | "glob" | "list" | "todowrite" | "skill" => Effect::Allow,
        _ => Effect::Ask,
    }
}

fn action_matches(pattern: &str, action: &str) -> bool {
    if pattern == "*" || pattern == action {
        return true;
    }
    match action.strip_prefix(pattern) {
        Some(rest) => rest.starts_with('.'),
        None => false,
    }
}

fn resource_matches(pattern: &str, resource: &str) -> bool {
    pattern == "*" || wildcard_match(resource, pattern)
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
    requested_resources(resources).into_iter().all(|resource| {
        entries.iter().any(|(remembered_action, pattern)| {
            action_matches(remembered_action, action) && resource_matches(pattern, resource)
        })
    })
}

fn remember_always(state: &mut State, session_id: &str, action: &str, resources: &[String]) {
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
                remembered_action == action && remembered_pattern == &pattern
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
}
