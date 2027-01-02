//! HTTP handlers for the native server. Serde shapes mirror the TypeScript `@opencode/protocol` API and the
//! generated Rust client types in `packages/cli-rs/crates/api-types`.

use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::process::Stdio;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, RawQuery, Request, State};
use axum::http::{HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::error::{ApiError, ApiResult};
use crate::jobs::JobFilter;
use crate::session::{CreateSessionInput, ListQuery, MessagesQuery, PromptRequest};
use crate::state::AppState;
use crate::store::SessionFilter;
use crate::util::{now_ms, random_token};

fn json_response(value: Value) -> Response {
    Json(crate::util::normalize_json_numbers(value)).into_response()
}

pub async fn agent_message(State(state): State<AppState>, body: Bytes) -> ApiResult<Response> {
    let input: Value = serde_json::from_slice(&body)
        .map_err(|_| ApiError::bad_request("Invalid message"))?;
    state.sync_config();
    state.sessions().mailbox.send_user(&input)
        .map_err(|err| ApiError::bad_request(err.message))?;
    Ok(json_response(json!({"queued": true})))
}

fn no_content() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

fn encode_uri_component(input: &str) -> String {
    const SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'!')
        .remove(b'~')
        .remove(b'*')
        .remove(b'\'')
        .remove(b'(')
        .remove(b')');
    percent_encoding::utf8_percent_encode(input, SET).to_string()
}

fn location(state: &AppState) -> Value {
    json!({ "directory": state.options().directory.to_string_lossy() })
}

/// The `location[directory]` (or `location`) the client asked for, if any.
fn requested_directory(raw: &RawQuery) -> Option<String> {
    let query = raw.0.as_deref()?;
    url::form_urlencoded::parse(query.as_bytes()).find_map(|(key, value)| {
        if key == "location[directory]" || key == "location" {
            let value = value.into_owned();
            (!value.is_empty()).then_some(value)
        } else {
            None
        }
    })
}

/// The response's `location` envelope. The native server serves one directory, but a client reading the
/// catalogs of a session stored elsewhere (for example a legacy session whose directory uses `/` on
/// Windows) publishes them under the directory it asked for: answer with that directory so the
/// client's per-location store finds agents, models and commands for the session.
fn answered_location(state: &AppState, raw: &RawQuery) -> Value {
    match requested_directory(raw) {
        Some(directory) => json!({ "directory": directory }),
        None => location(state),
    }
}

fn canonical_dir(state: &AppState) -> String {
    crate::util::clean_path(
        std::fs::canonicalize(&state.options().directory)
            .unwrap_or_else(|_| state.options().directory.clone()),
    )
    .to_string_lossy()
    .to_string()
}

fn project(state: &AppState) -> Value {
    let directory = canonical_dir(state);
    json!({
        "id": crate::config::ConfigService::project_id(FsPath::new(&directory)),
        "directory": directory,
        "canonical": directory
    })
}

#[allow(dead_code)]
async fn parse_body<T: for<'de> Deserialize<'de> + Default>(body: &Bytes) -> ApiResult<T> {
    if body.is_empty() {
        return Ok(T::default());
    }
    serde_json::from_slice(body)
        .map_err(|e| ApiError::bad_request(format!("Invalid request body: {e}")))
}

async fn parse_json(body: &Bytes) -> ApiResult<Value> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(body)
        .map_err(|e| ApiError::bad_request(format!("Invalid request body: {e}")))
}

// ---------------------------------------------------------------------------------------------------------------
// Server / location

pub async fn server_info(State(state): State<AppState>) -> ApiResult<Response> {
    let opts = state.options();
    let host = if opts.hostname == "0.0.0.0" || opts.hostname == "::" {
        "127.0.0.1"
    } else {
        opts.hostname.as_str()
    };
    let mut urls = vec![format!("http://{host}:{}", opts.port)];
    if let Some(remote) = state.remote_url() {
        urls.push(remote);
    }
    let hostname = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .filter(|h| !h.is_empty());
    let tmp = state
        .db()
        .kv_get("tmp_dir")
        .ok()
        .flatten()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| std::env::temp_dir().to_string_lossy().to_string());
    Ok(json_response(json!({
        "version": opts.version,
        "pid": std::process::id(),
        "hostname": hostname,
        "urls": urls,
        "paths": { "tmp": tmp },
        "capabilities": { "persistentPty": false },
        "runtime": "rust"
    })))
}

pub async fn server_pair(State(state): State<AppState>) -> ApiResult<Response> {
    if let Some(message) = state.config().remote_access_denied() {
        return Err(ApiError::forbidden(message));
    }
    let issued = state.pairing().issue();
    Ok(json_response(json!({
        "code": issued.code,
        "expires_in": issued.expires_in
    })))
}

pub async fn server_connect(
    State(state): State<AppState>,
    Path(code): Path<String>,
    request: Request,
) -> Response {
    if let Some(message) = state.config().remote_access_denied() {
        return crate::api::auth::forbidden_response(message);
    }
    // Never spend a one-time code on HEAD probes, link previews, or browser navigations: only an explicit JSON
    // client (GET with Accept: application/json, or POST) redeems it. Everything else redirects to the web app
    // with the code in the URL fragment without consuming it or setting a cookie.
    if request.method() == axum::http::Method::HEAD {
        let mut response = StatusCode::METHOD_NOT_ALLOWED.into_response();
        response.headers_mut().insert(header::ALLOW, HeaderValue::from_static("GET, POST"));
        return response;
    }
    let accepts_json = request
        .headers()
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("application/json"));
    let explicit = accepts_json || request.method() == axum::http::Method::POST;
    if !explicit {
        let location = format!("/#pair={}", encode_uri_component(&code));
        let mut response = StatusCode::FOUND.into_response();
        if let Ok(value) = HeaderValue::from_str(&location) {
            response.headers_mut().insert(header::LOCATION, value);
        }
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        response.headers_mut().insert(
            HeaderName::from_static("referrer-policy"),
            HeaderValue::from_static("no-referrer"),
        );
        return response;
    }
    let token = if state.pairing().consume(&code) {
        crate::api::auth::issue_session(state.options().password.as_deref())
    } else {
        None
    };
    let Some(token) = token else {
        return crate::api::auth::unauthorized_response(
            &request,
            "Pairing link expired or already used",
        );
    };
    let mut response = json_response(json!({ "token": token }));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    response
}

pub async fn location_get(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    if state.ssh().is_some() {
        let directory = requested_directory(&raw)
            .map(|value| crate::session::normalize_remote_path(&value.replace('\\', "/")))
            .unwrap_or_else(|| remote_root(&state));
        return Ok(json_response(json!({
            "directory": directory,
            "project": {
                "id": crate::config::ConfigService::project_id(FsPath::new(&directory)),
                "directory": directory,
                "canonical": directory
            }
        })));
    }
    let directory = requested_directory(&raw)
        .unwrap_or_else(|| state.options().directory.to_string_lossy().into_owned());
    let canonical = crate::util::clean_path(
        std::fs::canonicalize(&directory).unwrap_or_else(|_| PathBuf::from(&directory)),
    )
    .to_string_lossy()
    .to_string();
    Ok(json_response(json!({
        "directory": directory,
        "project": {
            "id": crate::config::ConfigService::project_id(FsPath::new(&canonical)),
            "directory": canonical,
            "canonical": canonical
        }
    })))
}

pub async fn location_reload(State(state): State<AppState>) -> ApiResult<Response> {
    if let Err(error) = state.config().reload() {
        tracing::warn!(%error, "config reload failed");
    }
    state.refresh_after_config_change();
    Ok(no_content())
}

// ---------------------------------------------------------------------------------------------------------------
// Agents / models / providers

fn provider_request_empty() -> Value {
    json!({ "settings": {}, "headers": {}, "body": {} })
}

fn default_permissions() -> Value {
    json!([
        { "action": "*", "resource": "*", "effect": "allow" },
        { "action": "read", "resource": "*.env", "effect": "ask" },
        { "action": "read", "resource": "*.env.*", "effect": "ask" },
        { "action": "read", "resource": "*.env.example", "effect": "allow" }
    ])
}

fn read_only_permissions() -> Value {
    json!([
        { "action": "*", "resource": "*", "effect": "allow" },
        { "action": "edit", "resource": "*", "effect": "deny" },
        { "action": "write", "resource": "*", "effect": "deny" },
        { "action": "patch", "resource": "*", "effect": "deny" },
        { "action": "bash", "resource": "*", "effect": "ask" },
        { "action": "read", "resource": "*.env", "effect": "ask" },
        { "action": "read", "resource": "*.env.*", "effect": "ask" },
        { "action": "read", "resource": "*.env.example", "effect": "allow" }
    ])
}

/// Chat has no tools at all and no OpenCode base prompt. Deny every tool action as a second line of defense
/// behind the empty tool list.
fn no_tools_permissions() -> Value {
    json!([{ "action": "*", "resource": "*", "effect": "deny" }])
}

/// Default permission rules for a built-in agent id (before config overrides are layered).
pub(crate) fn default_agent_permissions_for(id: &str) -> Value {
    match id {
        "plan" | "explore" => read_only_permissions(),
        crate::agents::CHAT => no_tools_permissions(),
        _ => default_permissions(),
    }
}

fn append_agent_permission_rules(agent: &mut Value, cfg: &Value) {
    let mut extra = Vec::new();
    if let Some(value) = cfg.get("permissions") {
        if let Some(Value::Array(items)) = Some(value.clone()) {
            extra.extend(items);
        }
    }
    if let Some(value) = cfg.get("permission") {
        if let Some(rules) = permission_value_to_rules(value) {
            extra.extend(rules);
        }
    }
    if extra.is_empty() {
        return;
    }
    let mut rules = agent
        .get("permissions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    rules.extend(extra);
    agent["permissions"] = json!(rules);
}

pub(crate) fn builtin_agents(state: &AppState) -> Vec<Value> {
    builtin_agents_for_config(state.config())
}

pub(crate) fn builtin_agents_for_config(config: &crate::config::ConfigService) -> Vec<Value> {
    let empty_model = Value::Null;
    let mut agents: Vec<Value> = vec![
        json!({
            "id": "build",
            "name": "build",
            "request": provider_request_empty(),
            "description": "Default agent for development work",
            "mode": "primary",
            "hidden": false,
            "permissions": default_agent_permissions_for("build")
        }),
        json!({
            "id": "plan",
            "name": "plan",
            "request": provider_request_empty(),
            "description": "Read-only agent for analysis and code exploration",
            "mode": "primary",
            "hidden": false,
            "permissions": default_agent_permissions_for("plan")
        }),
        json!({
            "id": crate::agents::SWARM,
            "name": crate::agents::SWARM,
            "request": provider_request_empty(),
            "description": "Build agent that plans, delegates to subagents and integrates results",
            "system": crate::agents::SWARM_INSTRUCTIONS,
            "mode": "primary",
            "hidden": false,
            "permissions": default_agent_permissions_for(crate::agents::SWARM)
        }),
        json!({
            "id": crate::agents::CHAT,
            "name": crate::agents::CHAT,
            "request": provider_request_empty(),
            "description": "Plain chat without tools or coding instructions",
            "mode": "primary",
            "hidden": false,
            "permissions": default_agent_permissions_for(crate::agents::CHAT)
        }),
        json!({
            "id": "general",
            "name": "general",
            "request": provider_request_empty(),
            "description": "General-purpose agent for complex searches and multistep tasks",
            "mode": "subagent",
            "hidden": false,
            "permissions": default_agent_permissions_for("general")
        }),
        json!({
            "id": "explore",
            "name": "explore",
            "request": provider_request_empty(),
            "description": "Read-only agent for exploring files and answering questions about the codebase",
            "mode": "subagent",
            "hidden": false,
            "permissions": default_agent_permissions_for("explore")
        }),
    ];

    // Config overrides/additions from `agent.*`.
    for (id, cfg) in config.agents_config() {
        let existing = agents
            .iter_mut()
            .find(|a| a.get("id").and_then(Value::as_str) == Some(id.as_str()));
        if let Some(agent) = existing {
            if let Some(value) = cfg.get("description").and_then(Value::as_str) {
                agent["description"] = json!(value);
            }
            if let Some(value) = cfg
                .get("prompt")
                .and_then(Value::as_str)
                .or_else(|| cfg.get("system").and_then(Value::as_str))
            {
                agent["system"] = json!(value);
            }
            if let Some(value) = cfg.get("mode").and_then(Value::as_str) {
                agent["mode"] = json!(value);
            }
            if let Some(value) = cfg.get("hidden").and_then(Value::as_bool) {
                agent["hidden"] = json!(value);
            }
            if let Some(value) = cfg.get("color").and_then(Value::as_str) {
                agent["color"] = json!(value);
            }
            if let Some(value) = cfg
                .get("steps")
                .or_else(|| cfg.get("maxSteps"))
                .and_then(Value::as_i64)
            {
                agent["steps"] = json!(value);
            }
            if let Some(model) = agent_model_value(cfg.get("model")) {
                agent["model"] = model;
            }
            append_agent_permission_rules(agent, &cfg);
        } else {
            let mut agent = json!({
                "id": id,
                "name": cfg.get("name").and_then(Value::as_str).unwrap_or(id.as_str()),
                "request": provider_request_empty(),
                "mode": cfg.get("mode").and_then(Value::as_str).unwrap_or("primary"),
                "hidden": cfg.get("hidden").and_then(Value::as_bool).unwrap_or(false),
                "permissions": default_agent_permissions_for(&id)
            });
            if let Some(value) = cfg.get("description").and_then(Value::as_str) {
                agent["description"] = json!(value);
            }
            if let Some(value) = cfg
                .get("prompt")
                .and_then(Value::as_str)
                .or_else(|| cfg.get("system").and_then(Value::as_str))
            {
                agent["system"] = json!(value);
            }
            if let Some(value) = cfg
                .get("steps")
                .or_else(|| cfg.get("maxSteps"))
                .and_then(Value::as_i64)
            {
                agent["steps"] = json!(value);
            }
            if let Some(model) = agent_model_value(cfg.get("model")) {
                agent["model"] = model;
            }
            append_agent_permission_rules(&mut agent, &cfg);
            agents.push(agent);
        }
    }
    let _ = empty_model;
    agents
}

fn agent_model_value(value: Option<&Value>) -> Option<Value> {
    match value? {
        Value::String(text) => {
            let (base, variant) = match text.split_once('#') {
                Some((base, variant)) if !variant.is_empty() => (base, Some(variant)),
                Some((base, _)) => (base, None),
                None => (text.as_str(), None),
            };
            let (provider_id, model_id) = base.split_once('/')?;
            let mut model = json!({ "providerID": provider_id, "id": model_id });
            if let Some(variant) = variant {
                model["variant"] = json!(variant);
            }
            Some(model)
        }
        Value::Object(map) => {
            let provider_id = map.get("providerID").and_then(Value::as_str)?;
            let model_id = map
                .get("model")
                .or_else(|| map.get("id"))
                .and_then(Value::as_str)?;
            let mut model = json!({ "providerID": provider_id, "id": model_id });
            if let Some(variant) = map.get("variant").and_then(Value::as_str) {
                model["variant"] = json!(variant);
            }
            Some(model)
        }
        _ => None,
    }
}

/// Convert a config `permission` value (string or object) into a ruleset array.
pub(crate) fn permission_value_to_rules(value: &Value) -> Option<Vec<Value>> {
    match value {
        Value::String(effect) => Some(vec![
            json!({ "action": "*", "resource": "*", "effect": effect }),
        ]),
        Value::Object(map) => {
            let mut rules = Vec::new();
            for (action, effect) in map {
                if let Some(effect) = effect.as_str() {
                    rules.push(json!({ "action": action, "resource": "*", "effect": effect }));
                }
            }
            Some(rules)
        }
        _ => None,
    }
}

pub async fn agent_list(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    state.sync_config();
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": builtin_agents(&state) }),
    ))
}

pub async fn agent_get(
    State(state): State<AppState>,
    Path(agent_id): Path<String>,
    raw: RawQuery,
) -> ApiResult<Response> {
    state.sync_config();
    let agents = builtin_agents(&state);
    match agents
        .into_iter()
        .find(|a| a.get("id").and_then(Value::as_str) == Some(agent_id.as_str()))
    {
        Some(agent) => Ok(json_response(
            json!({ "location": answered_location(&state, &raw), "data": agent }),
        )),
        None => Err(ApiError::not_found(
            "AgentNotFoundError",
            format!("Agent not found: {agent_id}"),
        )
        .with("agentID", agent_id)),
    }
}

pub async fn model_list(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    state.sync_config();
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": state.providers().list_models() }),
    ))
}

pub async fn model_default(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    state.sync_config();
    let models = state.providers().list_models();
    let default = state
        .providers()
        .default_model()
        .and_then(|(provider_id, model_id)| {
            models
                .iter()
                .find(|m| {
                    m.get("providerID").and_then(Value::as_str) == Some(provider_id.as_str())
                        && m.get("id").and_then(Value::as_str) == Some(model_id.as_str())
                })
                .cloned()
        });
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": default }),
    ))
}

pub async fn provider_list(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    state.sync_config();
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": state.providers().list_providers() }),
    ))
}

pub async fn provider_get(
    State(state): State<AppState>,
    Path(provider_id): Path<String>,
    raw: RawQuery,
) -> ApiResult<Response> {
    state.sync_config();
    let providers = state.providers().list_providers();
    match providers
        .into_iter()
        .find(|p| p.get("id").and_then(Value::as_str) == Some(provider_id.as_str()))
    {
        Some(provider) => Ok(json_response(
            json!({ "location": answered_location(&state, &raw), "data": provider }),
        )),
        None => Err(ApiError::not_found(
            "ProviderNotFoundError",
            format!("Provider not found: {provider_id}"),
        )
        .with("providerID", provider_id)),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Config / static listings

pub async fn config_get(State(state): State<AppState>) -> ApiResult<Response> {
    state.sync_config();
    Ok(json_response(Value::Array(state.config().entries())))
}

pub async fn config_shells() -> ApiResult<Response> {
    Ok(json_response(json!([])))
}

pub async fn config_update(State(state): State<AppState>, body: Bytes) -> ApiResult<Response> {
    let patch = parse_json(&body).await?;
    match state.config().update_global(&patch) {
        Ok(()) => {
            state.refresh_after_config_change();
            Ok(no_content())
        }
        Err(crate::config::ConfigUpdateError::Invalid(message)) => {
            Err(ApiError::bad_request(message))
        }
        Err(crate::config::ConfigUpdateError::Io(message)) => Err(ApiError::internal(message)),
    }
}

pub async fn command_list(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    let data = state.commands().list();
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": data }),
    ))
}

pub async fn skill_list(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    let data = state.skills().list();
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": data }),
    ))
}

pub async fn skill_file(
    State(state): State<AppState>,
    Path((skill_id, path)): Path<(String, String)>,
) -> ApiResult<Response> {
    let relative = path.trim_start_matches('/');
    if state.skills().get(&skill_id).is_none() {
        return Err(ApiError::not_found(
            "SkillNotFoundError",
            format!("Skill not found: {skill_id}"),
        )
        .with("skillID", skill_id));
    }
    let bytes = state.skills().read_file(&skill_id, relative).map_err(|e| {
        ApiError::not_found(
            "FileNotFoundError",
            format!("Skill file not found: {relative}: {e}"),
        )
    })?;
    let content_type = if relative.ends_with(".md") {
        "text/markdown; charset=utf-8"
    } else {
        "text/plain; charset=utf-8"
    };
    Ok(([(header::CONTENT_TYPE, content_type)], bytes).into_response())
}

pub async fn session_command(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let arguments = value
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let Some(expanded) = state.commands().expand(&name, &arguments) else {
        return Err(ApiError::not_found(
            "CommandNotFoundError",
            format!("Command not found: {name}"),
        )
        .with("name", name));
    };
    let input = PromptRequest {
        id: None,
        text: expanded,
        files: value.get("files").filter(|v| !v.is_null()).cloned(),
        agents: value.get("agents").filter(|v| !v.is_null()).cloned(),
        skills: value.get("skills").filter(|v| !v.is_null()).cloned(),
        metadata: value.get("metadata").filter(|v| !v.is_null()).cloned(),
        delivery: value
            .get("delivery")
            .and_then(Value::as_str)
            .map(str::to_string),
        resume: value.get("resume").and_then(Value::as_bool),
    };
    state.sessions().prompt(&session_id, input).await?;
    Ok(no_content())
}

pub async fn plugin_list(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": [] }),
    ))
}

pub async fn plugin_gui(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": [] }),
    ))
}

pub async fn plugin_check() -> ApiResult<Response> {
    Ok(json_response(
        json!({ "data": { "valid": true, "diagnostics": [] } }),
    ))
}

pub async fn plugin_update() -> ApiResult<Response> {
    Ok(no_content())
}

pub async fn integration_list(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    state.sync_config();
    let data = crate::integrations::list(state.config(), state.credentials());
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": data }),
    ))
}

pub async fn integration_get(
    State(state): State<AppState>,
    Path(integration_id): Path<String>,
    raw: RawQuery,
) -> ApiResult<Response> {
    state.sync_config();
    match crate::integrations::get(state.config(), state.credentials(), &integration_id) {
        Some(integration) => Ok(json_response(
            json!({ "location": answered_location(&state, &raw), "data": integration }),
        )),
        None => Err(ApiError::not_found(
            "IntegrationNotFoundError",
            format!("Integration not found: {integration_id}"),
        )
        .with("integrationID", integration_id)),
    }
}

pub async fn integration_connect_key(
    State(state): State<AppState>,
    Path(integration_id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    state.sync_config();
    if let Some(message) = state.config().integration_connect_denied(&integration_id) {
        return Err(ApiError::bad_request(message).with("kind", "integration_policy"));
    }
    let Some(integration) =
        crate::integrations::get(state.config(), state.credentials(), &integration_id)
    else {
        return Err(ApiError::not_found(
            "IntegrationNotFoundError",
            format!("Integration not found: {integration_id}"),
        )
        .with("integrationID", integration_id));
    };
    if !crate::integrations::has_key_method(&integration) {
        return Err(
            ApiError::bad_request(format!("Key method not found: {integration_id}"))
                .with("kind", "integration_authorization"),
        );
    }
    let payload = parse_json(&body).await?;
    let Some(key) = payload.get("key").and_then(Value::as_str) else {
        return Err(ApiError::bad_request("key is required"));
    };
    let label = match payload.get("label") {
        None | Some(Value::Null) => None,
        Some(Value::String(label)) => Some(label.clone()),
        Some(_) => return Err(ApiError::bad_request("label must be a string")),
    };
    let answer = match payload.get("answer") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) if map.is_empty() => None,
        Some(Value::Object(map)) => Some(Value::Object(map.clone())),
        Some(_) => return Err(ApiError::bad_request("answer must be an object")),
    };
    let mut value = serde_json::Map::new();
    value.insert("type".to_string(), json!("key"));
    value.insert("key".to_string(), json!(key));
    if let Some(answer) = answer {
        value.insert("metadata".to_string(), answer);
    }
    let name = integration
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(&integration_id)
        .to_string();
    let label = match label {
        Some(label) => label,
        None => {
            let existing = state
                .credentials()
                .all()
                .unwrap_or_default()
                .into_iter()
                .filter(|credential| credential.integration_id == integration_id)
                .map(|credential| credential.label)
                .collect::<Vec<_>>();
            crate::integrations::unique_credential_label(&name, existing)
        }
    };
    let created = state
        .credentials()
        .create(crate::credential::CreateCredentialInput {
            id: None,
            integration_id,
            label: Some(label),
            value: Value::Object(value),
            activate: None,
        })
        .map_err(credential_error)?;
    tracing::debug!(credential = %created.id, "integration key connected");
    state.emit_credential_catalogs();
    Ok(no_content())
}

pub async fn credential_list(State(state): State<AppState>) -> ApiResult<Response> {
    let entries = state.credentials().entries()?;
    Ok(json_response(json!({ "data": entries })))
}

pub async fn credential_create(State(state): State<AppState>, body: Bytes) -> ApiResult<Response> {
    let payload = parse_json(&body).await?;
    let Some(integration_id) = payload.get("integrationID").and_then(Value::as_str) else {
        return Err(ApiError::bad_request("integrationID is required"));
    };
    if let Some(message) = state.config().integration_connect_denied(integration_id) {
        return Err(ApiError::bad_request(message).with("kind", "integration_policy"));
    }
    let id = match payload.get("id") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) => Some(id.clone()),
        Some(_) => return Err(ApiError::bad_request("id must be a string")),
    };
    let label = match payload.get("label") {
        None | Some(Value::Null) => None,
        Some(Value::String(label)) => Some(label.clone()),
        Some(_) => return Err(ApiError::bad_request("label must be a string")),
    };
    let activate = match payload.get("activate") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(active)) => Some(*active),
        Some(_) => return Err(ApiError::bad_request("activate must be a boolean")),
    };
    let Some(value) = payload.get("value") else {
        return Err(ApiError::bad_request("value is required"));
    };
    let created = state
        .credentials()
        .create(crate::credential::CreateCredentialInput {
            id,
            integration_id: integration_id.to_string(),
            label,
            value: value.clone(),
            activate,
        })
        .map_err(credential_error)?;
    state.emit_credential_catalogs();
    Ok(json_response(json!({ "data": created.entry_json() })))
}

pub async fn credential_update(
    State(state): State<AppState>,
    Path(credential_id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let payload = parse_json(&body).await?;
    let Some(label) = payload.get("label").and_then(Value::as_str) else {
        return Err(ApiError::bad_request("label is required"));
    };
    if state.credentials().update_label(&credential_id, label)? {
        state.emit_credential_catalogs();
    }
    Ok(no_content())
}

pub async fn credential_activate(
    State(state): State<AppState>,
    Path(credential_id): Path<String>,
) -> ApiResult<Response> {
    if state.credentials().activate(&credential_id)? {
        state.emit_credential_catalogs();
    }
    Ok(no_content())
}

pub async fn credential_remove(
    State(state): State<AppState>,
    Path(credential_id): Path<String>,
) -> ApiResult<Response> {
    if state.credentials().remove(&credential_id)? {
        state.emit_credential_catalogs();
    }
    Ok(no_content())
}

fn credential_error(error: crate::credential::CredentialError) -> ApiError {
    match error {
        crate::credential::CredentialError::Invalid(message) => ApiError::bad_request(message),
        crate::credential::CredentialError::Conflict(id) => {
            ApiError::conflict(format!("Credential already exists: {id}")).with("resource", id)
        }
        crate::credential::CredentialError::Store(error) => ApiError::from(error),
    }
}

pub async fn mcp_list(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    let data = state.mcp().statuses();
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": data }),
    ))
}

pub async fn mcp_resources(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": { "resources": [], "templates": [] } }),
    ))
}

pub async fn form_list(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": [] }),
    ))
}

pub async fn project_list() -> ApiResult<Response> {
    Ok(json_response(json!([])))
}

pub async fn project_update(Path(project_id): Path<String>) -> ApiResult<Response> {
    Err(ApiError::not_found(
        "ProjectNotFoundError",
        format!("Project not found: {project_id}"),
    )
    .with("projectID", project_id))
}

pub async fn reference_list(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": [] }),
    ))
}

pub async fn flag_list(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": {} }),
    ))
}

pub async fn usage_get(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": {} }),
    ))
}

// ---------------------------------------------------------------------------------------------------------------
// Permissions (location-level)

pub async fn permission_requests(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": state.permissions().pending(None) }),
    ))
}

#[derive(Debug, Default, Deserialize)]
pub struct PermissionSavedParams {
    #[serde(rename = "projectID", alias = "project_id")]
    pub project_id: Option<String>,
}

pub async fn permission_saved_list(
    State(state): State<AppState>,
    Query(params): Query<PermissionSavedParams>,
) -> ApiResult<Response> {
    let data = state
        .permissions()
        .saved_list(params.project_id.as_deref());
    Ok(json_response(json!({ "data": data })))
}

pub async fn permission_saved_update(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await.unwrap_or_else(|_| json!({}));
    let action = value.get("action").and_then(Value::as_str);
    let resource = value.get("resource").and_then(Value::as_str);
    match state.permissions().saved_update(&id, action, resource) {
        Ok(Some(updated)) => Ok(json_response(json!({ "data": updated }))),
        Ok(None) => Err(ApiError::not_found(
            "PermissionSavedNotFoundError",
            format!("Saved permission not found: {id}"),
        )
        .with("id", id)),
        Err(error) => Err(ApiError::bad_request(error.to_string())),
    }
}

pub async fn permission_saved_remove(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    match state.permissions().saved_remove(&id) {
        Ok(true) => Ok(no_content()),
        Ok(false) => Err(ApiError::not_found(
            "PermissionSavedNotFoundError",
            format!("Saved permission not found: {id}"),
        )
        .with("id", id)),
        Err(error) => Err(ApiError::bad_request(error.to_string())),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Sessions

#[derive(Debug, Default, Deserialize)]
pub struct SessionListParams {
    pub limit: Option<usize>,
    pub order: Option<String>,
    pub search: Option<String>,
    pub parent_id: Option<String>,
    #[serde(alias = "parentID")]
    pub parent_id_camel: Option<String>,
    pub archived: Option<String>,
    pub directory: Option<String>,
    pub project: Option<String>,
    pub subpath: Option<String>,
}

pub async fn session_list(
    State(state): State<AppState>,
    Query(params): Query<SessionListParams>,
) -> ApiResult<Response> {
    let parent_raw = params.parent_id.or(params.parent_id_camel);
    let parent_id = match parent_raw.as_deref() {
        None => None,
        Some("null") => Some(None),
        Some(value) => Some(Some(value.to_string())),
    };
    let archived = match params.archived.as_deref() {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    };
    let query = ListQuery {
        limit: params.limit,
        order: params.order,
        search: params.search,
        parent_id,
        archived,
        directory: params.directory,
        project: params.project,
        subpath: params.subpath,
    };
    let result = state.sessions().list(query)?;
    Ok(json_response(result))
}

pub async fn session_active(State(state): State<AppState>) -> ApiResult<Response> {
    Ok(json_response(state.sessions().active()))
}

pub async fn session_create(State(state): State<AppState>, body: Bytes) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    let input = CreateSessionInput {
        id: value.get("id").and_then(Value::as_str).map(str::to_string),
        parent_id: value
            .get("parentID")
            .or_else(|| value.get("parent_id"))
            .and_then(Value::as_str)
            .map(str::to_string),
        title: value
            .get("title")
            .and_then(Value::as_str)
            .map(str::to_string),
        agent: value
            .get("agent")
            .and_then(Value::as_str)
            .map(str::to_string),
        model: value.get("model").filter(|m| !m.is_null()).cloned(),
        directory: value
            .get("location")
            .and_then(|l| l.get("directory"))
            .and_then(Value::as_str)
            .map(str::to_string),
        metadata: value.get("metadata").filter(|m| !m.is_null()).cloned(),
        permissions: value.get("permissions").filter(|m| !m.is_null()).cloned(),
    };
    let session = state.sessions().create(input).await?;
    Ok(json_response(json!({ "data": session })))
}

pub async fn session_get(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Response> {
    let mut session = state.sessions().get(&session_id)?;
    state.sessions().adapt_session_location(&mut session);
    Ok(json_response(json!({ "data": session })))
}

pub async fn session_remove(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Response> {
    state.sessions().interrupt(&session_id).await.ok();
    state.sessions().remove(&session_id)?;
    Ok(no_content())
}

pub async fn session_update(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    state
        .sessions()
        .update(
            &session_id,
            value
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string),
            value.get("metadata").filter(|m| !m.is_null()).cloned(),
            value.get("permissions").filter(|m| !m.is_null()).cloned(),
            value.get("archived").and_then(Value::as_bool),
        )
        .await?;
    Ok(no_content())
}

pub async fn session_fork(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    let before = value.get("before").and_then(Value::as_str);
    let session = state.sessions().fork(&session_id, before).await?;
    Ok(json_response(json!({ "data": session })))
}

pub async fn session_switch_agent(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    let agent = value
        .get("agent")
        .and_then(Value::as_str)
        .unwrap_or("build");
    state.sessions().switch_agent(&session_id, agent).await?;
    Ok(no_content())
}

pub async fn session_switch_model(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    let model = value.get("model").cloned().unwrap_or(Value::Null);
    if model.is_null() {
        return Err(ApiError::bad_request("Missing model"));
    }
    state.sessions().switch_model(&session_id, model).await?;
    Ok(no_content())
}

pub async fn session_environment(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    let Some(raw) = value.get("variables").and_then(Value::as_object) else {
        return Err(ApiError::bad_request("Missing variables"));
    };
    let mut variables = std::collections::HashMap::with_capacity(raw.len());
    for (name, value) in raw {
        let Some(value) = value.as_str() else {
            return Err(ApiError::bad_request(format!(
                "Environment variable `{name}` must be a string"
            )));
        };
        variables.insert(name.clone(), value.to_string());
    }
    state.sessions().set_environment(&session_id, variables)?;
    Ok(no_content())
}

pub async fn session_prompt(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    let input = PromptRequest {
        id: value.get("id").and_then(Value::as_str).map(str::to_string),
        text: value
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        files: value.get("files").filter(|v| !v.is_null()).cloned(),
        agents: value.get("agents").filter(|v| !v.is_null()).cloned(),
        skills: value.get("skills").filter(|v| !v.is_null()).cloned(),
        metadata: value.get("metadata").filter(|v| !v.is_null()).cloned(),
        delivery: value
            .get("delivery")
            .and_then(Value::as_str)
            .map(str::to_string),
        resume: value.get("resume").and_then(Value::as_bool),
    };
    let item = state.sessions().prompt(&session_id, input).await?;
    Ok(json_response(json!({ "data": item })))
}

pub async fn session_synthetic(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    let text = value
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let description = value
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_string);
    let metadata = value.get("metadata").filter(|v| !v.is_null()).cloned();
    let delivery = value
        .get("delivery")
        .and_then(Value::as_str)
        .map(str::to_string);
    let resume = value.get("resume").and_then(Value::as_bool);
    let item = state
        .sessions()
        .synthetic(&session_id, text, description, metadata, delivery, resume)
        .await?;
    Ok(json_response(json!({ "data": item })))
}

pub async fn session_compact(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let value: Value = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body).unwrap_or_else(|_| json!({}))
    };
    let trim = value
        .get("trim")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let item = state.sessions().compact_with(&session_id, trim).await?;
    Ok(json_response(json!({ "data": item })))
}

/// Removes every message older than the newest completed compaction summary, keeping the summary and everything
/// after it. Native-only state; OpenCode's database is never written.
pub async fn session_trim(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Response> {
    let result = state.sessions().trim_history(&session_id).await?;
    Ok(json_response(json!({ "data": result })))
}

/// Stops the whole native server (active runs, subagents, MCP/LSP children) and exits the process.
pub async fn server_stop(State(state): State<AppState>) -> ApiResult<Response> {
    state.request_shutdown();
    Ok(json_response(json!({ "data": { "stopping": true } })))
}

pub async fn session_shell(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    let command = value
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let message_id = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .map(str::to_string);
    state
        .sessions()
        .shell_with_id(&session_id, command, message_id)
        .await?;
    Ok(no_content())
}

#[derive(Debug, Default, Deserialize)]
pub struct SessionInterruptParams {
    pub resume: Option<String>,
}

pub async fn session_interrupt(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(params): Query<SessionInterruptParams>,
) -> ApiResult<Response> {
    let resume = params
        .resume
        .as_deref()
        .map(|value| matches!(value.trim(), "true" | "1" | "TRUE" | "True"));
    let interrupted = state
        .sessions()
        .interrupt_session(&session_id, resume)
        .await?;
    Ok(json_response(json!({ "interrupted": interrupted })))
}

pub async fn session_background(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Response> {
    state.sessions().get(&session_id)?;
    Ok(no_content())
}

pub async fn session_wait(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Response> {
    state.sessions().get(&session_id)?;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if !state.sessions().is_active(&session_id)
            && state.db().get_claim(&session_id).ok().flatten().is_none()
        {
            return Ok(no_content());
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(no_content());
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct JobListParams {
    #[serde(rename = "sessionID", alias = "session_id")]
    pub session_id: Option<String>,
    pub kind: Option<String>,
    pub status: Option<String>,
    pub descendants: Option<String>,
}

fn query_bool(value: Option<&str>) -> bool {
    matches!(
        value.map(str::trim),
        Some("true") | Some("1") | Some("TRUE") | Some("True")
    )
}

pub async fn job_list(
    State(state): State<AppState>,
    Query(params): Query<JobListParams>,
) -> ApiResult<Response> {
    let filter = JobFilter {
        session_id: params.session_id.filter(|value| !value.is_empty()),
        kind: params.kind.filter(|value| !value.is_empty()),
        status: params.status.filter(|value| !value.is_empty()),
        descendants: query_bool(params.descendants.as_deref()),
    };
    let jobs = state.jobs().list_jobs(filter);
    Ok(json_response(json!({ "data": jobs })))
}

#[derive(Debug, Default, Deserialize)]
pub struct JobCancelParams {
    pub quiet: Option<String>,
}

pub async fn job_cancel(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(params): Query<JobCancelParams>,
) -> ApiResult<Response> {
    let quiet = query_bool(params.quiet.as_deref());
    state
        .jobs()
        .cancel_job(state.sessions(), &id, quiet)
        .await?;
    Ok(no_content())
}

#[derive(Debug, Default, Deserialize)]
pub struct MessagesParams {
    pub limit: Option<usize>,
    pub order: Option<String>,
    #[serde(rename = "type")]
    pub type_filter: Option<String>,
    pub cursor: Option<String>,
}

pub async fn session_messages(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(params): Query<MessagesParams>,
) -> ApiResult<Response> {
    let query = MessagesQuery {
        limit: params.limit,
        order: params.order,
        type_filter: params.type_filter,
        cursor: params.cursor,
    };
    let result = state.sessions().messages(&session_id, query)?;
    Ok(json_response(result))
}

pub async fn session_message(
    State(state): State<AppState>,
    Path((session_id, message_id)): Path<(String, String)>,
) -> ApiResult<Response> {
    let message = state.sessions().message(&session_id, &message_id)?;
    Ok(json_response(json!({ "data": message })))
}

pub async fn session_context(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Response> {
    let result = state
        .sessions()
        .messages(&session_id, MessagesQuery::default())?;
    let data = result.get("data").cloned().unwrap_or_else(|| json!([]));
    Ok(json_response(json!({ "data": data })))
}

pub async fn session_diff(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Response> {
    state.sessions().get(&session_id)?;
    Ok(json_response(json!({ "data": [] })))
}

pub async fn session_inbox(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Response> {
    let inbox = state.sessions().inbox(&session_id)?;
    Ok(json_response(inbox))
}

pub async fn session_inbox_cancel(
    State(state): State<AppState>,
    Path((session_id, inbox_id)): Path<(String, String)>,
) -> ApiResult<Response> {
    state.sessions().cancel_inbox(&session_id, &inbox_id)?;
    Ok(no_content())
}

pub async fn session_inbox_update(
    State(state): State<AppState>,
    Path((session_id, inbox_id)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<Response> {
    let value: Value = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body).unwrap_or_else(|_| json!({}))
    };
    let delivery = value
        .get("delivery")
        .and_then(Value::as_str)
        .unwrap_or("steer");
    state.sessions().inbox_update(&session_id, &inbox_id, delivery)?;
    Ok(no_content())
}

pub async fn session_message_insert(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    let after = params
        .get("after")
        .map(String::as_str)
        .or_else(|| value.get("after").and_then(Value::as_str))
        .map(str::to_owned);
    let message = state
        .sessions()
        .fake_insert_message(&session_id, value, after.as_deref())?;
    Ok(json_response(json!({ "data": message })))
}

pub async fn session_message_update(
    State(state): State<AppState>,
    Path((session_id, message_id)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    let message = state
        .sessions()
        .fake_update_message(&session_id, &message_id, value)?;
    Ok(json_response(json!({ "data": message })))
}

pub async fn session_message_delete(
    State(state): State<AppState>,
    Path((session_id, message_id)): Path<(String, String)>,
) -> ApiResult<Response> {
    state
        .sessions()
        .fake_delete_message(&session_id, &message_id)?;
    Ok(no_content())
}

pub async fn session_continue(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    let message_id = value
        .get("messageID")
        .and_then(Value::as_str)
        .or_else(|| value.get("messageId").and_then(Value::as_str))
        .ok_or_else(|| ApiError::bad_request("messageID is required"))?;
    let reply = state.sessions().continue_assistant(&session_id, message_id)?;
    Ok(json_response(reply))
}

pub async fn session_live_edit(
    State(state): State<AppState>,
    Path((session_id, message_id)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    Ok(json_response(state.sessions().live_edit_message(&session_id, &message_id, &value)?))
}

pub async fn session_pause(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Response> {
    Ok(json_response(state.sessions().pause_session(&session_id)?))
}

pub async fn session_resume(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Response> {
    Ok(json_response(state.sessions().resume_session(&session_id)?))
}

pub async fn reallycode_model_menu_get(State(state): State<AppState>) -> ApiResult<Response> {
    Ok(json_response(json!({ "data": state.sessions().model_menu() })))
}

pub async fn reallycode_model_menu_put(State(state): State<AppState>, body: Bytes) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    let menu = value.get("model_menu").unwrap_or(&value);
    let updated = state.sessions().set_model_menu(menu)?;
    Ok(json_response(json!({ "data": updated })))
}

pub async fn reallycode_mega_swarm_get(State(state): State<AppState>) -> ApiResult<Response> {
    Ok(json_response(json!({ "data": state.sessions().mega_swarm() })))
}

pub async fn reallycode_mega_swarm_put(State(state): State<AppState>, body: Bytes) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    let settings = value.get("mega_swarm").unwrap_or(&value);
    let updated = state.sessions().set_mega_swarm(settings)?;
    Ok(json_response(json!({ "data": updated })))
}

pub async fn team_chat_list(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Response> {
    Ok(json_response(state.sessions().team_chats(&session_id)?))
}

/// Runtime capabilities of the ReallyCode native server, so clients can hide unsupported features
/// instead of failing when they talk to an original OpenCode server.
pub async fn reallycode_info() -> Response {
    json_response(json!({
        "data": {
            "name": "ReallyCode",
            "runtime": "rust",
            "version": option_env!("OPENCODE_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
            "capabilities": {
                "fakeContext": true,
                "prefill": true,
                "teamChat": true,
                "teamChatSse": true,
                "liveEdit": false,
                "modelMenu": true,
                "compression": true
            }
        }
    }))
}

pub async fn team_chat_create(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    Ok(json_response(state.sessions().team_chat_create(&session_id, &value)?))
}

pub async fn team_chat_update(
    State(state): State<AppState>,
    Path((session_id, chat_id)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    Ok(json_response(state.sessions().team_chat_update(&session_id, &chat_id, &value)?))
}

pub async fn team_chat_messages(
    State(state): State<AppState>,
    Path((session_id, chat_id)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
) -> ApiResult<Response> {
    let limit = params
        .get("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(100);
    Ok(json_response(state.sessions().team_chat_messages(&session_id, &chat_id, limit)?))
}

pub async fn team_chat_send(
    State(state): State<AppState>,
    Path((session_id, chat_id)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    Ok(json_response(state.sessions().team_chat_send(&session_id, &chat_id, &value)?))
}

pub async fn session_fake_undo(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Response> {
    state.sessions().fake_undo(&session_id)?;
    Ok(no_content())
}

pub async fn session_fake_reset(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Response> {
    state.sessions().fake_reset(&session_id)?;
    Ok(no_content())
}

pub async fn session_view(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let value: Value = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body).unwrap_or_else(|_| json!({}))
    };
    let idle = value.get("idle").and_then(Value::as_f64);
    state.sessions().view(&session_id, idle)?;
    Ok(no_content())
}

pub async fn session_revert_stage(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    let message_id = value
        .get("messageID")
        .or_else(|| value.get("messageId"))
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request("Missing messageID"))?
        .to_string();
    let files = value.get("files").and_then(Value::as_bool);
    let revert = state.sessions().revert_stage(&session_id, &message_id, files)?;
    Ok(json_response(json!({"data": revert})))
}

pub async fn session_revert_clear(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Response> {
    state.sessions().revert_clear(&session_id)?;
    Ok(no_content())
}

pub async fn session_revert_commit(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Response> {
    state.sessions().revert_commit(&session_id)?;
    Ok(no_content())
}

pub async fn session_no_content(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Response> {
    state.sessions().get(&session_id)?;
    Ok(no_content())
}

// Session permission routes

pub async fn session_permission_list(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Response> {
    state.sessions().get(&session_id)?;
    Ok(json_response(
        state.sessions().permissions_pending(&session_id),
    ))
}

pub async fn session_permission_get(
    State(state): State<AppState>,
    Path((session_id, request_id)): Path<(String, String)>,
) -> ApiResult<Response> {
    state.sessions().get(&session_id)?;
    let pending = state.permissions().pending(Some(&session_id));
    match pending
        .into_iter()
        .find(|p| p.get("id").and_then(Value::as_str) == Some(request_id.as_str()))
    {
        Some(request) => Ok(json_response(json!({ "data": request }))),
        None => Err(ApiError::not_found(
            "PermissionNotFoundError",
            format!("Permission request not found: {request_id}"),
        )
        .with("requestID", request_id)),
    }
}

pub async fn session_permission_reply(
    State(state): State<AppState>,
    Path((session_id, request_id)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    let decision = value
        .get("decision")
        .or_else(|| value.get("reply"))
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request("Missing decision"))?
        .to_string();
    if !matches!(decision.as_str(), "once" | "always" | "reject") {
        return Err(ApiError::bad_request(format!(
            "Invalid permission decision: {decision}"
        )));
    }
    let remember = decision == "always";
    state
        .sessions()
        .reply_permission(&session_id, &request_id, &decision, remember)
        .await?;
    Ok(no_content())
}

pub async fn session_permission_create(
    State(_state): State<AppState>,
    Path(_session_id): Path<String>,
) -> ApiResult<Response> {
    Err(ApiError::bad_request(
        "Creating permission requests directly is not supported by the native server yet",
    ))
}

// Forms under a session (empty)

pub async fn session_form_list(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Response> {
    state.sessions().get(&session_id)?;
    Ok(json_response(json!({ "data": [] })))
}

pub async fn session_form_not_found(
    Path((_session_id, form_id)): Path<(String, String)>,
) -> ApiResult<Response> {
    Err(
        ApiError::not_found("FormNotFoundError", format!("Form not found: {form_id}"))
            .with("id", form_id),
    )
}

pub async fn session_form_reply(
    State(state): State<AppState>,
    Path((session_id, form_id)): Path<(String, String)>,
) -> ApiResult<Response> {
    state.sessions().get(&session_id)?;
    Err(
        ApiError::not_found("FormNotFoundError", format!("Form not found: {form_id}"))
            .with("id", form_id),
    )
}

pub async fn session_form_cancel(
    State(state): State<AppState>,
    Path((session_id, form_id)): Path<(String, String)>,
) -> ApiResult<Response> {
    state.sessions().get(&session_id)?;
    Err(
        ApiError::not_found("FormNotFoundError", format!("Form not found: {form_id}"))
            .with("id", form_id),
    )
}

/// GET `/api/experimental/media/:hash` — the native server does not keep a media blob store yet; report the
/// declared `FileNotFoundError` so clients drop missing attachments gently instead of showing a generic 404.
pub async fn experimental_media_get(
    Path(hash): Path<String>,
) -> ApiResult<Response> {
    Err(
        ApiError::not_found("FileNotFoundError", format!("Media not found: {hash}"))
            .with("path", hash),
    )
}

// ---------------------------------------------------------------------------------------------------------------
// Filesystem

#[derive(Debug, Default, Deserialize)]
pub struct PathParams {
    pub path: Option<String>,
    pub query: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub limit: Option<usize>,
}

fn relative_to(root: &FsPath, path: &FsPath) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn remote_relative(root: &str, path: &str) -> String {
    let root = root.trim_end_matches('/');
    let path = path.trim_end_matches('/');
    if let Some(rest) = path.strip_prefix(root) {
        rest.trim_start_matches('/').to_owned()
    } else {
        path.trim_start_matches('/').to_owned()
    }
}

fn remote_root(state: &AppState) -> String {
    match state.ssh() {
        Some(ssh) => crate::session::normalize_remote_path(
            &ssh.config().root.replace('\\', "/"),
        ),
        None => crate::session::normalize_remote_path(
            &state.options().directory.to_string_lossy().replace('\\', "/"),
        ),
    }
}

fn remote_join(root: &str, path: &str) -> String {
    let raw = path.replace('\\', "/");
    if raw.starts_with('/') {
        crate::session::normalize_remote_path(&raw)
    } else {
        crate::session::normalize_remote_path(&format!(
            "{}/{}",
            root.trim_end_matches('/'),
            raw.trim_start_matches('/')
        ))
    }
}

pub async fn fs_list(
    State(state): State<AppState>,
    Query(params): Query<PathParams>,
    raw: RawQuery,
) -> ApiResult<Response> {
    if let Some(ssh) = state.ssh().cloned() {
        let root = remote_root(&state);
        let target = match params.path.as_deref().filter(|path| !path.is_empty()) {
            Some(path) => remote_join(&root, path),
            None => root.clone(),
        };
        let target_for_call = target.clone();
        let entries = tokio::task::spawn_blocking(move || ssh.list_entries(&target_for_call))
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?
            .map_err(|error| {
                ApiError::not_found(
                    "FileNotFoundError",
                    format!("Path not found: {target}: {error}"),
                )
            })?;
        let mut data: Vec<Value> = entries
            .into_iter()
            .map(|(name, kind)| {
                let path = remote_relative(&root, &format!("{target}/{name}"));
                json!({ "path": path, "type": kind })
            })
            .collect();
        data.sort_by(|left, right| left["path"].as_str().cmp(&right["path"].as_str()));
        return Ok(json_response(
            json!({ "location": answered_location(&state, &raw), "data": data }),
        ));
    }
    let root = state.options().directory.clone();
    let target = match params.path.as_deref() {
        Some(p) if !p.is_empty() => {
            let candidate = PathBuf::from(p);
            if candidate.is_absolute() {
                candidate
            } else {
                root.join(candidate)
            }
        }
        _ => root.clone(),
    };
    let target = std::fs::canonicalize(&target).unwrap_or(target);
    let read_dir = std::fs::read_dir(&target).map_err(|e| {
        ApiError::not_found(
            "FileNotFoundError",
            format!("Path not found: {}: {e}", target.display()),
        )
    })?;
    let base = std::fs::canonicalize(&root).unwrap_or(root);
    let mut entries: Vec<(String, &'static str)> = Vec::new();
    for entry in read_dir.flatten() {
        let path = entry.path();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        entries.push((
            relative_to(&base, &path),
            if is_dir { "directory" } else { "file" },
        ));
        if entries.len() >= 2000 {
            break;
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let data: Vec<Value> = entries
        .into_iter()
        .map(|(path, kind)| json!({ "path": path, "type": kind }))
        .collect();
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": data }),
    ))
}

pub async fn fs_find(
    State(state): State<AppState>,
    Query(params): Query<PathParams>,
    raw: RawQuery,
) -> ApiResult<Response> {
    if let Some(ssh) = state.ssh().cloned() {
        let root = remote_root(&state);
        let query = params.query.unwrap_or_default().to_lowercase();
        let kind = params.kind.clone();
        let limit = params.limit.unwrap_or(50).clamp(1, 500);
        let entries = tokio::task::spawn_blocking(move || {
            ssh.find_entries(&root, &query, kind.as_deref(), limit)
        })
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
        .map_err(ApiError::internal)?;
        let data: Vec<Value> = entries
            .into_iter()
            .map(|(path, kind)| json!({ "path": path, "type": kind }))
            .collect();
        return Ok(json_response(
            json!({ "location": answered_location(&state, &raw), "data": data }),
        ));
    }
    let root = state.options().directory.clone();
    let query = params.query.unwrap_or_default().to_lowercase();
    let kind = params.kind.clone();
    let limit = params.limit.unwrap_or(50).clamp(1, 500);
    let base = std::fs::canonicalize(&root).unwrap_or(root);
    let base_for_walk = base.clone();
    let results = tokio::task::spawn_blocking(move || {
        let mut matches: Vec<(u8, String, &'static str)> = Vec::new();
        let walker = ignore::WalkBuilder::new(&base_for_walk)
            .hidden(false)
            .filter_entry(|entry| {
                entry.file_name() != ".git" && entry.file_name() != "node_modules"
            })
            .build();
        for entry in walker.flatten() {
            let Some(ft) = entry.file_type() else {
                continue;
            };
            let is_dir = ft.is_dir();
            let entry_kind = if is_dir { "directory" } else { "file" };
            if let Some(wanted) = kind.as_deref() {
                if wanted != entry_kind {
                    continue;
                }
            }
            let rel = relative_to(&base_for_walk, entry.path());
            if rel.is_empty() {
                continue;
            }
            let lower = rel.to_lowercase();
            if query.is_empty() || lower.contains(&query) {
                let score = if lower == query {
                    0
                } else if lower.starts_with(&query) {
                    1
                } else if lower
                    .rsplit('/')
                    .next()
                    .map(|n| n.starts_with(&query))
                    .unwrap_or(false)
                {
                    2
                } else {
                    3
                };
                matches.push((score, rel, entry_kind));
            }
        }
        matches.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        matches.truncate(limit);
        matches
    })
    .await
    .map_err(|e| ApiError::internal(format!("find task failed: {e}")))?;
    let data: Vec<Value> = results
        .into_iter()
        .map(|(_, path, kind)| json!({ "path": path, "type": kind }))
        .collect();
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": data }),
    ))
}

fn guess_content_type(path: &FsPath) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "js" | "mjs" | "cjs" => "text/javascript",
        "ts" | "tsx" => "text/plain; charset=utf-8",
        "css" => "text/css",
        "html" | "htm" => "text/html; charset=utf-8",
        "md" | "txt" | "rs" | "toml" | "yaml" | "yml" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

pub async fn fs_read(
    State(state): State<AppState>,
    Path(path): Path<String>,
) -> ApiResult<Response> {
    if let Some(ssh) = state.ssh().cloned() {
        let root = remote_root(&state);
        let rel = path.trim_start_matches('/');
        let decoded = percent_encoding::percent_decode_str(rel)
            .decode_utf8_lossy()
            .to_string();
        let candidate = remote_join(&root, &decoded);
        if !candidate.starts_with(&root) {
            return Err(ApiError::forbidden("Path is outside the workspace"));
        }
        let candidate_for_call = candidate.clone();
        let root_for_call = root.clone();
        let bytes = tokio::task::spawn_blocking(move || {
            ssh.read_file_bytes(&candidate_for_call, &root_for_call)
        })
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
        .map_err(|error| ApiError::not_found("FileNotFoundError", error))?;
        let content_type = guess_content_type(std::path::Path::new(&candidate));
        return Ok(([(header::CONTENT_TYPE, content_type)], bytes).into_response());
    }
    let root = std::fs::canonicalize(&state.options().directory)
        .unwrap_or_else(|_| state.options().directory.clone());
    let rel = path.trim_start_matches('/');
    let decoded = percent_encoding::percent_decode_str(rel)
        .decode_utf8_lossy()
        .to_string();
    let candidate = root.join(&decoded);
    let canonical = std::fs::canonicalize(&candidate).map_err(|e| {
        ApiError::not_found(
            "FileNotFoundError",
            format!("File not found: {decoded}: {e}"),
        )
    })?;
    if !canonical.starts_with(&root) {
        return Err(ApiError::forbidden("Path is outside the workspace"));
    }
    let bytes = std::fs::read(&canonical)
        .map_err(|e| ApiError::not_found("FileNotFoundError", e.to_string()))?;
    let content_type = guess_content_type(&canonical);
    let headers = [(header::CONTENT_TYPE, content_type)];
    Ok((headers, bytes).into_response())
}

pub async fn fs_write(
    State(state): State<AppState>,
    Query(params): Query<PathParams>,
    raw: RawQuery,
    body: Bytes,
) -> ApiResult<Response> {
    let requested = params.path.unwrap_or_default();
    if requested.is_empty() {
        return Err(ApiError::bad_request("Missing path query parameter"));
    }
    if let Some(ssh) = state.ssh().cloned() {
        let root = remote_root(&state);
        let candidate = remote_join(&root, &requested);
        let root_for_call = root.clone();
        let written = tokio::task::spawn_blocking(move || {
            ssh.write_file_bytes(&candidate, &root_for_call, &body)
        })
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
        .map_err(|error| ApiError::internal(format!("failed to write file: {error}")))?;
        return Ok(json_response(json!({
            "location": answered_location(&state, &raw),
            "data": { "path": written },
        })));
    }
    let root = state.options().directory.clone();
    let candidate = {
        let p = PathBuf::from(&requested);
        if p.is_absolute() { p } else { root.join(p) }
    };
    if let Some(parent) = candidate.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| ApiError::internal(format!("failed to create parent directory: {e}")))?;
    }
    std::fs::write(&candidate, &body)
        .map_err(|e| ApiError::internal(format!("failed to write file: {e}")))?;
    let absolute = std::fs::canonicalize(&candidate).unwrap_or(candidate);
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": { "path": absolute.to_string_lossy() } }),
    ))
}

// ---------------------------------------------------------------------------------------------------------------
// VCS / worktrees / shells

#[allow(dead_code)]
async fn git_output(dir: &FsPath, args: &[&str]) -> Option<String> {
    let mut command = tokio::process::Command::new("git");
    crate::util::hide_console(&mut command);
    let output = command
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub async fn vcs_get(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    let dir = state.options().directory.clone();
    let current = tokio::task::spawn_blocking(move || {
        let mut command = std::process::Command::new("git");
        crate::util::hide_console_std(&mut command);
        command
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .current_dir(&dir)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    })
    .await
    .ok()
    .flatten();
    let default = tokio::task::spawn_blocking({
        let dir = state.options().directory.clone();
        move || {
            let mut command = std::process::Command::new("git");
            crate::util::hide_console_std(&mut command);
            command
                .args(["symbolic-ref", "--short", "refs/remotes/origin/HEAD"])
                .current_dir(&dir)
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .trim()
                        .trim_start_matches("origin/")
                        .to_string()
                })
        }
    })
    .await
    .ok()
    .flatten();
    let mut branch = serde_json::Map::new();
    if let Some(current) = current {
        branch.insert("current".into(), json!(current));
    }
    if let Some(default) = default {
        branch.insert("default".into(), json!(default));
    }
    let mut info = serde_json::Map::new();
    info.insert("branch".into(), Value::Object(branch));
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": Value::Object(info) }),
    ))
}

pub async fn vcs_base(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": Value::Null }),
    ))
}

pub async fn vcs_status(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    let dir = state.options().directory.clone();
    let status = tokio::task::spawn_blocking(move || {
        let mut command = std::process::Command::new("git");
        crate::util::hide_console_std(&mut command);
        command
            .args(["status", "--porcelain"])
            .current_dir(&dir)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default();
    let data: Vec<Value> = status
        .lines()
        .filter(|line| line.len() >= 4)
        .map(|line| {
            let code = &line[..2];
            let file = line[3..].to_string();
            let kind = if code.contains('?') || code.contains('A') {
                "added"
            } else if code.contains('D') {
                "deleted"
            } else {
                "modified"
            };
            json!({ "file": file, "additions": 0, "deletions": 0, "status": kind })
        })
        .collect();
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": data }),
    ))
}

pub async fn vcs_branch(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    let dir = state.options().directory.clone();
    let branches = tokio::task::spawn_blocking(move || {
        let mut command = std::process::Command::new("git");
        crate::util::hide_console_std(&mut command);
        command
            .args(["branch", "--format=%(refname:short)"])
            .current_dir(&dir)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default();
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": branches }),
    ))
}

pub async fn vcs_diff(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": [] }),
    ))
}

pub async fn vcs_init(State(state): State<AppState>) -> ApiResult<Response> {
    let dir = state.options().directory.clone();
    let mut command = tokio::process::Command::new("git");
    crate::util::hide_console(&mut command);
    let output = command
        .args(["init"])
        .current_dir(&dir)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| ApiError::internal(format!("failed to run git init: {e}")))?;
    if !output.status.success() {
        return Err(ApiError::bad_request("git init failed"));
    }
    Ok(no_content())
}

pub async fn worktree_list(State(state): State<AppState>) -> ApiResult<Response> {
    let dir = state.options().directory.to_string_lossy().to_string();
    Ok(json_response(json!([{ "directory": dir }])))
}

pub async fn worktree_create() -> ApiResult<Response> {
    Err(ApiError::bad_request(
        "Worktree creation is not supported by the native server yet",
    ))
}

pub async fn worktree_remove() -> ApiResult<Response> {
    Ok(no_content())
}

pub async fn worktree_refresh() -> ApiResult<Response> {
    Ok(no_content())
}

pub async fn shell_list(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": [] }),
    ))
}

pub async fn shell_get(Path(id): Path<String>) -> ApiResult<Response> {
    Err(ApiError::not_found("ShellNotFoundError", format!("Shell not found: {id}")).with("id", id))
}

pub async fn shell_create() -> ApiResult<Response> {
    Err(ApiError::bad_request(
        "Server-managed shells are not supported by the native server yet",
    ))
}

pub async fn shell_remove() -> ApiResult<Response> {
    Ok(no_content())
}

// ---------------------------------------------------------------------------------------------------------------
// Experimental / misc

pub async fn experimental_generate_text(
    State(state): State<AppState>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    let prompt = value
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let (provider_id, model_id) = if let Some(model) = value.get("model").filter(|m| !m.is_null()) {
        (
            model
                .get("providerID")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            model
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        )
    } else {
        state.providers().default_model().unwrap_or_default()
    };
    let model = state
        .providers()
        .resolve_model(&provider_id, &model_id)
        .map_err(ApiError::bad_request)?;
    let request = opencode_ai::Request::prompt(model, prompt);
    let response = state
        .providers()
        .client()
        .text(request)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(json_response(json!({ "text": response })))
}

pub async fn experimental_client_mcp() -> ApiResult<Response> {
    Ok(json_response(json!({ "data": [] })))
}

pub async fn experimental_client_mcp_token() -> ApiResult<Response> {
    Ok(json_response(
        json!({ "data": { "token": random_token(32) } }),
    ))
}

pub async fn debug_location(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": {} }),
    ))
}

pub async fn websearch_provider(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": [] }),
    ))
}

pub async fn experimental_flag(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": {} }),
    ))
}

pub async fn usage_limits(State(state): State<AppState>, raw: RawQuery) -> ApiResult<Response> {
    Ok(json_response(
        json!({ "location": answered_location(&state, &raw), "data": {} }),
    ))
}

// PC worker bridge

pub async fn worker_poll(State(state): State<AppState>, body: Bytes) -> ApiResult<Response> {
    if body.is_empty() {
        return Err(ApiError::bad_request("Missing worker poll body"));
    }
    let request: crate::worker::PollRequest = serde_json::from_slice(&body)
        .map_err(|error| ApiError::bad_request(format!("Invalid request body: {error}")))?;
    let call = state.workers().poll(request).await?;
    Ok(json_response(json!({ "call": call })))
}

pub async fn worker_result(State(state): State<AppState>, body: Bytes) -> ApiResult<Response> {
    if body.is_empty() {
        return Err(ApiError::bad_request("Missing worker result body"));
    }
    let request: crate::worker::ResultRequest = serde_json::from_slice(&body)
        .map_err(|error| ApiError::bad_request(format!("Invalid request body: {error}")))?;
    state.workers().complete(request)?;
    Ok(json_response(json!({ "ok": true })))
}

pub async fn worker_list(State(state): State<AppState>) -> ApiResult<Response> {
    Ok(json_response(json!({ "data": state.workers().list() })))
}

pub async fn worker_remove(
    State(state): State<AppState>,
    Path(worker_id): Path<String>,
) -> ApiResult<Response> {
    if state.workers().remove(&worker_id) {
        Ok(json_response(json!({ "ok": true })))
    } else {
        Err(ApiError::not_found(
            "WorkerNotFoundError",
            format!("No worker {worker_id}"),
        ))
    }
}

pub async fn not_found() -> ApiError {
    ApiError::not_found("NotFoundError", "Not found")
}

#[allow(dead_code)]
fn _now() -> f64 {
    now_ms()
}

#[allow(dead_code)]
fn _map() -> HashMap<String, String> {
    HashMap::new()
}

// ---- convertback & storage -------------------------------------------------

pub async fn session_convertback(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    if value["format"] != "transfer" || state.options().ephemeral {
        return Err(ApiError::bad_request("Choose OpenCode JSON export in a persistent session"));
    }
    tokio::task::spawn_blocking(move || {
        let transfer = state.db().transfer_snapshot(&session_id)?;
        let name = format!("{}.json", crate::util::new_id("export"));
        let path = crate::convert::backup(&name, &transfer).map_err(ApiError::bad_request)?;
        Ok(json_response(json!({"data":{"path":path,"messages":transfer["messages"].as_array().unwrap().len()}})))
    }).await.map_err(|e| ApiError::bad_request(e.to_string()))?
}

pub async fn session_replace_from_legacy(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Response> {
    tokio::task::spawn_blocking(move || {
        let result = state.sessions().replace_from_legacy(&session_id)?;
        Ok(json_response(json!({ "data": result })))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
}

pub async fn storage_report(State(state): State<AppState>, Query(query): Query<HashMap<String,String>>) -> ApiResult<Response> {
    tokio::task::spawn_blocking(move || storage_snapshot(&state, query.get("source").is_some_and(|s| s == "native")))
        .await.map_err(|e| ApiError::bad_request(e.to_string()))?
}

pub async fn storage_legacy_footprint(Path(session_id): Path<String>) -> ApiResult<Response> {
    tokio::task::spawn_blocking(move || {
        crate::convert::legacy_session_footprint(&session_id)
            .map(|data| json_response(json!({ "data": data })))
            .map_err(ApiError::bad_request)
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
}

fn storage_snapshot(state: &AppState, native_only: bool) -> ApiResult<Response> {
    let native_rows = state
        .db()
        .storage_rows()
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let native_sessions = native_rows.len();
    let native_archived = native_rows
        .iter()
        .filter(|row| row["archived"].as_bool().unwrap_or(false))
        .count();
    let native_messages: i64 = native_rows
        .iter()
        .filter_map(|row| row["messages"].as_i64())
        .sum();
    let native_data_bytes: i64 = native_rows
        .iter()
        .map(|row| {
            ["messageBytes", "partBytes", "inboxBytes", "eventBytes"]
                .iter()
                .filter_map(|key| row[*key].as_i64())
                .sum::<i64>()
        })
        .sum();
    let mut sessions = native_rows;
    let legacy_allowed = !(native_only || state.options().ephemeral || state.options().database.is_some()
        || std::env::var_os("OPENCODE_NATIVE_DB").is_some());
    let mut legacy = if legacy_allowed {
        crate::convert::legacy_storage().unwrap_or_else(|error| json!({"error":error}))
    } else {
        json!({})
    };
    let legacy_sessions = legacy["sessions"].as_array().map_or(0, Vec::len);
    let legacy_messages: i64 = legacy["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["messages"].as_i64())
        .sum();
    if let Some(rows) = legacy["sessions"].as_array_mut() { sessions.append(rows); }
    sessions.sort_by(|a, b| {
        let updated = |v: &Value| {
            v.get("updated")
                .and_then(|value| value.as_f64().or_else(|| value.as_i64().map(|n| n as f64)))
                .unwrap_or(0.0)
        };
        updated(b).total_cmp(&updated(a))
    });
    let path = state.options().database.clone().unwrap_or_else(crate::state::default_db_path);
    let native_db: u64 = if state.options().ephemeral { 0 } else {
        ["", "-wal", "-shm"].iter().map(|suffix| {
            let mut p = path.clone().into_os_string();
            p.push(suffix);
            std::fs::metadata(p).map_or(0, |m| m.len())
        }).sum()
    };
    let legacy_path = crate::convert::legacy_path().to_string_lossy().into_owned();
    Ok(json_response(json!({
        "data": {
            "summary": {
                "nativeBytes": native_db,
                "nativePath": path.to_string_lossy(),
                "nativeSessions": native_sessions,
                "nativeArchived": native_archived,
                "nativeMessages": native_messages,
                "nativeDataBytes": native_data_bytes,
                "legacyBytes": legacy["bytes"],
                "legacyError": legacy["error"],
                "legacyPath": legacy_path,
                "legacySessions": legacy_sessions,
                "legacyMessages": legacy_messages,
                "legacyAllowed": legacy_allowed
            },
            "sessions": sessions
        }
    })))
}

/// Stop every running subagent, either below one chat (`sessionID`) or in every chat (`all: true`). Top-level chats
/// are never stopped; nested subagent sessions are stopped deepest first and their running jobs are cancelled.
pub async fn kill_all_subagents(
    State(state): State<AppState>,
    body: Bytes,
) -> ApiResult<Response> {
    let value: Value = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body).unwrap_or_else(|_| json!({}))
    };
    let all = value.get("all").and_then(Value::as_bool).unwrap_or(false);
    let root = value
        .get("sessionID")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    if !all && root.is_none() {
        return Err(ApiError::bad_request(
            "Choose one session or set all to true",
        ));
    }
    if let Some(id) = root.as_deref() {
        state.sessions().get(id)?;
    }
    let sessions = state
        .db()
        .list_sessions(SessionFilter {
            limit: None,
            ..Default::default()
        })
        .map_err(|error| ApiError::internal(error.to_string()))?;
    let mut parent_of: HashMap<String, Option<String>> = HashMap::new();
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    for session in &sessions {
        let Some(id) = session.get("id").and_then(Value::as_str) else {
            continue;
        };
        let parent = session
            .get("parentID")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if let Some(parent_id) = &parent {
            children.entry(parent_id.clone()).or_default().push(id.to_owned());
        }
        parent_of.insert(id.to_owned(), parent);
    }
    let scope: std::collections::HashSet<String> = if all {
        parent_of
            .iter()
            .filter(|(_, parent)| parent.is_some())
            .map(|(id, _)| id.clone())
            .collect()
    } else {
        let mut seen = std::collections::HashSet::new();
        let mut stack: Vec<String> = children
            .get(root.as_deref().unwrap_or_default())
            .cloned()
            .unwrap_or_default();
        while let Some(id) = stack.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            if let Some(next) = children.get(&id) {
                stack.extend(next.iter().cloned());
            }
        }
        seen
    };
    let running_jobs = state.jobs().list_jobs(JobFilter {
        status: Some("running".to_string()),
        ..Default::default()
    });
    let mut job_targets: Vec<(String, String, usize)> = Vec::new();
    for job in &running_jobs {
        let Some(notification) = job
            .get("notificationID")
            .and_then(Value::as_str)
            .or_else(|| job.get("id").and_then(Value::as_str))
        else {
            continue;
        };
        let kind = job.get("kind").and_then(Value::as_str).unwrap_or("");
        let child = job
            .get("childSessionID")
            .and_then(Value::as_str)
            .or_else(|| job.get("id").and_then(Value::as_str));
        let owner = job.get("sessionID").and_then(Value::as_str).unwrap_or("");
        if kind != "subagent" && child.is_none() {
            continue;
        }
        let Some(child) = child else { continue };
        let in_scope = if all {
            child != root.as_deref().unwrap_or("") || root_of(&parent_of, child).is_some()
        } else {
            scope.contains(child)
        };
        if !in_scope {
            let _ = owner;
            continue;
        }
        job_targets.push((notification.to_string(), child.to_string(), 0));
    }
    let active = state.sessions().active_ids();
    let mut targets: Vec<String> = scope
        .iter()
        .filter(|id| active.iter().any(|active| active == *id))
        .cloned()
        .collect();
    for (_, child, _) in &job_targets {
        if !targets.contains(child) {
            targets.push(child.clone());
        }
    }
    if all {
        // Active child sessions whose parent row is missing are still subagents when a running job names them.
        targets.retain(|id| {
            parent_of.get(id).is_some_and(|parent| parent.is_some())
                || job_targets.iter().any(|(_, child, _)| child == id)
        });
    }
    // Deepest descendants first so a parent subagent does not stop before its nested children.
    let depth = |id: &str| {
        let mut depth = 0usize;
        let mut current = id.to_owned();
        let mut guard = 0usize;
        while let Some(Some(parent)) = parent_of.get(&current) {
            depth += 1;
            current = parent.clone();
            guard += 1;
            if guard > 64 {
                break;
            }
        }
        depth
    };
    targets.sort_by(|a, b| depth(b).cmp(&depth(a)).then_with(|| a.cmp(b)));
    let mut stopped: Vec<String> = Vec::new();
    let mut cancelled_jobs = 0usize;
    for (notification, child, _) in &job_targets {
        let is_target = targets.contains(child);
        if !is_target {
            continue;
        }
        match state
            .jobs()
            .cancel_job(state.sessions(), notification, false)
            .await
        {
            Ok(_) => {
                cancelled_jobs += 1;
                if !stopped.contains(child) {
                    stopped.push(child.clone());
                }
            }
            Err(error) => {
                tracing::warn!(job = %notification, error = %error.message, "failed to cancel subagent job");
            }
        }
    }
    for id in &targets {
        if state.sessions().is_active(id) {
            let was_stopped = stopped.contains(id);
            match state.sessions().stop_session(id, "user").await {
                Ok(true) => {
                    if !was_stopped {
                        stopped.push(id.clone());
                    }
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(session = %id, error = %error.message, "failed to stop subagent session");
                }
            }
        }
    }
    let stopped_count = stopped.len();
    Ok(json_response(json!({
        "data": {
            "stopped": stopped_count,
            "cancelledJobs": cancelled_jobs,
            "sessions": stopped,
            "all": all,
            "sessionID": root,
        }
    })))
}

fn root_of(parent_of: &HashMap<String, Option<String>>, id: &str) -> Option<String> {
    let mut current = id.to_owned();
    let mut guard = 0usize;
    loop {
        match parent_of.get(&current) {
            Some(Some(parent)) => {
                current = parent.clone();
                guard += 1;
                if guard > 64 {
                    return None;
                }
            }
            Some(None) => return Some(current),
            None => return None,
        }
    }
}

/// Compress old native chats: remove messages older than each chat's newest completed compaction summary.
/// Nothing is deleted from chats without a completed compaction, and summaries plus later messages stay.
pub async fn storage_compress(
    State(state): State<AppState>,
    body: Bytes,
) -> ApiResult<Response> {
    let value: Value = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body).unwrap_or_else(|_| json!({}))
    };
    let days = value
        .get("days")
        .and_then(Value::as_u64)
        .unwrap_or(30)
        .clamp(1, 3650);
    let result = tokio::task::spawn_blocking(move || state.sessions().compress_old(days))
        .await
        .map_err(|error| ApiError::internal(error.to_string()))??;
    Ok(json_response(json!({ "data": result })))
}

pub async fn storage_delete(
    State(state): State<AppState>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    let restore = match value["action"].as_str() {
        Some("archive") => false, Some("restore") => true,
        _ => return Err(ApiError::bad_request("Choose archive or restore")),
    };
    let selected: Vec<(String,f64)> = serde_json::from_value(value["selected"].clone())
        .map_err(|_| ApiError::bad_request("Expected native session IDs and revisions"))?;
    if selected.is_empty() || selected.iter().any(|(id,_)| state.sessions().is_active(id)) {
        return Err(ApiError::conflict("Select inactive sessions only"));
    }
    tokio::task::spawn_blocking(move || {
        state.db().archive_selection(&selected, restore).map_err(|e| ApiError::conflict(e.to_string()))?;
        Ok(json_response(json!({"data":{"count":selected.len()}})))
    }).await.map_err(|e| ApiError::bad_request(e.to_string()))?
}
