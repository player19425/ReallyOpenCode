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
use crate::util::{now_ms, random_token};

fn json_response(value: Value) -> Response {
    Json(value).into_response()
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
    let urls = vec![format!("http://{host}:{}", opts.port)];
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
    // Browser navigations ask for HTML: redirect to the web app with the pairing code in the URL fragment
    // without consuming the code or setting any cookie. Rune Web redeems it via GET /auth/connect/:code with
    // Accept: application/json and stores the token explicitly.
    let browser = request
        .headers()
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/html"));
    if browser {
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
            "permissions": default_permissions()
        }),
        json!({
            "id": "plan",
            "name": "plan",
            "request": provider_request_empty(),
            "description": "Read-only agent for analysis and code exploration",
            "mode": "primary",
            "hidden": false,
            "permissions": [
                { "action": "*", "resource": "*", "effect": "allow" },
                { "action": "edit", "resource": "*", "effect": "deny" },
                { "action": "write", "resource": "*", "effect": "deny" },
                { "action": "patch", "resource": "*", "effect": "deny" },
                { "action": "bash", "resource": "*", "effect": "ask" }
            ]
        }),
        json!({
            "id": "general",
            "name": "general",
            "request": provider_request_empty(),
            "description": "General-purpose agent for complex searches and multistep tasks",
            "mode": "subagent",
            "hidden": false,
            "permissions": default_permissions()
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
            if let Some(value) = cfg.get("steps").and_then(Value::as_i64) {
                agent["steps"] = json!(value);
            }
            if let Some(model) = agent_model_value(cfg.get("model")) {
                agent["model"] = model;
            }
            if let Some(value) = cfg.get("permission") {
                if let Some(rules) = permission_value_to_rules(value) {
                    agent["permissions"] = json!(rules);
                }
            }
        } else {
            let mut agent = json!({
                "id": id,
                "name": cfg.get("name").and_then(Value::as_str).unwrap_or(id.as_str()),
                "request": provider_request_empty(),
                "mode": cfg.get("mode").and_then(Value::as_str).unwrap_or("primary"),
                "hidden": cfg.get("hidden").and_then(Value::as_bool).unwrap_or(false),
                "permissions": default_permissions()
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
            if let Some(model) = agent_model_value(cfg.get("model")) {
                agent["model"] = model;
            }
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

pub async fn permission_saved_list() -> ApiResult<Response> {
    Ok(json_response(json!({ "data": [] })))
}

pub async fn permission_saved_update(Path(id): Path<String>) -> ApiResult<Response> {
    Err(ApiError::not_found(
        "PermissionSavedNotFoundError",
        format!("Saved permission not found: {id}"),
    )
    .with("id", id))
}

pub async fn permission_saved_remove() -> ApiResult<Response> {
    Ok(no_content())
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
    let session = state.sessions().get(&session_id)?;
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
) -> ApiResult<Response> {
    let item = state.sessions().compact(&session_id).await?;
    Ok(json_response(json!({ "data": item })))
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
    state.sessions().shell(&session_id, command).await?;
    Ok(no_content())
}

pub async fn session_interrupt(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> ApiResult<Response> {
    let interrupted = state.sessions().stop_tree(&session_id, "user").await?;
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
    Ok(json_response(revert))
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

pub async fn fs_list(
    State(state): State<AppState>,
    Query(params): Query<PathParams>,
    raw: RawQuery,
) -> ApiResult<Response> {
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
    let value: Value = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body).unwrap_or_else(|_| json!({}))
    };
    let overwrite = value.get("overwrite").and_then(Value::as_bool).unwrap_or(false);
    let drop_native = value.get("dropNative").and_then(Value::as_bool).unwrap_or(true);
    let session = state.sessions().get(&session_id)?;
    let messages = state.sessions().raw_messages(&session_id)?;
    let result = crate::convert::convertback(&session, &messages, overwrite).map_err(|err| {
        if let Some(rest) = err.strip_prefix("EXISTS: ") {
            ApiError::conflict(rest.to_string())
        } else {
            ApiError::bad_request(err)
        }
    })?;
    if drop_native && state.db().get_session(&session_id)?.is_some() {
        state.db().delete_session_tree(&session_id)?;
    }
    Ok(json_response(json!({ "data": result })))
}

pub async fn storage_report(State(state): State<AppState>) -> ApiResult<Response> {
    let native_rows = state
        .db()
        .storage_rows()
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let legacy = crate::convert::legacy_storage().unwrap_or_else(|_| json!({"bytes": 0, "sessions": []}));
    let mut map = std::collections::BTreeMap::<String, Value>::new();
    for row in legacy["sessions"].as_array().cloned().unwrap_or_default() {
        if let Some(id) = row.get("id").and_then(Value::as_str) {
            map.insert(id.to_owned(), row);
        }
    }
    for mut row in native_rows {
        let Some(id) = row.get("id").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        let native_bytes = row.get("messageBytes").and_then(Value::as_i64).unwrap_or(0)
            + row.get("eventBytes").and_then(Value::as_i64).unwrap_or(0);
        if let Some(existing) = map.get_mut(&id) {
            existing["source"] = json!("both");
            existing["nativeBytes"] = json!(native_bytes);
        } else {
            row["source"] = json!("native");
            row["nativeBytes"] = json!(native_bytes);
            map.insert(id, row);
        }
    }
    let mut sessions: Vec<Value> = map.into_values().collect();
    sessions.sort_by(|a, b| {
        let updated = |v: &Value| {
            v.get("updated")
                .and_then(|value| value.as_f64().or_else(|| value.as_i64().map(|n| n as f64)))
                .unwrap_or(0.0)
        };
        updated(b).total_cmp(&updated(a))
    });
    let native_db = state
        .options()
        .database
        .as_ref()
        .and_then(|path| std::fs::metadata(path).ok())
        .map(|meta| meta.len())
        .unwrap_or(0);
    Ok(json_response(json!({
        "data": {
            "summary": { "legacyBytes": legacy["bytes"], "nativeBytes": native_db },
            "sessions": sessions
        }
    })))
}

pub async fn storage_delete(
    State(state): State<AppState>,
    body: Bytes,
) -> ApiResult<Response> {
    let value = parse_json(&body).await?;
    let ids: Vec<String> = value
        .get("ids")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    if ids.is_empty() {
        return Err(ApiError::bad_request("Missing ids"));
    }
    let scope = value.get("scope").and_then(Value::as_str).unwrap_or("native");
    let mut native_deleted = 0usize;
    let mut legacy_deleted = 0usize;
    if scope == "native" || scope == "both" {
        for id in &ids {
            if let Some(session) = state.db().get_session(id)? {
                let messages = state.db().list_messages(id)?;
                let _ = crate::convert::backup(
                    &format!("storage-native-{id}-{}.json", now_ms() as i64),
                    &json!({ "session": session, "messages": messages }),
                );
                native_deleted += state.db().delete_session_tree(id)?.len();
            }
        }
    }
    if scope == "legacy" || scope == "both" {
        let result = crate::convert::legacy_delete(&ids).map_err(ApiError::bad_request)?;
        legacy_deleted = result.get("deleted").and_then(Value::as_u64).unwrap_or(0) as usize;
    }
    Ok(json_response(json!({
        "data": { "nativeDeleted": native_deleted, "legacyDeleted": legacy_deleted }
    })))
}
