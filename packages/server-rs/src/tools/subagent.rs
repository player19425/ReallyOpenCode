//! The `subagent` tool: spawns or steers a child session and registers a background job.

use serde_json::{Value, json};

use crate::jobs::{JobService, StartSubagentInput};
use crate::session::{CreateSessionInput, PromptRequest, SessionService};
use crate::store::SessionFilter;
use crate::tools::{Tool, ToolContext, ToolError, ToolFuture, ToolOutput};
use crate::util::str_field;

/// `reallyopencode.mega_swarm` from the separate settings file. A limit of 0 means unlimited; the defaults
/// allow dozens of concurrent children (64 / 64 / depth 3) and match the Settings dialog.
pub const DEFAULT_MAX_CHILDREN: usize = 64;
pub const DEFAULT_MAX_ACTIVE: usize = 64;
pub const DEFAULT_MAX_DEPTH: usize = 3;
pub const MAX_CHILDREN_CAP: usize = 1024;
pub const MAX_ACTIVE_CAP: usize = 1024;
pub const MAX_DEPTH_CAP: usize = 64;

#[derive(Debug, Clone, Copy)]
struct MegaSwarm {
    enabled: bool,
    /// 0 = unlimited.
    max_children: usize,
    /// 0 = unlimited.
    max_active: usize,
    max_depth: usize,
}

impl MegaSwarm {
    fn read(config: &crate::config::ConfigService) -> Self {
        let root = config.get("reallyopencode").unwrap_or(Value::Null);
        let swarm = root.get("mega_swarm").unwrap_or(&Value::Null);
        let flag = |key: &str, default: bool| {
            swarm.get(key).and_then(Value::as_bool).unwrap_or(default)
        };
        let number = |key: &str, default: u64, max: u64| {
            swarm
                .get(key)
                .and_then(Value::as_u64)
                .unwrap_or(default)
                .min(max) as usize
        };
        Self {
            enabled: flag("enabled", false),
            max_children: number("max_children", DEFAULT_MAX_CHILDREN as u64, MAX_CHILDREN_CAP as u64),
            max_active: number("max_active", DEFAULT_MAX_ACTIVE as u64, MAX_ACTIVE_CAP as u64),
            max_depth: number("max_depth", DEFAULT_MAX_DEPTH as u64, MAX_DEPTH_CAP as u64).max(1),
        }
    }

    fn children_reached(&self, count: usize) -> bool {
        self.max_children > 0 && count >= self.max_children
    }

    fn active_reached(&self, count: usize) -> bool {
        self.max_active > 0 && count >= self.max_active
    }
}

pub struct SubagentTool {
    name: &'static str,
    sessions: SessionService,
    jobs: JobService,
}

impl SubagentTool {
    pub fn new(name: &'static str, sessions: SessionService, jobs: JobService) -> Self {
        Self {
            name,
            sessions,
            jobs,
        }
    }

    async fn execute_inner(
        &self,
        input: Value,
        ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let agent_id = require_non_empty(&input, "agent")?;
        let description = require_non_empty(&input, "description")?;
        let prompt = require_string(&input, "prompt")?;
        let model_input = optional_non_empty(&input, "model")?;
        let existing_id = optional_non_empty(&input, "sessionID")?;
        let join = input.get("join").and_then(Value::as_bool).unwrap_or(false);

        let parent = self
            .sessions
            .get(&ctx.session_id)
            .map_err(|_| ToolError::new(format!("Parent session not found: {}", ctx.session_id)))?;

        let mega = MegaSwarm::read(&self.sessions.config);
        let depth_limit = if mega.enabled {
            mega.max_depth
        } else {
            self.depth_limit()
        };
        let mut current = parent.clone();
        let mut reached = true;
        for _ in 0..depth_limit {
            let Some(parent_id) = str_field(&current, "parentID") else {
                reached = false;
                break;
            };
            let Ok(next) = self.sessions.get(parent_id) else {
                reached = false;
                break;
            };
            current = next;
        }
        if reached {
            let hint = if mega.enabled {
                "Raise \"mega_swarm.max_depth\" in reallyopencode.json or turn Mega Swarm off."
            } else {
                "Enable Mega Swarm in Settings or increase \"experimental.subagent_depth\" to allow nested subagents."
            };
            return Err(ToolError::new(format!(
                "Subagent depth limit reached ({depth_limit}). {hint}"
            )));
        }
        if mega.enabled {
            let children = self
                .sessions
                .db
                .list_sessions(SessionFilter {
                    parent_id: Some(Some(ctx.session_id.clone())),
                    archived: Some(false),
                    limit: None,
                    ..Default::default()
                })
                .unwrap_or_default();
            if existing_id.is_none() && mega.children_reached(children.len()) {
                return Err(ToolError::new(format!(
                    "Mega Swarm limit reached: this agent may have at most {} subagents (mega_swarm.max_children).",
                    mega.max_children
                )));
            }
            let active = children
                .iter()
                .filter(|child| {
                    child
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| self.sessions.is_active(id))
                })
                .count();
            let continuing_active = existing_id
                .as_deref()
                .is_some_and(|id| self.sessions.is_active(id));
            if !continuing_active && mega.active_reached(active) {
                return Err(ToolError::new(format!(
                    "Mega Swarm limit reached: this agent may run at most {} subagents at once (mega_swarm.max_active).",
                    mega.max_active
                )));
            }
        }

        let agents = crate::api::handlers::builtin_agents_for_config(&self.sessions.config);
        let Some(agent) = agents
            .iter()
            .find(|candidate| {
                str_field(candidate, "id") == Some(agent_id.as_str())
                    || str_field(candidate, "name") == Some(agent_id.as_str())
            })
            .cloned()
        else {
            return Err(ToolError::new(format!("Unknown agent: {agent_id}")));
        };
        let agent_id = str_field(&agent, "id")
            .unwrap_or(agent_id.as_str())
            .to_string();
        if str_field(&agent, "mode") == Some("primary") {
            return Err(ToolError::new(format!(
                "Agent {agent_id} cannot run as a subagent"
            )));
        }

        // Model customization from `reallyopencode.models`:
        // - inherit: per-agent override, otherwise the parent session model
        // - fixed: per-agent override, otherwise the configured subagent model, otherwise parent
        // - auto (default): per-agent override, explicit tool model, configured subagent model, agent
        //   config model, then parent session model.
        let preferences = crate::model_settings::ModelPreferences::read(&self.sessions.config);
        let policy = preferences.policy;
        let configured_override = preferences
            .override_for(&agent_id)
            .and_then(|model| crate::model_settings::validated_model(&self.sessions.providers, model));
        let configured_subagent = preferences
            .subagent
            .as_ref()
            .and_then(|model| crate::model_settings::validated_model(&self.sessions.providers, model));
        let model_override = match model_input {
            Some(text) if policy == crate::model_settings::SubagentPolicy::Auto => {
                Some(parse_model_ref(&text)?)
            }
            _ => None,
        };
        let explicit_model = match model_override {
            Some(model) => {
                validate_model(&self.sessions, &model)?;
                Some(model)
            }
            None => None,
        };
        let agent_model = agent
            .get("model")
            .and_then(normalize_model_value)
            .map(|model| strip_model_variant(&model));
        let parent_model = parent
            .get("model")
            .filter(|model| !model.is_null())
            .and_then(normalize_model_value)
            .map(|model| strip_model_variant(&model));
        let auto_model = if let Some(model) = explicit_model.clone() {
            Some(model)
        } else if let Some(model) = configured_subagent.clone() {
            Some(model)
        } else if let Some(model) = agent_model.clone() {
            validate_model(&self.sessions, &model)?;
            Some(model)
        } else {
            parent_model.clone()
        };
        let child_model = match policy {
            crate::model_settings::SubagentPolicy::Inherit => configured_override.or(parent_model.clone()),
            crate::model_settings::SubagentPolicy::Fixed => configured_override
                .or(configured_subagent.clone())
                .or(parent_model.clone()),
            crate::model_settings::SubagentPolicy::Auto => configured_override.or(auto_model),
        };

        let existing = match existing_id.as_deref() {
            Some(id) => {
                let session = self
                    .sessions
                    .get(id)
                    .map_err(|_| ToolError::new(format!("Subagent session not found: {id}")))?;
                if str_field(&session, "parentID") != Some(ctx.session_id.as_str()) {
                    return Err(ToolError::new(format!(
                        "Session {id} is not a child of the current session"
                    )));
                }
                Some(session)
            }
            None => None,
        };

        // Existing children keep their model unless their agent changes or `auto` passes an explicit
        // override. New children use the resolved role model.
        let switched = existing
            .as_ref()
            .is_some_and(|session| str_field(session, "agent") != Some(agent_id.as_str()));
        let switched_model = switched.then(|| child_model.clone()).flatten();
        let existing_model = explicit_model.or(switched_model);

        // Capture the message cursor before prompting so a fast child cannot outrun the job's
        // report boundary.
        let after_seq = existing.as_ref().map(|session| {
            let id = str_field(session, "id").unwrap_or_default();
            self.sessions.db.last_message_seq(id).unwrap_or(0)
        });

        let is_new = existing.is_none();
        let child_id;
        if let Some(session) = existing.as_ref() {
            let id = str_field(session, "id").unwrap_or_default().to_string();
            if switched {
                self.sessions
                    .switch_agent(&id, &agent_id)
                    .await
                    .map_err(|error| {
                        ToolError::new(format!(
                            "Failed to switch subagent session: {id}: {}",
                            error.message
                        ))
                    })?;
            }
            if let Some(model) = existing_model {
                self.sessions
                    .switch_model(&id, model)
                    .await
                    .map_err(|error| {
                        ToolError::new(format!(
                            "Failed to switch subagent session: {id}: {}",
                            error.message
                        ))
                    })?;
            }
            child_id = id;
        } else {
            let mut create = CreateSessionInput {
                parent_id: Some(ctx.session_id.clone()),
                title: Some(description.clone()),
                agent: Some(agent_id.clone()),
                ..Default::default()
            };
            create.model = child_model;
            let created = self.sessions.create(create).await.map_err(|error| {
                ToolError::new(format!(
                    "Failed to create subagent session: {}",
                    error.message
                ))
            })?;
            child_id = str_field(&created, "id")
                .ok_or_else(|| ToolError::new("Created subagent session has no id"))?
                .to_string();
        }

        let text = if is_new {
            format!("You are a subagent spawned by another session.\n{prompt}")
        } else {
            prompt
        };
        let prompt_request = PromptRequest {
            text,
            // New children are admitted without waking: the job owns starting the first run.
            // Existing children receive follow-ups normally (steer if active, resume if idle).
            resume: if is_new { Some(false) } else { None },
            delivery: Some("steer".to_string()),
            ..Default::default()
        };
        if let Err(error) = self.sessions.prompt(&child_id, prompt_request).await {
            return Err(ToolError::new(format!(
                "Failed to prompt subagent: {child_id}: {}",
                error.message
            )));
        }

        let start_run = is_new;
        let job = self
            .jobs
            .start_subagent(
                &self.sessions,
                StartSubagentInput {
                    parent_id: ctx.session_id.clone(),
                    child_id: child_id.clone(),
                    agent: agent_id,
                    description: description.clone(),
                    quiet: join,
                    after_seq,
                    start_run,
                },
            )
            .map_err(|error| {
                ToolError::new(format!("Failed to start subagent job: {}", error.message))
            })?;

        if join {
            let notification_id = str_field(&job, "notificationID")
                .unwrap_or_default()
                .to_string();
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
            loop {
                let current = self
                    .jobs
                    .get_job(&child_id)
                    .or_else(|| (!notification_id.is_empty()).then(|| self.jobs.get_job(&notification_id)).flatten());
                if let Some(row) = current.as_ref()
                    && str_field(row, "status") != Some("running")
                {
                    let child = self.sessions.get(&child_id).ok();
                    let (state, body) = crate::jobs::classify_outcome(
                        &self.sessions.db,
                        &child_id,
                        child.as_ref(),
                        after_seq.unwrap_or(0),
                    );
                    let status = str_field(row, "status").unwrap_or(state);
                    let output = format!(
                        "Subagent {child_id} finished ({status}).\n{body}"
                    );
                    return Ok(ToolOutput::text(output)
                        .with_metadata(json!({ "sessionID": child_id, "status": status })));
                }
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        }

        let output = format!(
            "The subagent is working in the background (sessionID: {child_id}). You will receive a <background-result kind=\"subagent\"> message when it goes idle, and again after each later round of work.\n\
DO NOT sleep, poll, proactively check on its progress, or duplicate this subagent's work.\n\
Work on non-overlapping tasks, or briefly tell the user what you launched and end your response.\n\
To send it follow-ups or change its instructions while it runs, call subagent again with this sessionID."
        );
        Ok(ToolOutput::text(output)
            .with_metadata(json!({ "sessionID": child_id, "status": "running" })))
    }

    fn depth_limit(&self) -> usize {
        self.sessions
            .config
            .get("experimental")
            .and_then(|value| value.get("subagent_depth").cloned())
            .and_then(|value| value.as_u64())
            .unwrap_or(2) as usize
    }
}

impl Tool for SubagentTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "Spawns an agent in a child session to work on the specified task.\n\
Subagents always run in the background: the call returns immediately with a sessionID, and you receive a `<background-result kind=\"subagent\">` message each time the child goes idle, including after later work.\n\
Keep working on non-overlapping tasks, or briefly tell the user what you launched and end your response. Do not sleep, poll, or proactively check on the child's progress.\n\
New child sessions start with fresh context, so include all relevant context and instructions when you don't pass a sessionID.\n\
Pass the returned sessionID to continue that specific child conversation. A follow-up to a running child joins its current run."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "agent": {
                    "type": "string",
                    "description": "The type of specialized agent to use for this task."
                },
                "description": {
                    "type": "string",
                    "description": "A short 3-5 word label for the task, displayed to the user"
                },
                "prompt": {
                    "type": "string",
                    "description": "The task for the subagent to perform"
                },
                "model": {
                    "type": "string",
                    "description": "Optional \"providerID/modelID\" (or \"providerID/modelID#variant\") override when models.subagent_policy is auto; ignored when fixed or inherit."
                },
                "sessionID": {
                    "type": "string",
                    "description": "Send a follow-up to an existing subagent, running or finished. Omit to start a new one."
                },
                "join": {
                    "type": "boolean",
                    "description": "Wait for the subagent to settle and return its final result now (basic hold/join) instead of reporting back in the background. Defaults to false."
                }
            },
            "required": ["agent", "description", "prompt"]
        })
    }

    fn execute<'a>(&'a self, input: Value, ctx: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            if !input.is_object() {
                return Err(ToolError::new("Invalid subagent input: expected an object"));
            }
            self.execute_inner(input, ctx).await
        })
    }
}

fn require_string(input: &Value, key: &str) -> Result<String, ToolError> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| ToolError::new(format!("Invalid subagent input: missing {key}")))
}

fn require_non_empty(input: &Value, key: &str) -> Result<String, ToolError> {
    let value = require_string(input, key)?;
    if value.trim().is_empty() {
        return Err(ToolError::new(format!(
            "Invalid subagent input: {key} must not be empty"
        )));
    }
    Ok(value)
}

fn optional_non_empty(input: &Value, key: &str) -> Result<Option<String>, ToolError> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if value.is_empty() => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(ToolError::new(format!(
            "Invalid subagent input: {key} must be a string"
        ))),
    }
}

fn normalize_model_value(value: &Value) -> Option<Value> {
    match value {
        Value::String(text) => parse_model_ref(text).ok(),
        Value::Object(map) => {
            let provider = map.get("providerID").and_then(Value::as_str)?;
            let id = map
                .get("id")
                .or_else(|| map.get("model"))
                .or_else(|| map.get("modelID"))
                .and_then(Value::as_str)?;
            if provider.trim().is_empty() || id.trim().is_empty() {
                return None;
            }
            let mut model = json!({ "providerID": provider, "id": id });
            if let Some(variant) = map.get("variant").and_then(Value::as_str) {
                if !variant.is_empty() {
                    model["variant"] = json!(variant);
                }
            }
            Some(model)
        }
        _ => None,
    }
}

fn strip_model_variant(model: &Value) -> Value {
    let mut model = model.clone();
    if let Some(object) = model.as_object_mut() {
        object.remove("variant");
    }
    model
}

fn validate_model(sessions: &SessionService, model: &Value) -> Result<(), ToolError> {
    let provider = str_field(model, "providerID")
        .or_else(|| str_field(model, "provider"))
        .unwrap_or("");
    let id = str_field(model, "id")
        .or_else(|| str_field(model, "model"))
        .unwrap_or("");
    if provider.trim().is_empty() || id.trim().is_empty() {
        return Err(ToolError::new(
            "Invalid subagent model: expected providerID/modelID",
        ));
    }
    sessions
        .providers
        .resolve_model(provider, id)
        .map(|_| ())
        .map_err(|error| ToolError::new(format!("Invalid subagent model: {error}")))
}

fn parse_model_ref(input: &str) -> Result<Value, ToolError> {
    let (reference, variant) = match input.split_once('#') {
        Some((reference, variant)) if !variant.is_empty() => (reference, Some(variant)),
        Some((reference, _)) => (reference, None),
        None => (input, None),
    };
    let Some((provider, id)) = reference.split_once('/') else {
        return Err(ToolError::new(format!(
            "Invalid model reference: {input}. Expected providerID/modelID."
        )));
    };
    if provider.is_empty() || id.is_empty() {
        return Err(ToolError::new(format!(
            "Invalid model reference: {input}. Expected providerID/modelID."
        )));
    }
    let mut model = json!({ "providerID": provider, "id": id });
    if let Some(variant) = variant {
        if let Some(obj) = model.as_object_mut() {
            obj.insert("variant".into(), json!(variant));
        }
    }
    Ok(model)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigService;
    use crate::events::EventBus;
    use crate::permission::PermissionService;
    use crate::providers::Providers;
    use crate::store::Store;
    use crate::tools::ToolRegistry;

    struct TestEnv {
        tool: SubagentTool,
        sessions: SessionService,
        jobs: JobService,
        store: Store,
        ctx: ToolContext,
        _dir: tempfile::TempDir,
    }

    async fn env() -> TestEnv {
        env_with_config(None).await
    }

    async fn env_with_config(contents: Option<&str>) -> TestEnv {
        env_with_files(contents, None).await
    }

    async fn env_with_files(really: Option<&str>, opencode: Option<&str>) -> TestEnv {
        let dir = tempfile::tempdir().unwrap();
        if let Some(contents) = really {
            std::fs::write(dir.path().join("reallyopencode.json"), contents).unwrap();
        }
        if let Some(contents) = opencode {
            std::fs::write(dir.path().join("opencode.json"), contents).unwrap();
        }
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
        let tool = SubagentTool::new("subagent", sessions.clone(), jobs.clone());
        let ctx = ToolContext {
            session_id: "ses_root".to_string(),
            agent: "build".to_string(),
            message_id: "msg_1".to_string(),
            call_id: "call_1".to_string(),
            directory: dir.path().to_path_buf(),
            environment: Vec::new(),
            snapshot: None,
        };
        TestEnv {
            tool,
            sessions,
            jobs,
            store,
            ctx,
            _dir: dir,
        }
    }

    async fn create(env: &TestEnv, id: &str, parent: Option<&str>) {
        env.sessions
            .create(CreateSessionInput {
                id: Some(id.to_string()),
                parent_id: parent.map(str::to_string),
                title: Some(format!("Session {id}")),
                agent: Some("build".to_string()),
                model: Some(json!({ "providerID": "missing", "id": "missing" })),
                ..Default::default()
            })
            .await
            .unwrap();
    }

    const TEST_PROVIDERS: &str = r#"{
        "provider": {
            "test": {
                "name": "Test",
                "options": { "baseURL": "http://127.0.0.1:9/v1", "apiKey": "x" },
                "models": {
                    "main": { "name": "Main" },
                    "sub": { "name": "Sub" },
                    "fast": { "name": "Fast" },
                    "alt": { "name": "Alt" }
                }
            }
        }
    }"#;

    async fn spawn_child_model(env: &TestEnv, agent: &str, model: Option<&str>) -> Value {
        let mut input = json!({ "agent": agent, "description": "model test", "prompt": "hello" });
        if let Some(model) = model {
            input["model"] = json!(model);
        }
        let output = env.tool.execute(input, &env.ctx).await.expect("spawn subagent");
        let child_id = output.metadata.unwrap()["sessionID"].as_str().unwrap().to_string();
        env.sessions.get(&child_id).unwrap()["model"].clone()
    }

    #[tokio::test]
    async fn model_roles_select_chat_subagent_and_per_agent_models() {
        let env = env_with_files(
            Some(r#"{"models":{"chat":"test/main","subagent":"test/sub","subagent_policy":"auto","subagent_overrides":{"explore":"test/fast"}}}"#),
            Some(TEST_PROVIDERS),
        )
        .await;
        // New top-level chats use the configured chat model when none is passed explicitly.
        let root = env
            .sessions
            .create(CreateSessionInput {
                id: Some("ses_root".to_string()),
                title: Some("Root".to_string()),
                agent: Some("build".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(root["model"], json!({"providerID":"test","id":"main"}));

        // Auto: configured subagent model by default, per-agent override wins, explicit model wins over default.
        assert_eq!(spawn_child_model(&env, "general", None).await, json!({"providerID":"test","id":"sub"}));
        assert_eq!(spawn_child_model(&env, "explore", None).await, json!({"providerID":"test","id":"fast"}));
        assert_eq!(
            spawn_child_model(&env, "general", Some("test/alt")).await,
            json!({"providerID":"test","id":"alt"})
        );

        // Fixed: the configured subagent model wins over an explicit tool model.
        let fixed = r#"{"models":{"subagent":"test/sub","subagent_policy":"fixed","subagent_overrides":{"explore":"test/fast"}}}"#;
        std::fs::write(env._dir.path().join("reallyopencode.json"), fixed).unwrap();
        env.sessions.config.reload().unwrap();
        assert_eq!(
            spawn_child_model(&env, "general", Some("test/alt")).await,
            json!({"providerID":"test","id":"sub"})
        );
        assert_eq!(spawn_child_model(&env, "explore", Some("test/alt")).await, json!({"providerID":"test","id":"fast"}));

        // Inherit: subagents use the parent chat model; per-agent overrides still apply.
        let inherit = r#"{"models":{"subagent":"test/sub","subagent_policy":"inherit","subagent_overrides":{"explore":"test/fast"}}}"#;
        std::fs::write(env._dir.path().join("reallyopencode.json"), inherit).unwrap();
        env.sessions.config.reload().unwrap();
        assert_eq!(
            spawn_child_model(&env, "general", Some("test/alt")).await,
            json!({"providerID":"test","id":"main"})
        );
        assert_eq!(spawn_child_model(&env, "explore", None).await, json!({"providerID":"test","id":"fast"}));
    }

    #[tokio::test]
    async fn rejects_unknown_and_primary_agents_and_invalid_input() {
        let env = env().await;
        create(&env, "ses_root", None).await;

        let unknown = env
            .tool
            .execute(
                json!({ "agent": "nope", "description": "x", "prompt": "y" }),
                &env.ctx,
            )
            .await
            .unwrap_err();
        assert!(unknown.message.contains("Unknown agent: nope"));

        let primary = env
            .tool
            .execute(
                json!({ "agent": "build", "description": "x", "prompt": "y" }),
                &env.ctx,
            )
            .await
            .unwrap_err();
        assert!(primary.message.contains("cannot run as a subagent"));

        let missing = env
            .tool
            .execute(json!({ "agent": "general", "description": "x" }), &env.ctx)
            .await
            .unwrap_err();
        assert!(missing.message.contains("missing prompt"));

        let bad_model = env
            .tool
            .execute(
                json!({ "agent": "general", "description": "x", "prompt": "y", "model": "nope" }),
                &env.ctx,
            )
            .await
            .unwrap_err();
        assert!(bad_model.message.contains("Invalid model reference"));
    }

    #[tokio::test]
    async fn enforces_depth_limit_and_existing_child_ownership() {
        let env = env().await;
        create(&env, "ses_root", None).await;
        create(&env, "ses_mid", Some("ses_root")).await;
        create(&env, "ses_leaf", Some("ses_mid")).await;
        create(&env, "ses_other", None).await;
        create(&env, "ses_foreign", Some("ses_other")).await;

        let leaf_ctx = ToolContext {
            session_id: "ses_leaf".to_string(),
            ..env.ctx.clone()
        };
        let err = env
            .tool
            .execute(
                json!({ "agent": "general", "description": "x", "prompt": "y" }),
                &leaf_ctx,
            )
            .await
            .unwrap_err();
        assert!(err.message.contains("Subagent depth limit reached (2)"));

        let err = env
            .tool
            .execute(
                json!({
                    "agent": "general",
                    "description": "x",
                    "prompt": "y",
                    "sessionID": "ses_foreign"
                }),
                &env.ctx,
            )
            .await
            .unwrap_err();
        assert!(
            err.message
                .contains("is not a child of the current session")
        );

        let err = env
            .tool
            .execute(
                json!({
                    "agent": "general",
                    "description": "x",
                    "prompt": "y",
                    "sessionID": "ses_missing"
                }),
                &env.ctx,
            )
            .await
            .unwrap_err();
        assert!(err.message.contains("Subagent session not found"));
    }

    #[tokio::test]
    async fn mega_swarm_defaults_are_generous_and_zero_means_unlimited() {
        let default_env = env().await;
        let defaults = MegaSwarm::read(&default_env.sessions.config);
        assert!(!defaults.enabled);
        assert_eq!(defaults.max_children, 64);
        assert_eq!(defaults.max_active, 64);
        assert_eq!(defaults.max_depth, 3);

        let env = env_with_config(Some(
            r#"{"mega_swarm":{"enabled":true,"max_children":0,"max_active":0,"max_depth":3}}"#,
        ))
        .await;
        create(&env, "ses_root", None).await;
        // 100 children are allowed when the limits are 0 (unlimited) and archived ones do not count.
        for index in 0..100 {
            create(&env, &format!("ses_c{index}"), Some("ses_root")).await;
        }
        create(&env, "ses_archived", Some("ses_root")).await;
        env.sessions
            .update("ses_archived", None, None, None, Some(true))
            .await
            .unwrap();
        let mega = MegaSwarm::read(&env.sessions.config);
        assert_eq!(mega.max_children, 0);
        assert_eq!(mega.max_active, 0);
        assert!(!mega.children_reached(100));
        assert!(!mega.active_reached(100));
    }

    #[tokio::test]
    async fn mega_swarm_counts_only_non_archived_children_and_honors_active_limit() {
        let env = env_with_config(Some(
            r#"{"mega_swarm":{"enabled":true,"max_children":2,"max_active":1,"max_depth":3}}"#,
        ))
        .await;
        create(&env, "ses_root", None).await;
        create(&env, "ses_c1", Some("ses_root")).await;
        create(&env, "ses_c2", Some("ses_root")).await;
        let err = env
            .tool
            .execute(
                json!({ "agent": "general", "description": "x", "prompt": "y" }),
                &env.ctx,
            )
            .await
            .unwrap_err();
        assert!(err.message.contains("at most 2 subagents"), "{}", err.message);

        // Archiving one child frees a slot: archived sessions are not counted.
        env.sessions
            .update("ses_c2", None, None, None, Some(true))
            .await
            .unwrap();
        // A live run counts toward max_active; mark ses_c1 active with a parked task.
        let parked = tokio::spawn(async { std::future::pending::<()>().await });
        env.sessions
            .set_active_with_gen("ses_c1", parked.abort_handle(), 1);
        let err = env
            .tool
            .execute(
                json!({ "agent": "general", "description": "x", "prompt": "y" }),
                &env.ctx,
            )
            .await
            .unwrap_err();
        assert!(err.message.contains("at most 1 subagents at once"), "{}", err.message);

        env.sessions.clear_active("ses_c1");
        parked.abort();
        let output = env
            .tool
            .execute(
                json!({ "agent": "general", "description": "x", "prompt": "y" }),
                &env.ctx,
            )
            .await
            .unwrap();
        assert_eq!(output.metadata.as_ref().unwrap()["status"], json!("running"));
    }

    #[tokio::test]
    async fn join_waits_for_the_child_and_returns_its_result() {
        let env = env().await;
        create(&env, "ses_root", None).await;
        // An explicit broken model makes the child fail fast without touching a real provider.
        let mut root = env.sessions.get("ses_root").unwrap();
        root["model"] = json!({ "providerID": "missing", "id": "missing" });
        env.sessions.db.upsert_session(&root).unwrap();
        let output = env
            .tool
            .execute(
                json!({
                    "agent": "general",
                    "description": "Joined task",
                    "prompt": "Do it now",
                    "join": true
                }),
                &env.ctx,
            )
            .await
            .unwrap();
        assert!(output.content.contains("finished"), "{}", output.content);
        let status = output.metadata.as_ref().unwrap()["status"].as_str().unwrap();
        assert_ne!(status, "running");
        // A joined child is quiet: no background-result notice is queued in the parent.
        let parent_messages = env.store.list_messages("ses_root").unwrap();
        assert!(
            !parent_messages.iter().any(|message| message
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| text.contains("<background-result"))),
            "joined job should not report in the background"
        );
    }

    #[tokio::test]
    async fn spawns_child_session_with_prefixed_prompt_and_job() {
        let env = env().await;
        create(&env, "ses_root", None).await;

        let output = env
            .tool
            .execute(
                json!({
                    "agent": "general",
                    "description": "Research task",
                    "prompt": "Look into it"
                }),
                &env.ctx,
            )
            .await
            .unwrap();
        assert_eq!(
            output.metadata.as_ref().unwrap()["status"],
            json!("running")
        );
        let child_id = output.metadata.as_ref().unwrap()["sessionID"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(output.metadata.as_ref().unwrap()["status"], json!("running"));
        assert!(output.content.contains(&child_id));
        assert!(output.content.contains("background"));

        let child = env.sessions.get(&child_id).unwrap();
        assert_eq!(child["parentID"], json!("ses_root"));
        assert_eq!(child["title"], json!("Research task"));
        assert_eq!(child["agent"], json!("general"));

        // New children are admitted without waking: the runner may have failed on missing model
        // config, but the prompt inbox item (if still pending) carries the subagent prefix.
        let inbox = env.store.list_inbox(&child_id).unwrap();
        let messages = env.store.list_messages(&child_id).unwrap();
        let prompt_text = inbox
            .iter()
            .chain(messages.iter())
            .filter_map(|item| {
                item.get("text")
                    .and_then(Value::as_str)
                    .or_else(|| item.pointer("/payload/text").and_then(Value::as_str))
            })
            .find(|text| text.contains("Look into it"))
            .expect("child prompt");
        assert!(prompt_text.starts_with("You are a subagent spawned by another session.\n"));

        let jobs = env.jobs.list_jobs(Default::default());
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0]["childSessionID"], json!(child_id));
        assert_eq!(jobs[0]["agent"], json!("general"));
        assert_eq!(jobs[0]["description"], json!("Research task"));
    }
}
