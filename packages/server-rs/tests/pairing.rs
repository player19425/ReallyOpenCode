//! End-to-end pairing and session-token tests for the native server.

use std::time::Duration;

use base64::Engine;
use opencode_server::api;
use opencode_server::api::auth;
use opencode_server::{AppState, ServerOptions};
use serde_json::{Value, json};
use tokio::net::TcpListener;

struct TestServer {
    base: String,
    client: reqwest::Client,
    state: AppState,
    _dir: tempfile::TempDir,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn start(password: Option<&str>, config: Option<&str>) -> TestServer {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let dir = tempfile::tempdir().expect("tempdir");
    if let Some(config) = config {
        std::fs::write(dir.path().join("opencode.json"), config).expect("write config");
    }
    let db = dir.path().join("test.db");
    let options = ServerOptions {
        directory: dir.path().to_path_buf(),
        hostname: "127.0.0.1".to_string(),
        port: 0,
        password: password.map(str::to_string),
        database: Some(db),
        ephemeral: false,
        version: "test".to_string(),
        stdio: false,
    };
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let state = AppState::new(options).expect("state");
    let router_state = state.clone();
    let app = api::router(router_state);
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("http client");
    TestServer {
        base: format!("http://127.0.0.1:{port}"),
        client,
        state,
        _dir: dir,
        handle,
    }
}

fn auth(user: &str, pass: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
    )
}

async fn issue_code(server: &TestServer, password: &str) -> String {
    let response = server
        .client
        .post(format!("{}/api/pair", server.base))
        .header("authorization", auth("opencode", password))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["expires_in"], 300);
    let code = body["code"].as_str().expect("pairing code").to_string();
    assert_eq!(code.len(), 22);
    code
}

async fn connect_token(server: &TestServer, code: &str) -> reqwest::Response {
    server
        .client
        .get(format!("{}/auth/connect/{code}", server.base))
        .header("accept", "application/json")
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn pair_json_connect_consumes_once_and_session_token_authorizes_api() {
    let server = start(Some("secret"), None).await;
    let code = issue_code(&server, "secret").await;

    let redeemed = connect_token(&server, &code).await;
    assert_eq!(redeemed.status(), 200);
    assert_eq!(redeemed.headers().get("cache-control").unwrap(), "no-store");
    let body: Value = redeemed.json().await.unwrap();
    let token = body["token"].as_str().expect("token").to_string();
    let parts: Vec<&str> = token.split('.').collect();
    assert_eq!(parts.len(), 2);
    assert!(parts[0].bytes().all(|b| b.is_ascii_digit()));
    assert_eq!(parts[1].len(), 43);

    let authorized = server
        .client
        .get(format!("{}/api/info", server.base))
        .header("authorization", auth("opencode", &token))
        .send()
        .await
        .unwrap();
    assert_eq!(authorized.status(), 200);

    let reused = connect_token(&server, &code).await;
    assert_eq!(reused.status(), 401);
    let reused_body: Value = reused.json().await.unwrap();
    assert_eq!(reused_body["_tag"], "UnauthorizedError");
    assert_eq!(
        reused_body["message"],
        "Pairing link expired or already used"
    );

    let unknown = connect_token(&server, "unknown").await;
    assert_eq!(unknown.status(), 401);

    let invalid = server
        .client
        .get(format!("{}/api/info", server.base))
        .header("authorization", auth("opencode", "not-a-token"))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 401);

    let tampered = server
        .client
        .get(format!("{}/api/info", server.base))
        .header("authorization", auth("opencode", &format!("{token}x")))
        .send()
        .await
        .unwrap();
    assert_eq!(tampered.status(), 401);
}

#[tokio::test]
async fn html_navigation_redirects_without_consuming_the_code() {
    let server = start(Some("secret"), None).await;
    let code = issue_code(&server, "secret").await;

    let redirect = server
        .client
        .get(format!("{}/auth/connect/{code}", server.base))
        .header("accept", "text/html,application/xhtml+xml")
        .send()
        .await
        .unwrap();
    assert_eq!(redirect.status(), 302);
    assert_eq!(
        redirect.headers().get("location").unwrap(),
        &format!("/#pair={code}")
    );
    assert_eq!(redirect.headers().get("cache-control").unwrap(), "no-store");
    assert_eq!(
        redirect.headers().get("referrer-policy").unwrap(),
        "no-referrer"
    );
    assert!(redirect.headers().get("set-cookie").is_none());

    // The redirect left the code usable for the web app's explicit JSON redemption.
    let redeemed = connect_token(&server, &code).await;
    assert_eq!(redeemed.status(), 200);
    let redeemed_body: Value = redeemed.json().await.unwrap();
    assert!(redeemed_body["token"].is_string());
    assert_eq!(connect_token(&server, &code).await.status(), 401);
}

#[tokio::test]
async fn head_and_link_preview_get_do_not_consume_pairing_codes() {
    let server = start(Some("secret"), None).await;
    let code = issue_code(&server, "secret").await;

    let head = server
        .client
        .head(format!("{}/auth/connect/{code}", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), 405);
    let preview = server
        .client
        .get(format!("{}/auth/connect/{code}", server.base))
        .header("accept", "*/*")
        .send()
        .await
        .unwrap();
    assert_eq!(preview.status(), 302);
    assert_eq!(preview.headers().get("location").unwrap(), &format!("/#pair={code}"));

    // POST redemption also consumes once, and the code survived the probes above.
    let redeemed = server
        .client
        .post(format!("{}/auth/connect/{code}", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(redeemed.status(), 200);
    assert!(redeemed.json::<Value>().await.unwrap()["token"].is_string());
    assert_eq!(connect_token(&server, &code).await.status(), 401);
}

#[tokio::test]
async fn expired_pairing_code_is_rejected() {
    let server = start(Some("secret"), None).await;
    let issued = server.state.pairing().issue_with_ttl(Duration::ZERO);
    let response = connect_token(&server, &issued.code).await;
    assert_eq!(response.status(), 401);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["_tag"], "UnauthorizedError");
    assert_eq!(body["message"], "Pairing link expired or already used");
}

#[tokio::test]
async fn session_token_is_revoked_when_password_changes() {
    let original = start(Some("secret"), None).await;
    let code = issue_code(&original, "secret").await;
    let token = connect_token(&original, &code)
        .await
        .json::<Value>()
        .await
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();

    let rotated = start(Some("rotated"), None).await;
    let rejected = rotated
        .client
        .get(format!("{}/api/info", rotated.base))
        .header("authorization", auth("opencode", &token))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), 401);

    let accepted = original
        .client
        .get(format!("{}/api/info", original.base))
        .header("authorization", auth("opencode", &token))
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), 200);

    assert!(!auth::verify_session(&token, Some("rotated")));
    assert!(auth::verify_session(&token, Some("secret")));
}

#[tokio::test]
async fn pair_requires_auth_when_password_is_set() {
    let server = start(Some("secret"), None).await;
    let rejected = server
        .client
        .post(format!("{}/api/pair", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), 401);
    assert_eq!(
        rejected.headers().get("www-authenticate").unwrap(),
        "Basic realm=\"Secure Area\""
    );

    let fetch_rejected = server
        .client
        .post(format!("{}/api/pair", server.base))
        .header("sec-fetch-mode", "cors")
        .send()
        .await
        .unwrap();
    assert_eq!(fetch_rejected.status(), 401);
    assert!(fetch_rejected.headers().get("www-authenticate").is_none());

    let accepted = server
        .client
        .post(format!("{}/api/pair", server.base))
        .header("authorization", auth("opencode", "secret"))
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), 200);
}

#[tokio::test]
async fn policy_deny_refuses_pairing_connect_and_paired_tokens() {
    let deny = json!({
        "policies": [
            { "action": "experimental.server.pair", "resource": "*", "effect": "deny" }
        ]
    })
    .to_string();
    let server = start(Some("secret"), Some(&deny)).await;
    let message = "Blocked by configuration policy: remote access is turned off";

    let pair = server
        .client
        .post(format!("{}/api/pair", server.base))
        .header("authorization", auth("opencode", "secret"))
        .send()
        .await
        .unwrap();
    assert_eq!(pair.status(), 403);
    let pair_body: Value = pair.json().await.unwrap();
    assert_eq!(pair_body["_tag"], "ForbiddenError");
    assert_eq!(pair_body["message"], message);

    let connect = connect_token(&server, "code").await;
    assert_eq!(connect.status(), 403);
    let connect_body: Value = connect.json().await.unwrap();
    assert_eq!(connect_body["_tag"], "ForbiddenError");
    assert_eq!(connect_body["message"], message);

    let token = auth::issue_session(Some("secret")).expect("token");
    let paired = server
        .client
        .get(format!("{}/api/info", server.base))
        .header("authorization", auth("opencode", &token))
        .send()
        .await
        .unwrap();
    assert_eq!(paired.status(), 403);
    let paired_body: Value = paired.json().await.unwrap();
    assert_eq!(paired_body["_tag"], "ForbiddenError");
    assert_eq!(paired_body["message"], message);

    let local = server
        .client
        .get(format!("{}/api/info", server.base))
        .header("authorization", auth("opencode", "secret"))
        .send()
        .await
        .unwrap();
    assert_eq!(local.status(), 200);
}

#[tokio::test]
async fn pairing_without_password_issues_code_but_cannot_mint_a_session() {
    let server = start(None, None).await;
    let response = server
        .client
        .post(format!("{}/api/pair", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    let code = body["code"].as_str().expect("code");
    let redeemed = connect_token(&server, code).await;
    assert_eq!(redeemed.status(), 401);
}
