//! HTTP Basic authentication compatible with the TypeScript server (`opencode:<password>` in the `authorization`
//! header or base64 credentials in the `auth_token` query parameter).
//!
//! Pairing links mint HMAC-SHA256 session tokens signed with a key derived from the server password. The token can be
//! used as the Basic-auth password; changing the password revokes every token automatically.

use axum::extract::{Request, State};
use axum::http::{HeaderValue, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use ring::hmac;
use sha2::{Digest, Sha256};

use crate::error::ApiError;
use crate::state::AppState;
use crate::util::now_ms;

const USERNAME: &str = "opencode";
/// RFC 6265bis caps browser cookie Max-Age at 400 days.
pub const SESSION_COOKIE_SECONDS: i64 = 400 * 24 * 60 * 60;
/// Domain label bound into the derived signing key for session tokens.
const SESSION_KEY: &[u8] = b"opencode-session-v1";
const WWW_AUTHENTICATE: &str = "Basic realm=\"Secure Area\"";
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

fn password_of(password: Option<&str>) -> Option<&str> {
    password.filter(|value| !value.is_empty())
}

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
        let mut parts = header.trim().splitn(2, |c: char| c.is_ascii_whitespace());
        if let (Some(scheme), Some(rest)) = (parts.next(), parts.next()) {
            if scheme.eq_ignore_ascii_case("Basic") {
                if let Some(creds) = decode_basic(rest) {
                    out.push(creds);
                }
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

// ---------------------------------------------------------------------------------------------------------------
// Session tokens

fn sign(password: &str, payload: &str) -> String {
    let derived_key = hmac::Key::new(hmac::HMAC_SHA256, password.as_bytes());
    let derived = hmac::sign(&derived_key, SESSION_KEY);
    let key = hmac::Key::new(hmac::HMAC_SHA256, derived.as_ref());
    let tag = hmac::sign(&key, payload.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(tag.as_ref())
}

fn verify_signature(token: &str, password: &str) -> Option<i64> {
    let mut parts = token.split('.');
    let stamp = parts.next()?;
    let mac = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if stamp.is_empty() || !stamp.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let timestamp = stamp.parse::<u64>().ok()?;
    if timestamp > MAX_SAFE_INTEGER {
        return None;
    }
    let expected = sign(password, stamp);
    let expected = expected.as_bytes();
    let actual = mac.as_bytes();
    if expected.len() != actual.len() {
        return None;
    }
    let difference = expected
        .iter()
        .zip(actual.iter())
        .fold(0u8, |acc, (left, right)| acc | (left ^ right));
    if difference != 0 {
        return None;
    }
    Some(timestamp as i64)
}

/// Issue a session token signed with the server password. Returns `None` when auth is disabled.
pub fn issue_session(password: Option<&str>) -> Option<String> {
    issue_session_at(password, now_ms())
}

/// Issue a session token as of `at_ms` milliseconds since the Unix epoch.
pub fn issue_session_at(password: Option<&str>, at_ms: f64) -> Option<String> {
    let password = password_of(password)?;
    let stamp = (at_ms / 1000.0).floor() as i64 + SESSION_COOKIE_SECONDS;
    let stamp = stamp.to_string();
    Some(format!("{stamp}.{}", sign(password, &stamp)))
}

/// Verify a session token's signature and expiry against the current password.
pub fn verify_session(token: &str, password: Option<&str>) -> bool {
    verify_session_at(token, password, now_ms())
}

/// Verify a session token as of `at_ms` milliseconds since the Unix epoch.
pub fn verify_session_at(token: &str, password: Option<&str>, at_ms: f64) -> bool {
    let Some(password) = password_of(password) else {
        return false;
    };
    let Some(expires_at) = verify_signature(token, password) else {
        return false;
    };
    (expires_at as f64) * 1000.0 > at_ms
}

// ---------------------------------------------------------------------------------------------------------------
// Request authorization

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialKind {
    Password,
    Session,
}

fn match_credentials(
    expected: &str,
    credentials: &[(String, String)],
    at_ms: f64,
) -> Option<CredentialKind> {
    let mut session = false;
    for (user, pass) in credentials {
        if user != USERNAME {
            continue;
        }
        if equal_secret(pass.as_bytes(), expected.as_bytes()) {
            return Some(CredentialKind::Password);
        }
        if verify_session_at(pass, Some(expected), at_ms) {
            session = true;
        }
    }
    session.then_some(CredentialKind::Session)
}

pub fn is_authorized(state: &AppState, request: &Request) -> bool {
    let Some(expected) = password_of(state.options().password.as_deref()) else {
        return true;
    };
    let credentials = credentials_from_request(request);
    match_credentials(expected, &credentials, now_ms()).is_some()
}

/// Browsers show a native credentials prompt for a Basic challenge even on fetch, which would stall the web app
/// before it can show its own sign-in screen. Only non-browser clients and page navigations get the challenge.
fn challenge_request(request: &Request) -> bool {
    match request
        .headers()
        .get("sec-fetch-mode")
        .and_then(|value| value.to_str().ok())
    {
        None => true,
        Some(mode) => mode == "navigate",
    }
}

/// Unauthorized JSON error matching the TypeScript middleware, with the Basic challenge when appropriate.
pub fn unauthorized_response(request: &Request, message: &str) -> Response {
    let mut response = ApiError::unauthorized(message).into_response();
    if challenge_request(request) {
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static(WWW_AUTHENTICATE),
        );
    }
    response
}

/// Forbidden JSON error (`{ _tag: "ForbiddenError", message }`).
pub fn forbidden_response(message: impl Into<String>) -> Response {
    ApiError::forbidden(message).into_response()
}

/// Axum middleware requiring valid credentials whenever a password is configured.
pub async fn require_auth(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let Some(expected) = password_of(state.options().password.as_deref()).map(str::to_string)
    else {
        return next.run(request).await;
    };
    let credentials = credentials_from_request(&request);
    match match_credentials(&expected, &credentials, now_ms()) {
        Some(CredentialKind::Password) => next.run(request).await,
        Some(CredentialKind::Session) => {
            if let Some(message) = state.config().remote_access_denied() {
                return forbidden_response(message);
            }
            next.run(request).await
        }
        None => unauthorized_response(&request, "Authentication required"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_700_000_000_000.0;

    #[test]
    fn session_tokens_match_the_typescript_format_and_verify() {
        let token = issue_session_at(Some("secret"), NOW).expect("token");
        let mut parts = token.split('.');
        let stamp = parts.next().unwrap();
        let mac = parts.next().unwrap();
        assert!(parts.next().is_none());
        assert_eq!(
            stamp.parse::<i64>().unwrap(),
            (NOW / 1000.0).floor() as i64 + SESSION_COOKIE_SECONDS
        );
        assert_eq!(mac.len(), 43);
        assert!(verify_session_at(&token, Some("secret"), NOW));
        assert!(verify_session_at(
            &token,
            Some("secret"),
            NOW + (SESSION_COOKIE_SECONDS as f64 - 1.0) * 1000.0
        ));
        assert!(!verify_session_at(
            &token,
            Some("secret"),
            NOW + (SESSION_COOKIE_SECONDS as f64 + 1.0) * 1000.0
        ));
    }

    #[test]
    fn session_tokens_reject_tampering_rotation_and_bad_expiry_strings() {
        let token = issue_session_at(Some("secret"), NOW).expect("token");
        assert!(!verify_session_at(
            &format!("{token}x"),
            Some("secret"),
            NOW
        ));
        assert!(!verify_session_at(&token, Some("rotated"), NOW));
        let (stamp, mac) = token.split_once('.').unwrap();
        let bumped = format!("{}.{mac}", stamp.parse::<u64>().unwrap() + 1);
        assert!(!verify_session_at(&bumped, Some("secret"), NOW));
        assert!(!verify_session_at(
            &format!(" {stamp}.{mac}"),
            Some("secret"),
            NOW
        ));
        assert!(!verify_session_at(
            &format!("+{stamp}.{mac}"),
            Some("secret"),
            NOW
        ));
        assert!(!verify_session_at(
            &format!("0x{stamp}.{mac}"),
            Some("secret"),
            NOW
        ));
        assert!(!verify_session_at(&token, Some(""), NOW));
        assert!(!verify_session_at(&token, None, NOW));
        assert!(issue_session_at(None, NOW).is_none());
        assert!(issue_session_at(Some(""), NOW).is_none());
    }

    #[test]
    fn past_tokens_are_expired() {
        let past = issue_session_at(
            Some("secret"),
            NOW - (SESSION_COOKIE_SECONDS as f64 + 60.0) * 1000.0,
        )
        .expect("past token");
        assert!(!verify_session_at(&past, Some("secret"), NOW));
    }

    #[test]
    fn only_the_fixed_opencode_username_matches() {
        let credentials = vec![("custom".to_string(), "secret".to_string())];
        assert_eq!(match_credentials("secret", &credentials, NOW), None);
        let credentials = vec![("opencode".to_string(), "secret".to_string())];
        assert_eq!(
            match_credentials("secret", &credentials, NOW),
            Some(CredentialKind::Password)
        );
        let token = issue_session_at(Some("secret"), NOW).unwrap();
        let credentials = vec![("opencode".to_string(), token)];
        assert_eq!(
            match_credentials("secret", &credentials, NOW),
            Some(CredentialKind::Session)
        );
    }
}
