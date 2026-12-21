//! HTTP Basic authentication compatible with the TypeScript server (`opencode:<password>` in the `authorization`
//! header or base64 credentials in the `auth_token` query parameter).

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use base64::Engine;
use sha2::{Digest, Sha256};

use crate::error::ApiError;
use crate::state::AppState;

fn equal_secret(a: &[u8], b: &[u8]) -> bool {
    let da = Sha256::digest(a);
    let db = Sha256::digest(b);
    // Compare fixed-size digests in constant time.
    da.iter()
        .zip(db.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

fn decode_basic(value: &str) -> Option<(String, String)> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(value.trim())
        .ok()?;
    let text = String::from_utf8(raw).ok()?;
    let (user, pass) = text.split_once(':')?;
    Some((user.to_string(), pass.to_string()))
}

fn credentials_from_request(request: &Request) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(header) = request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
    {
        if let Some(token) = header
            .strip_prefix("Basic ")
            .or_else(|| header.strip_prefix("basic "))
        {
            if let Some(creds) = decode_basic(token) {
                out.push(creds);
            }
        }
    }
    if let Some(query) = request.uri().query() {
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            if key == "auth_token" {
                if let Some(creds) = decode_basic(&value) {
                    out.push(creds);
                }
            }
        }
    }
    out
}

pub fn is_authorized(state: &AppState, request: &Request) -> bool {
    let Some(expected) = state
        .options()
        .password
        .as_deref()
        .filter(|p| !p.is_empty())
    else {
        return true;
    };
    credentials_from_request(request)
        .into_iter()
        .any(|(user, pass)| {
            user == "opencode" && equal_secret(pass.as_bytes(), expected.as_bytes())
        })
}

/// Axum middleware requiring valid credentials whenever a password is configured.
pub async fn require_auth(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if is_authorized(&state, &request) {
        return next.run(request).await;
    }
    ApiError::unauthorized("Unauthorized").into_response()
}

use axum::response::IntoResponse;
