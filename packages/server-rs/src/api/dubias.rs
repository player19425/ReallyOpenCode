//! `/api/experimental/dubias/*`: model fingerprint detection, catalog, history and exports.

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::dubias::Output;
use crate::dubias::engine::{self, RunRequest};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;

fn json_response(value: Value) -> Response {
    Json(crate::util::normalize_json_numbers(value)).into_response()
}

fn parse_body(body: &Bytes) -> ApiResult<Value> {
    if body.is_empty() {
        return Err(ApiError::bad_request("Invalid request body: empty body"));
    }
    serde_json::from_slice(body)
        .map_err(|error| ApiError::bad_request(format!("Invalid request body: {error}")))
}

/// GET `/api/experimental/dubias/catalog`
pub async fn catalog(State(state): State<AppState>) -> ApiResult<Response> {
    let value = state.dubias().catalog(state.providers()).await;
    Ok(json_response(json!({ "data": value })))
}

/// POST `/api/experimental/dubias/runs`
pub async fn runs_create(State(state): State<AppState>, body: Bytes) -> ApiResult<Response> {
    let value = parse_body(&body)?;
    let request = engine::parse_run_request(&value).map_err(ApiError::bad_request)?;
    request.validate().map_err(ApiError::bad_request)?;
    let targets = engine::resolve_targets(state.providers(), &request.models, request.api)
        .map_err(ApiError::bad_request)?;
    let run = state
        .dubias()
        .start_run(request, targets)
        .map_err(ApiError::bad_request)?;
    Ok(json_response(json!({ "data": run })))
}

/// GET `/api/experimental/dubias/runs`
pub async fn runs_list(State(state): State<AppState>) -> ApiResult<Response> {
    Ok(json_response(json!({ "data": state.dubias().list_runs() })))
}

/// GET `/api/experimental/dubias/runs/{id}`
pub async fn run_get(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let run = state
        .dubias()
        .get_run(&id)
        .ok_or_else(|| ApiError::not_found("DubiasRunNotFound", format!("Dubias run not found: {id}")))?;
    Ok(json_response(json!({ "data": run })))
}

/// POST `/api/experimental/dubias/runs/{id}/cancel`
pub async fn run_cancel(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let run = state
        .dubias()
        .cancel_run(&id)
        .map_err(|error| ApiError::not_found("DubiasRunNotFound", error))?;
    Ok(json_response(json!({ "data": run })))
}

#[derive(Debug, Deserialize, Default)]
pub struct ExportQuery {
    #[serde(default)]
    pub format: Option<String>,
}

/// GET `/api/experimental/dubias/runs/{id}/export?format=json|csv`
pub async fn run_export(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<ExportQuery>,
) -> ApiResult<Response> {
    let format = query.format.unwrap_or_else(|| "json".into()).to_ascii_lowercase();
    let (body, content_type, extension) = match format.as_str() {
        "json" => (
            state
                .dubias()
                .export_json(&id)
                .map_err(|error| ApiError::not_found("DubiasRunNotFound", error))?,
            "application/json; charset=utf-8",
            "json",
        ),
        "csv" => (
            state
                .dubias()
                .export_csv(&id)
                .map_err(|error| ApiError::not_found("DubiasRunNotFound", error))?,
            "text/csv; charset=utf-8",
            "csv",
        ),
        other => {
            return Err(ApiError::bad_request(format!(
                "Unsupported export format `{other}` (use json or csv)"
            )));
        }
    };
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", content_type)
        .header(
            "content-disposition",
            format!("attachment; filename=\"dubias-{id}.{extension}\""),
        )
        .body(Body::from(body))
        .map_err(|error| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "ResponseError", error.to_string()))
}

/// POST `/api/experimental/dubias/reference/refresh`
pub async fn reference_refresh(State(state): State<AppState>) -> ApiResult<Response> {
    let value = state
        .dubias()
        .refresh_reference()
        .await
        .map_err(|error| ApiError::new(StatusCode::BAD_GATEWAY, "DubiasReferenceError", error))?;
    Ok(json_response(json!({ "data": value })))
}

/// GET `/api/experimental/dubias/reference`
pub async fn reference_get(State(state): State<AppState>) -> ApiResult<Response> {
    Ok(json_response(json!({
        "data": state.dubias().reference_info().await
    })))
}

/// POST `/api/experimental/dubias/analyze`
pub async fn analyze(State(state): State<AppState>, body: Bytes) -> ApiResult<Response> {
    let value = parse_body(&body)?;
    let strict = value.get("strict").and_then(Value::as_bool).unwrap_or(false);
    let items = value
        .get("outputs")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::bad_request("outputs must be an array of {text, expectedCount}"))?;
    let mut outputs = Vec::with_capacity(items.len());
    for item in items {
        let text = item
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| ApiError::bad_request("outputs[].text is required"))?
            .to_string();
        let expected = item
            .get("expectedCount")
            .or_else(|| item.get("expected_count"))
            .and_then(Value::as_u64)
            .unwrap_or(300);
        if expected == 0 {
            return Err(ApiError::bad_request("outputs[].expectedCount must be positive"));
        }
        outputs.push(Output {
            text,
            expected_count: expected,
        });
    }
    let analysis = state
        .dubias()
        .analyze_outputs(outputs, strict)
        .await
        .map_err(|error| ApiError::bad_request(error))?;
    Ok(json_response(json!({ "data": analysis })))
}

// Keep the parser referenced for tests that exercise request handling through the HTTP module.
#[allow(dead_code)]
fn _parse_request_export(value: &Value) -> Result<RunRequest, String> {
    engine::parse_run_request(value)
}
