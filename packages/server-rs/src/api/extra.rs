//! Additional session endpoints for the native Rust server.
//!
//! Handlers (all return `ApiResult<axum::response::Response>`):
//!
//! * `session_log(State<AppState>, Path<String>, Query<SessionLogParams>)` — `GET /api/experimental/session/{sessionID}/log`
//! * `session_export(State<AppState>, Path<String>, Query<SessionExportParams>)` — `GET /api/experimental/session/{sessionID}/export`
//! * `session_import(State<AppState>, Bytes)` — `POST /api/experimental/session/import`
//! * `session_stats(State<AppState>, Query<SessionStatsParams>)` — `GET /api/experimental/session/stats`
//!
//! Query parameter structs `SessionLogParams`, `SessionExportParams` and `SessionStatsParams` are public so
//! `api/mod.rs` can wire the routes with `axum::routing::{get, post}`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::error::{ApiError, ApiResult};
use crate::session::CreateSessionInput;
use crate::state::AppState;
use crate::store::SessionFilter;
use crate::util::now_ms;

fn json_response(value: Value) -> Response {
    Json(crate::util::normalize_json_numbers(value)).into_response()
}

fn parse_body_value(body: &Bytes) -> ApiResult<Value> {
    if body.is_empty() {
        return Err(ApiError::bad_request("Invalid request body: empty body"));
    }
    serde_json::from_slice(body)
        .map_err(|error| ApiError::bad_request(format!("Invalid request body: {error}")))
}

fn parse_bool_query(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Migration status (the native server has no v1 data to migrate; the TUI only checks this before proceeding)

/// GET `/api/experimental/migration/v1` — reports migration as completed so clients don't show a failure for the
/// native server's own database.
pub async fn migration_v1_status() -> ApiResult<Response> {
    Ok(json_response(json!({ "status": "completed" })))
}

// ---------------------------------------------------------------------------------------------------------------
// Image generation

/// POST `/api/experimental/generate/image` — stateless image generation with the configured image model.
pub async fn generate_image(State(state): State<AppState>, body: Bytes) -> ApiResult<Response> {
    use base64::Engine as _;

    let value = parse_body_value(&body)?;
    let prompt = value
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::bad_request("prompt must not be empty"))?
        .to_string();
    let (provider_id, model_id) = match value.get("model") {
        Some(Value::String(reference)) => {
            let (provider, model, _) = crate::tools::image::parse_model_input(reference)
                .map_err(|error| ApiError::bad_request(error.message))?;
            (provider, model)
        }
        Some(Value::Object(model)) => {
            let provider = model
                .get("providerID")
                .or_else(|| model.get("providerId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| ApiError::bad_request("model.providerID is required"))?;
            let id = model
                .get("id")
                .or_else(|| model.get("modelID"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| ApiError::bad_request("model.id is required"))?;
            (provider.to_string(), id.to_string())
        }
        Some(_) => {
            return Err(ApiError::bad_request(
                "model must be {providerID, id} or providerID/modelID",
            ));
        }
        None => state
            .providers()
            .default_image_model(None)
            .ok_or_else(|| ApiError::bad_request("No image model is configured"))?,
    };
    let model = state
        .providers()
        .resolve_image_model(&provider_id, &model_id)
        .map_err(|error| {
            ApiError::not_found("ModelNotFoundError", error).with("providerID", provider_id.clone()).with("modelID", model_id.clone())
        })?;
    let mut images = Vec::new();
    if let Some(items) = value.get("images").and_then(Value::as_array) {
        for item in items {
            if let Some(url) = item.get("url").and_then(Value::as_str) {
                images.push(opencode_ai::MediaAsset::from_url(url));
                continue;
            }
            let data = item
                .get("data")
                .and_then(Value::as_str)
                .ok_or_else(|| ApiError::bad_request("images[].data is required"))?;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(data.trim())
                .map_err(|error| ApiError::bad_request(format!("Invalid images[].data: {error}")))?;
            let mime = item
                .get("mime")
                .and_then(Value::as_str)
                .unwrap_or("image/png")
                .to_string();
            images.push(opencode_ai::MediaAsset::from_bytes(bytes, mime));
        }
    }
    let n = value.get("n").and_then(Value::as_u64).map(|value| value as u32);
    let aspect = value
        .get("aspect")
        .and_then(Value::as_str)
        .map(str::to_string);
    let resolution = value
        .get("resolution")
        .and_then(Value::as_str)
        .map(str::to_string);
    let response = crate::tools::image::generate_request(
        state.providers(),
        model,
        prompt,
        images,
        n,
        aspect,
        resolution,
    )
    .await
    .map_err(|error| {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "ProviderRequestError",
            error,
        )
    })?;
    let client = state.providers().client();
    let mut outputs = Vec::with_capacity(response.images.len());
    for asset in response.images {
        let bytes = asset.bytes(client).await.map_err(|error| {
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "ProviderRequestError",
                format!("Unable to read generated image: {error}"),
            )
        })?;
        let mime = crate::tools::image::detect_image_mime(&bytes)
            .unwrap_or_else(|| asset.media_type.clone());
        outputs.push(json!({
            "type": "image",
            "data": base64::engine::general_purpose::STANDARD.encode(&bytes),
            "mime": mime,
        }));
    }
    let mut result = json!({ "images": outputs });
    if let Some(usage) = response.usage {
        let mut tokens = Map::new();
        if let Some(input) = usage.input_tokens {
            tokens.insert("input".into(), json!(input));
        }
        if let Some(output) = usage.output_tokens {
            tokens.insert("output".into(), json!(output));
        }
        if !tokens.is_empty() {
            result["tokens"] = Value::Object(tokens);
        }
    }
    if let Some(warnings) = response.warnings {
        result["warnings"] = json!(warnings);
    }
    Ok(json_response(json!({ "data": result })))
}

// ---------------------------------------------------------------------------------------------------------------
// Session log (SSE)

#[derive(Debug, Default, Deserialize)]
pub struct SessionLogParams {
    /// Only return stored events with `seq > after` (defaults to 0).
    pub after: Option<String>,
    /// `"true"` keeps the stream open after the stored replay.
    pub follow: Option<String>,
}

/// GET `/api/experimental/session/{sessionID}/log`
///
/// Always answers with an SSE stream (`HttpApiSchema.StreamSse`). Emits the stored durable events after
/// `after`, one `log.synced` marker at the captured replay watermark, and then (when `follow=true`) live
/// durable events for this session.
pub async fn session_log(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(params): Query<SessionLogParams>,
) -> ApiResult<Response> {
    state.sessions().get(&session_id)?;

    let after = match params.after.as_deref() {
        None => 0_i64,
        Some(raw) => raw
            .parse::<i64>()
            .map_err(|_| ApiError::bad_request(format!("Invalid after cursor: {raw}")))?,
    };
    let follow = match params.follow.as_deref() {
        None => false,
        Some(raw) => parse_bool_query(raw)
            .ok_or_else(|| ApiError::bad_request(format!("Invalid follow value: {raw}")))?,
    };

    // Subscribe before reading the replay so events committed while we read are either in the stored
    // replay or observed on the live receiver (the cursor skips any overlap).
    let receiver = if follow {
        Some(state.events().subscribe())
    } else {
        None
    };
    let stored = state.db().list_events(&session_id, after)?;
    let watermark = Some(state.db().last_event_seq(&session_id)?).filter(|seq| *seq > 0);

    let marker = match watermark {
        Some(seq) => json!({
            "type": "log.synced",
            "aggregateID": session_id,
            "seq": seq
        }),
        None => json!({
            "type": "log.synced",
            "aggregateID": session_id
        }),
    };
    let marker_text = marker.to_string();
    let stream_session_id = session_id.clone();
    let db = state.db().clone();

    let stream = async_stream::stream! {
        for (_, event) in stored {
            yield Ok::<SseEvent, Infallible>(SseEvent::default().data(event.to_string()));
        }
        yield Ok::<SseEvent, Infallible>(SseEvent::default().data(marker_text));
        if let Some(mut receiver) = receiver {
            let mut cursor = watermark.unwrap_or(0).max(after);
            loop {
                match receiver.recv().await {
                    Ok(payload) => {
                        let Ok(event) = serde_json::from_str::<Value>(&payload) else {
                            continue;
                        };
                        let Some(seq) = live_session_event_seq(&event, &stream_session_id) else {
                            continue;
                        };
                        if seq <= cursor {
                            continue;
                        }
                        cursor = seq;
                        yield Ok::<SseEvent, Infallible>(SseEvent::default().data(payload));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let Ok(missed) = db.list_events(&stream_session_id, cursor) else {
                            break;
                        };
                        for (seq, event) in missed {
                            if seq <= cursor {
                                continue;
                            }
                            cursor = seq;
                            yield Ok::<SseEvent, Infallible>(SseEvent::default().data(event.to_string()));
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    };

    let keep_alive = KeepAlive::new()
        .interval(Duration::from_secs(15))
        .text("keepalive");
    Ok(Sse::new(stream).keep_alive(keep_alive).into_response())
}

/// Extract the durable sequence of a live session event belonging to `session_id`.
fn live_session_event_seq(event: &Value, session_id: &str) -> Option<i64> {
    let event_type = event.get("type").and_then(Value::as_str)?;
    if !event_type.starts_with("session.") {
        return None;
    }
    let durable = event.get("durable")?;
    let aggregate = durable.get("aggregateID").and_then(Value::as_str)?;
    if aggregate != session_id {
        return None;
    }
    durable.get("seq").and_then(Value::as_i64)
}

// ---------------------------------------------------------------------------------------------------------------
// Session export

#[derive(Debug, Default, Deserialize)]
pub struct SessionExportParams {
    /// Set to `true` to redact titles, message text, file data, paths and metadata.
    pub sanitize: Option<String>,
}

/// GET `/api/experimental/session/{sessionID}/export`
pub async fn session_export(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(params): Query<SessionExportParams>,
) -> ApiResult<Response> {
    let sanitize = match params.sanitize.as_deref() {
        None => false,
        Some(raw) => parse_bool_query(raw)
            .ok_or_else(|| ApiError::bad_request(format!("Invalid sanitize value: {raw}")))?,
    };

    let session = state.sessions().get(&session_id)?;
    let messages: Vec<Value> = state
        .db()
        .list_messages(&session_id)?
        .into_iter()
        .filter(|message| is_settled(message))
        .collect();
    let data = json!({
        "info": public_session_info(&session),
        "messages": messages
    });
    let data = if sanitize {
        sanitize_transfer(&data)
    } else {
        data
    };
    Ok(json_response(json!({ "data": data })))
}

fn public_session_info(session: &Value) -> Value {
    let mut info = session.clone();
    let directory = session
        .pointer("/location/directory")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Some(object) = info.as_object_mut() {
        object.insert("location".into(), json!({ "directory": directory }));
    }
    info
}

pub(crate) fn is_settled(message: &Value) -> bool {
    match message.get("type").and_then(Value::as_str) {
        Some("assistant") => message
            .pointer("/time/completed")
            .is_some_and(|value| !value.is_null()),
        Some("shell") | Some("compaction") => {
            message.get("status").and_then(Value::as_str) != Some("running")
        }
        _ => true,
    }
}

fn redact_text(kind: &str, id: &str, value: &str) -> String {
    if value.trim().is_empty() {
        value.to_string()
    } else {
        format!("[redacted:{kind}:{id}]")
    }
}

fn redact_field(object: &mut Map<String, Value>, key: &str, kind: &str, id: &str) {
    if let Some(value) = object.get(key).and_then(Value::as_str) {
        let redacted = redact_text(kind, id, value);
        object.insert(key.to_string(), json!(redacted));
    }
}

/// Replace a metadata-like object field with a redaction marker when non-empty, matching the TS sanitizer.
fn redact_object_field(object: &mut Map<String, Value>, key: &str, kind: &str, id: &str) {
    let Some(value) = object.get(key) else {
        return;
    };
    let replacement = match value {
        Value::Object(map) if !map.is_empty() => {
            json!({ "redacted": format!("{kind}:{id}") })
        }
        other => other.clone(),
    };
    object.insert(key.to_string(), replacement);
}

fn sanitize_transfer(data: &Value) -> Value {
    let info = data
        .get("info")
        .map(sanitize_transfer_info)
        .unwrap_or(Value::Null);
    let messages: Vec<Value> = data
        .get("messages")
        .and_then(Value::as_array)
        .map(|messages| messages.iter().map(sanitize_transfer_message).collect())
        .unwrap_or_default();
    json!({ "info": info, "messages": messages })
}

fn sanitize_transfer_info(info: &Value) -> Value {
    let mut out = info.clone();
    let Some(object) = out.as_object_mut() else {
        return out;
    };
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    redact_field(object, "title", "session-title", &id);
    redact_object_field(object, "metadata", "session-metadata", &id);

    let directory = object
        .get("location")
        .and_then(|location| location.get("directory"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let redacted_directory = format!("/{}", redact_text("session-directory", &id, &directory));
    if let Some(location) = object.get_mut("location").and_then(Value::as_object_mut) {
        location.insert("directory".into(), json!(redacted_directory));
    } else {
        object.insert(
            "location".into(),
            json!({ "directory": redacted_directory }),
        );
    }

    if let Some(revert) = object.get_mut("revert").and_then(Value::as_object_mut) {
        if let Some(files) = revert.get_mut("files").and_then(Value::as_array_mut) {
            for (index, file) in files.iter_mut().enumerate() {
                let Some(file_object) = file.as_object_mut() else {
                    continue;
                };
                let file_id = index.to_string();
                redact_field(file_object, "file", "revert-file", &file_id);
                redact_field(file_object, "patch", "revert-patch", &file_id);
            }
        }
    }
    out
}

fn sanitize_transfer_message(message: &Value) -> Value {
    let mut out = message.clone();
    let Some(object) = out.as_object_mut() else {
        return out;
    };
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    redact_object_field(object, "metadata", "message-metadata", &id);
    let message_type = object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    match message_type.as_str() {
        "user" => sanitize_user_message(object, &id),
        "synthetic" => {
            redact_field(object, "text", "synthetic", &id);
            redact_field(object, "description", "synthetic-description", &id);
        }
        "system" => redact_field(object, "text", "system", &id),
        "skill" => redact_field(object, "text", "skill", &id),
        "shell" => {
            redact_field(object, "command", "shell-command", &id);
            if let Some(output) = object.get_mut("output").and_then(Value::as_object_mut) {
                redact_field(output, "output", "shell-output", &id);
            }
        }
        "assistant" => sanitize_assistant_message(object, &id),
        "compaction" => {
            if object.get("status").and_then(Value::as_str) != Some("failed") {
                redact_field(object, "summary", "compaction-summary", &id);
                if object.get("status").and_then(Value::as_str) == Some("completed") {
                    redact_object_field(object, "native", "compaction-native", &id);
                }
            }
        }
        _ => {}
    }
    out
}

fn sanitize_user_message(object: &mut Map<String, Value>, id: &str) {
    redact_field(object, "text", "text", id);
    if let Some(files) = object.get_mut("files").and_then(Value::as_array_mut) {
        for (index, file) in files.iter_mut().enumerate() {
            let Some(file_object) = file.as_object_mut() else {
                continue;
            };
            let file_id = index.to_string();
            file_object.insert("data".into(), json!(""));
            file_object.insert("source".into(), json!({ "type": "inline" }));
            redact_field(file_object, "name", "file-name", &file_id);
            redact_field(file_object, "description", "file-description", &file_id);
            if let Some(mention) = file_object
                .get_mut("mention")
                .and_then(Value::as_object_mut)
            {
                redact_field(mention, "text", "file-mention", &file_id);
            }
        }
    }
    if let Some(agents) = object.get_mut("agents").and_then(Value::as_array_mut) {
        for (index, agent) in agents.iter_mut().enumerate() {
            let Some(agent_object) = agent.as_object_mut() else {
                continue;
            };
            let agent_id = index.to_string();
            redact_field(agent_object, "name", "agent-name", &agent_id);
            if let Some(mention) = agent_object
                .get_mut("mention")
                .and_then(Value::as_object_mut)
            {
                redact_field(mention, "text", "agent-mention", &agent_id);
            }
        }
    }
    if let Some(skills) = object.get_mut("skills").and_then(Value::as_array_mut) {
        for (index, skill) in skills.iter_mut().enumerate() {
            let Some(skill_object) = skill.as_object_mut() else {
                continue;
            };
            let skill_id = index.to_string();
            redact_field(skill_object, "name", "skill-name", &skill_id);
            redact_field(skill_object, "text", "skill", &skill_id);
            if let Some(mention) = skill_object
                .get_mut("mention")
                .and_then(Value::as_object_mut)
            {
                redact_field(mention, "text", "skill-mention", &skill_id);
            }
        }
    }
}

fn sanitize_assistant_message(object: &mut Map<String, Value>, id: &str) {
    let Some(content) = object.get_mut("content").and_then(Value::as_array_mut) else {
        return;
    };
    for item in content.iter_mut() {
        let Some(item_object) = item.as_object_mut() else {
            continue;
        };
        let item_type = item_object
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        match item_type.as_str() {
            "text" => {
                redact_field(item_object, "text", "text", id);
                redact_object_field(item_object, "native", "text-native", id);
            }
            "reasoning" => {
                redact_field(item_object, "text", "reasoning", id);
                redact_object_field(item_object, "native", "reasoning-native", id);
            }
            _ => {
                redact_object_field(item_object, "native", "tool-native", id);
                if let Some(state) = item_object.get_mut("state").and_then(Value::as_object_mut) {
                    sanitize_tool_state(state, id);
                }
            }
        }
    }
}

fn sanitize_tool_state(state: &mut Map<String, Value>, id: &str) {
    let status = state
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    match status.as_str() {
        "streaming" => redact_field(state, "input", "tool-input", id),
        "running" => {
            state.insert(
                "input".into(),
                json!({ "redacted": format!("tool-input:{id}") }),
            );
            state.insert(
                "metadata".into(),
                json!({ "redacted": format!("tool-metadata:{id}") }),
            );
        }
        "completed" | "error" => {
            state.insert(
                "input".into(),
                json!({ "redacted": format!("tool-input:{id}") }),
            );
            sanitize_tool_content_list(state, id);
            if state.contains_key("metadata") {
                state.insert(
                    "metadata".into(),
                    json!({ "redacted": format!("tool-metadata:{id}") }),
                );
            }
        }
        _ => {
            state.insert(
                "input".into(),
                json!({ "redacted": format!("tool-input:{id}") }),
            );
            sanitize_tool_content_list(state, id);
            if state.contains_key("metadata") {
                state.insert(
                    "metadata".into(),
                    json!({ "redacted": format!("tool-metadata:{id}") }),
                );
            }
        }
    }
}

fn sanitize_tool_content_list(state: &mut Map<String, Value>, id: &str) {
    let Some(content) = state.get_mut("content").and_then(Value::as_array_mut) else {
        return;
    };
    for item in content.iter_mut() {
        let Some(item_object) = item.as_object_mut() else {
            continue;
        };
        if item_object.get("type").and_then(Value::as_str) == Some("text") {
            redact_field(item_object, "text", "tool-output", id);
        } else {
            redact_field(item_object, "uri", "tool-file-uri", id);
            redact_field(item_object, "name", "tool-file-name", id);
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Session import

/// POST `/api/experimental/session/import`
pub async fn session_import(State(state): State<AppState>, body: Bytes) -> ApiResult<Response> {
    let value = parse_body_value(&body)?;
    let info = value
        .get("info")
        .and_then(Value::as_object)
        .ok_or_else(|| ApiError::bad_request("Invalid request body: info is required"))?;
    let session_id = info
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| ApiError::bad_request("Invalid request body: info.id is required"))?
        .to_string();
    let raw_messages = value
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::bad_request("Invalid request body: messages is required"))?;

    let messages: Vec<Value> = raw_messages
        .iter()
        .filter(|message| is_settled(*message))
        .cloned()
        .collect();
    let mut seen_ids = HashSet::new();
    for message in &messages {
        let message_id = message
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| ApiError::bad_request("Invalid request body: message.id is required"))?;
        if !seen_ids.insert(message_id.to_string()) {
            return Err(ApiError::conflict(format!(
                "Session messages already exist: {session_id}"
            ))
            .with("resource", session_id.as_str()));
        }
    }

    if state.db().get_session(&session_id)?.is_some() {
        return Err(
            ApiError::conflict(format!("Session already exists: {session_id}"))
                .with("resource", session_id.as_str()),
        );
    }

    let directory = value
        .get("location")
        .and_then(|location| location.get("directory"))
        .and_then(Value::as_str)
        .or_else(|| {
            info.get("location")
                .and_then(|location| location.get("directory"))
                .and_then(Value::as_str)
        })
        .map(str::to_string);

    let input = CreateSessionInput {
        id: Some(session_id.clone()),
        parent_id: info
            .get("parentID")
            .and_then(Value::as_str)
            .map(str::to_string),
        title: info
            .get("title")
            .and_then(Value::as_str)
            .map(str::to_string),
        agent: info
            .get("agent")
            .and_then(Value::as_str)
            .map(str::to_string),
        model: info.get("model").filter(|model| !model.is_null()).cloned(),
        directory,
        metadata: info
            .get("metadata")
            .filter(|metadata| !metadata.is_null())
            .cloned(),
        permissions: info
            .get("permissions")
            .filter(|permissions| !permissions.is_null())
            .cloned(),
    };
    let session = state.sessions().create(input).await?;

    for message in &messages {
        if let Err(error) = state.db().insert_message(&session_id, message) {
            // Message IDs are globally unique in the store. Roll back the session row (and its log) when
            // one of the imported messages collides so the destination never remains half-created.
            let _ = state.db().delete_session(&session_id);
            return Err(message_insert_error(&session_id, error));
        }
    }

    Ok(json_response(
        json!({ "data": public_session_info(&session) }),
    ))
}

fn message_insert_error(session_id: &str, error: anyhow::Error) -> ApiError {
    let message = error.to_string();
    if message.contains("UNIQUE")
        || message.contains("constraint failed")
        || message.contains("messages.id")
    {
        ApiError::conflict(format!("Session messages already exist: {session_id}"))
            .with("resource", session_id)
    } else {
        ApiError::internal(format!("Failed to import session message: {message}"))
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Session stats

#[derive(Debug, Default, Deserialize)]
pub struct SessionStatsParams {
    /// Start of the range in Unix milliseconds, inclusive. Defaults to the earliest recorded message.
    pub from: Option<String>,
    /// End of the range in Unix milliseconds, exclusive. Defaults to now.
    pub to: Option<String>,
    pub project: Option<String>,
    pub timezone: Option<String>,
    /// `none`, `summary` (default) or `detail`.
    pub tools: Option<String>,
}

/// GET `/api/experimental/session/stats`
pub async fn session_stats(
    State(state): State<AppState>,
    Query(params): Query<SessionStatsParams>,
) -> ApiResult<Response> {
    let explicit_from = match params.from.as_deref() {
        Some(raw) => Some(parse_number_param("from", raw)?),
        None => None,
    };
    let to = match params.to.as_deref() {
        Some(raw) => parse_number_param("to", raw)?,
        None => now_ms(),
    };
    validate_stats_range(explicit_from, to)?;

    let tool_mode = match params.tools.as_deref() {
        None => "summary",
        Some("none") => "none",
        Some("summary") => "summary",
        Some("detail") => "detail",
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "Invalid tools mode: {other}"
            )));
        }
    };
    let timezone = params.timezone.as_deref().unwrap_or("UTC");
    let offset_ms = timezone_offset_ms(timezone);

    let filter = SessionFilter {
        limit: Some(1_000_000),
        project: params.project.clone(),
        ..Default::default()
    };
    let sessions = state.db().list_sessions(filter)?;
    let mut loaded: Vec<(Value, Vec<Value>)> = Vec::new();
    for session in sessions {
        let Some(session_id) = session
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        let messages = state.db().list_messages(&session_id)?;
        loaded.push((session, messages));
    }

    let mut earliest: Option<f64> = None;
    if explicit_from.is_none() {
        for (_, messages) in &loaded {
            for message in messages {
                if !matches!(
                    message.get("type").and_then(Value::as_str),
                    Some("user") | Some("assistant")
                ) {
                    continue;
                }
                let Some(created) = message.pointer("/time/created").and_then(Value::as_f64) else {
                    continue;
                };
                if created >= to {
                    continue;
                }
                earliest = Some(match earliest {
                    Some(current) => current.min(created),
                    None => created,
                });
            }
        }
    }
    let from = explicit_from.or(earliest).unwrap_or(to);

    let mut session_ids = HashSet::new();
    let mut subagent_ids = HashSet::new();
    let mut prompts = 0_i64;
    let mut steps = 0_i64;
    let mut tokens = Tokens::default();
    let mut cost = 0.0_f64;
    let mut tool_totals = ToolTotals::default();
    let mut tool_usage: HashMap<String, ToolAggregate> = HashMap::new();
    let mut activity: BTreeMap<i64, i64> = BTreeMap::new();
    let mut models: HashMap<String, ModelAggregate> = HashMap::new();

    for (session, messages) in &loaded {
        let Some(session_id) = session.get("id").and_then(Value::as_str) else {
            continue;
        };
        let parent_id = session.get("parentID").and_then(Value::as_str);

        // Runner stores step usage on `session.step.ended` events and the model ref on `session.step.started`.
        let events = state.db().list_events(session_id, 0)?;
        let mut step_models: HashMap<String, Value> = HashMap::new();
        let mut step_usage: HashMap<String, (Tokens, f64)> = HashMap::new();
        for (_, event) in &events {
            let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
            let data = event.get("data");
            if event_type == "session.step.started" {
                let message_id = data
                    .and_then(|data| data.get("assistantMessageID"))
                    .and_then(Value::as_str);
                let model = data
                    .and_then(|data| data.get("model"))
                    .filter(|model| model.is_object());
                if let (Some(message_id), Some(model)) = (message_id, model) {
                    step_models.insert(message_id.to_string(), (*model).clone());
                }
            } else if event_type == "session.step.ended" {
                let Some(message_id) = data
                    .and_then(|data| data.get("assistantMessageID"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                let step_tokens = data
                    .and_then(|data| data.get("tokens"))
                    .map(Tokens::from_value)
                    .unwrap_or_default();
                let step_cost = data
                    .and_then(|data| data.get("cost"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                step_usage.insert(message_id.to_string(), (step_tokens, step_cost));
            }
        }

        for message in messages {
            let message_type = message.get("type").and_then(Value::as_str).unwrap_or("");
            if message_type != "user" && message_type != "assistant" {
                continue;
            }
            let Some(created) = message.pointer("/time/created").and_then(Value::as_f64) else {
                continue;
            };
            if created < from || created >= to {
                continue;
            }
            if parent_id.is_some() {
                subagent_ids.insert(session_id.to_string());
            } else {
                session_ids.insert(session_id.to_string());
            }
            if message_type == "user" {
                if parent_id.is_none() {
                    prompts += 1;
                }
                continue;
            }

            steps += 1;
            let day = day_ordinal(created, offset_ms);
            *activity.entry(day).or_insert(0) += 1;

            let message_id = message.get("id").and_then(Value::as_str);
            let (message_tokens, message_cost) = if let Some(raw_tokens) =
                message.get("tokens").filter(|tokens| tokens.is_object())
            {
                (
                    Tokens::from_value(raw_tokens),
                    message.get("cost").and_then(Value::as_f64).unwrap_or(0.0),
                )
            } else if let Some((step_tokens, step_cost)) =
                message_id.and_then(|id| step_usage.get(id))
            {
                ((*step_tokens).clone(), *step_cost)
            } else {
                (
                    Tokens::default(),
                    message.get("cost").and_then(Value::as_f64).unwrap_or(0.0),
                )
            };
            tokens.add(&message_tokens);
            cost += message_cost;

            let model_value = message
                .get("model")
                .filter(|model| model.is_object())
                .or_else(|| message_id.and_then(|id| step_models.get(id)));
            if let Some(model_value) = model_value {
                let provider_id = model_value.get("providerID").and_then(Value::as_str);
                let model_id = model_value.get("id").and_then(Value::as_str);
                if let (Some(provider_id), Some(model_id)) = (provider_id, model_id) {
                    let variant = model_value.get("variant").and_then(Value::as_str);
                    let key = format!("{provider_id}/{model_id}#{}", variant.unwrap_or(""));
                    models
                        .entry(key)
                        .or_insert_with(|| ModelAggregate {
                            provider_id: provider_id.to_string(),
                            model_id: model_id.to_string(),
                            variant: variant.map(str::to_string),
                            steps: 0,
                            tokens: Tokens::default(),
                            cost: 0.0,
                        })
                        .add_step(&message_tokens, message_cost);
                }
            }

            if let Some(content) = message.get("content").and_then(Value::as_array) {
                for item in content {
                    if item.get("type").and_then(Value::as_str) != Some("tool") {
                        continue;
                    }
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|name| !name.is_empty());
                    let status = item.pointer("/state/status").and_then(Value::as_str);
                    tool_totals.add_call(status);
                    let Some(name) = name else {
                        continue;
                    };
                    let aggregate =
                        tool_usage
                            .entry(name.to_string())
                            .or_insert_with(|| ToolAggregate {
                                name: name.to_string(),
                                totals: ToolTotals::default(),
                                durations: Vec::new(),
                            });
                    aggregate.totals.add_call(status);
                    if let Some(completed) = item.pointer("/time/completed").and_then(Value::as_f64)
                    {
                        let started = item
                            .pointer("/time/ran")
                            .and_then(Value::as_f64)
                            .or_else(|| item.pointer("/time/created").and_then(Value::as_f64));
                        if let Some(started) = started {
                            aggregate.durations.push(completed - started);
                        }
                    }
                }
            }
        }
    }

    let active_days = activity.len() as i64;
    let streak = longest_streak(activity.keys().copied());
    let activity_json: Vec<Value> = activity
        .iter()
        .map(|(day, steps)| {
            json!({
                "date": date_key(*day),
                "steps": steps
            })
        })
        .collect();

    let mut model_list: Vec<&ModelAggregate> = models.values().collect();
    model_list.sort_by(|a, b| {
        b.tokens
            .total()
            .partial_cmp(&a.tokens.total())
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.provider_id.cmp(&b.provider_id))
            .then_with(|| a.model_id.cmp(&b.model_id))
            .then_with(|| a.variant.cmp(&b.variant))
    });
    let models_json: Vec<Value> = model_list
        .into_iter()
        .map(|model| {
            let mut model_ref = json!({
                "providerID": &model.provider_id,
                "id": &model.model_id
            });
            if let Some(variant) = &model.variant {
                if let Some(object) = model_ref.as_object_mut() {
                    object.insert("variant".into(), json!(variant));
                }
            }
            json!({
                "model": model_ref,
                "steps": model.steps,
                "tokens": model.tokens.to_value(),
                "cost": model.cost
            })
        })
        .collect();

    let totals_json = json!({
        "calls": tool_totals.calls,
        "succeeded": tool_totals.succeeded,
        "failed": tool_totals.failed,
        "unfinished": tool_totals.unfinished
    });
    let tools_json = match tool_mode {
        "none" => json!({ "mode": "none" }),
        "summary" => json!({ "mode": "summary", "totals": totals_json }),
        _ => {
            let mut usage: Vec<&ToolAggregate> = tool_usage.values().collect();
            usage.sort_by(|a, b| {
                b.totals
                    .calls
                    .cmp(&a.totals.calls)
                    .then_with(|| a.name.cmp(&b.name))
            });
            let usage_json: Vec<Value> = usage
                .into_iter()
                .map(|tool| {
                    let mut entry = json!({
                        "name": &tool.name,
                        "calls": tool.totals.calls,
                        "succeeded": tool.totals.succeeded,
                        "failed": tool.totals.failed,
                        "unfinished": tool.totals.unfinished
                    });
                    if let Some(duration) = median(&tool.durations) {
                        if let Some(object) = entry.as_object_mut() {
                            object.insert("durationP50".into(), json!(duration));
                        }
                    }
                    entry
                })
                .collect();
            json!({
                "mode": "detail",
                "totals": totals_json,
                "usage": usage_json
            })
        }
    };

    Ok(json_response(json!({
        "data": {
            "range": { "from": from, "to": to },
            "sessions": session_ids.len() as i64,
            "subagents": subagent_ids.len() as i64,
            "prompts": prompts,
            "steps": steps,
            "tokens": tokens.to_value(),
            "cost": cost,
            "tools": tools_json,
            "activeDays": active_days,
            "streak": streak,
            "activity": activity_json,
            "models": models_json
        }
    })))
}

fn parse_number_param(name: &str, raw: &str) -> ApiResult<f64> {
    let value = raw
        .parse::<f64>()
        .map_err(|_| ApiError::bad_request(format!("Invalid {name}: {raw}")))?;
    if !value.is_finite() {
        return Err(ApiError::bad_request(format!("Invalid {name}: {raw}")));
    }
    Ok(value)
}

fn validate_stats_range(from: Option<f64>, to: f64) -> ApiResult<()> {
    if let Some(from) = from {
        if from >= to {
            return Err(ApiError::bad_request(
                "Stats range must end after it starts",
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Default)]
struct Tokens {
    input: f64,
    output: f64,
    reasoning: f64,
    cache_read: f64,
    cache_write: f64,
}

impl Tokens {
    fn from_value(value: &Value) -> Self {
        let count = |pointer: &str| {
            value
                .pointer(pointer)
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .max(0.0)
        };
        Self {
            input: count("/input"),
            output: count("/output"),
            reasoning: count("/reasoning"),
            cache_read: count("/cache/read"),
            cache_write: count("/cache/write"),
        }
    }

    fn add(&mut self, other: &Self) {
        self.input += other.input;
        self.output += other.output;
        self.reasoning += other.reasoning;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
    }

    fn total(&self) -> f64 {
        self.input + self.output + self.reasoning + self.cache_read + self.cache_write
    }

    fn to_value(&self) -> Value {
        json!({
            "input": self.input,
            "output": self.output,
            "reasoning": self.reasoning,
            "cache": {
                "read": self.cache_read,
                "write": self.cache_write
            }
        })
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct ToolTotals {
    calls: i64,
    succeeded: i64,
    failed: i64,
    unfinished: i64,
}

impl ToolTotals {
    fn add_call(&mut self, status: Option<&str>) {
        self.calls += 1;
        match status {
            Some("completed") => self.succeeded += 1,
            Some("error") => self.failed += 1,
            _ => self.unfinished += 1,
        }
    }
}

struct ToolAggregate {
    name: String,
    totals: ToolTotals,
    durations: Vec<f64>,
}

struct ModelAggregate {
    provider_id: String,
    model_id: String,
    variant: Option<String>,
    steps: i64,
    tokens: Tokens,
    cost: f64,
}

impl ModelAggregate {
    fn add_step(&mut self, tokens: &Tokens, cost: f64) {
        self.steps += 1;
        self.tokens.add(tokens);
        self.cost += cost;
    }
}

fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    let middle = sorted.len() / 2;
    if sorted.len() % 2 == 0 {
        Some((sorted[middle - 1] + sorted[middle]) / 2.0)
    } else {
        Some(sorted[middle])
    }
}

fn longest_streak(days: impl IntoIterator<Item = i64>) -> i64 {
    let mut days: Vec<i64> = days.into_iter().collect();
    days.sort_unstable();
    days.dedup();
    let mut longest = 0_i64;
    let mut current = 0_i64;
    let mut previous: Option<i64> = None;
    for day in days {
        current = match previous {
            Some(prev) if day - prev == 1 => current + 1,
            _ => 1,
        };
        longest = longest.max(current);
        previous = Some(day);
    }
    longest
}

const DAY_MS: f64 = 86_400_000.0;

/// Parse a fixed UTC offset (`UTC+2`, `+02:00`, `-0500`, ...). Unknown IANA names group by UTC as a best-effort.
fn timezone_offset_ms(timezone: &str) -> i64 {
    let trimmed = timezone.trim();
    if trimmed.eq_ignore_ascii_case("utc")
        || trimmed.eq_ignore_ascii_case("gmt")
        || trimmed.eq_ignore_ascii_case("z")
    {
        return 0;
    }
    let rest = trimmed
        .strip_prefix("UTC")
        .or_else(|| trimmed.strip_prefix("utc"))
        .or_else(|| trimmed.strip_prefix("GMT"))
        .or_else(|| trimmed.strip_prefix("gmt"))
        .unwrap_or(trimmed);
    parse_offset_ms(rest).unwrap_or(0)
}

fn parse_offset_ms(raw: &str) -> Option<i64> {
    if raw.is_empty() || !raw.is_ascii() {
        return None;
    }
    let sign = match *raw.as_bytes().first()? {
        b'+' => 1_i64,
        b'-' => -1_i64,
        _ => return None,
    };
    let body = &raw[1..];
    let (hours, minutes) = if let Some((hours, minutes)) = body.split_once(':') {
        (hours.parse::<i64>().ok()?, minutes.parse::<i64>().ok()?)
    } else if body.len() == 4 {
        (
            body[..2].parse::<i64>().ok()?,
            body[2..].parse::<i64>().ok()?,
        )
    } else {
        (body.parse::<i64>().ok()?, 0)
    };
    if hours > 23 || minutes > 59 {
        return None;
    }
    Some(sign * (hours * 60 + minutes) * 60_000)
}

fn day_ordinal(time_ms: f64, offset_ms: i64) -> i64 {
    ((time_ms + offset_ms as f64) / DAY_MS).floor() as i64
}

fn date_key(days: i64) -> String {
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Convert days since 1970-01-01 into a proleptic Gregorian `(year, month, day)`.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sanitize_transfer_redacts_sensitive_fields() {
        let transfer = json!({
            "info": {
                "id": "ses_1",
                "title": "Secret title",
                "metadata": { "k": "v" },
                "location": { "directory": "C:/secret/project" }
            },
            "messages": [
                {
                    "id": "msg_1",
                    "type": "user",
                    "text": "secret prompt",
                    "metadata": { "source": "hidden" },
                    "files": [{ "data": "base64", "name": "secret.txt", "source": { "type": "path", "path": "/secret" } }]
                },
                {
                    "id": "msg_2",
                    "type": "assistant",
                    "content": [
                        { "type": "text", "text": "secret answer", "native": { "x": 1 } },
                        {
                            "type": "tool",
                            "name": "read",
                            "state": {
                                "status": "completed",
                                "input": { "path": "secret.txt" },
                                "content": [{ "type": "text", "text": "secret output" }],
                                "metadata": { "raw": true }
                            }
                        }
                    ]
                }
            ]
        });
        let sanitized = sanitize_transfer(&transfer);
        assert_eq!(
            sanitized["info"]["title"],
            json!("[redacted:session-title:ses_1]")
        );
        assert_eq!(
            sanitized["info"]["metadata"],
            json!({ "redacted": "session-metadata:ses_1" })
        );
        assert_eq!(
            sanitized["info"]["location"]["directory"],
            json!("/[redacted:session-directory:ses_1]")
        );
        assert_eq!(
            sanitized["messages"][0]["text"],
            json!("[redacted:text:msg_1]")
        );
        assert_eq!(sanitized["messages"][0]["files"][0]["data"], json!(""));
        assert_eq!(
            sanitized["messages"][0]["files"][0]["name"],
            json!("[redacted:file-name:0]")
        );
        assert_eq!(
            sanitized["messages"][1]["content"][0]["text"],
            json!("[redacted:text:msg_2]")
        );
        assert_eq!(
            sanitized["messages"][1]["content"][0]["native"],
            json!({ "redacted": "text-native:msg_2" })
        );
        assert_eq!(
            sanitized["messages"][1]["content"][1]["state"]["input"],
            json!({ "redacted": "tool-input:msg_2" })
        );
        assert_eq!(
            sanitized["messages"][1]["content"][1]["state"]["content"][0]["text"],
            json!("[redacted:tool-output:msg_2]")
        );
        assert_eq!(
            sanitized["messages"][1]["content"][1]["state"]["metadata"],
            json!({ "redacted": "tool-metadata:msg_2" })
        );
    }

    #[test]
    fn stats_range_validation() {
        assert!(validate_stats_range(None, 100.0).is_ok());
        assert!(validate_stats_range(Some(10.0), 100.0).is_ok());
        let equal = validate_stats_range(Some(100.0), 100.0).err().unwrap();
        assert_eq!(equal.tag, "InvalidRequestError");
        assert_eq!(equal.status, axum::http::StatusCode::BAD_REQUEST);
        let inverted = validate_stats_range(Some(150.0), 100.0).err().unwrap();
        assert_eq!(inverted.tag, "InvalidRequestError");
    }

    #[test]
    fn settled_message_filter_matches_transfer_rules() {
        assert!(is_settled(&json!({ "type": "user" })));
        assert!(is_settled(&json!({
            "type": "assistant",
            "time": { "created": 1.0, "completed": 2.0 }
        })));
        assert!(!is_settled(&json!({
            "type": "assistant",
            "time": { "created": 1.0 }
        })));
        assert!(!is_settled(
            &json!({ "type": "shell", "status": "running" })
        ));
        assert!(is_settled(&json!({ "type": "shell", "status": "exited" })));
        assert!(is_settled(
            &json!({ "type": "compaction", "status": "completed" })
        ));
    }

    #[test]
    fn live_event_filter_only_accepts_matching_durable_session_events() {
        let event = json!({
            "type": "session.renamed",
            "durable": { "aggregateID": "ses_1", "seq": 4, "version": 1 },
            "data": { "sessionID": "ses_1" }
        });
        assert_eq!(live_session_event_seq(&event, "ses_1"), Some(4));
        assert_eq!(live_session_event_seq(&event, "ses_2"), None);
        let ephemeral =
            json!({ "type": "session.tool.input.delta", "data": { "sessionID": "ses_1" } });
        assert_eq!(live_session_event_seq(&ephemeral, "ses_1"), None);
        let other =
            json!({ "type": "server.connected", "durable": { "aggregateID": "ses_1", "seq": 1 } });
        assert_eq!(live_session_event_seq(&other, "ses_1"), None);
    }

    #[test]
    fn date_keys_and_streak() {
        assert_eq!(date_key(0), "1970-01-01");
        assert_eq!(date_key(1), "1970-01-02");
        assert_eq!(date_key(-1), "1969-12-31");
        assert_eq!(longest_streak([1_i64, 2, 3, 5, 6]), 3);
        assert_eq!(longest_streak(Vec::<i64>::new()), 0);
    }

    #[test]
    fn timezone_offsets_are_parsed_best_effort() {
        assert_eq!(timezone_offset_ms("UTC"), 0);
        assert_eq!(timezone_offset_ms("+02:00"), 7_200_000);
        assert_eq!(timezone_offset_ms("-0530"), -19_800_000);
        assert_eq!(timezone_offset_ms("America/New_York"), 0);
    }
}
