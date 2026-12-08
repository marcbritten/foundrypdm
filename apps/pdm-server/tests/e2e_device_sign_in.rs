//! End-to-end check of desktop client sign-in: start a request, see it in the portal, approve or
//! refuse it, collect the token once, then list and revoke that token.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE           (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN    any signed-in user's token (it approves the request)
//!
//! Run against a disposable server, never one people use: it signs in a new token for that user.

use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;

fn base() -> String {
    std::env::var("PDM_E2E_BASE").unwrap_or_else(|_| "http://127.0.0.1:8080".into())
}

fn admin_token() -> String {
    std::env::var("PDM_E2E_ADMIN_TOKEN").expect("PDM_E2E_ADMIN_TOKEN must be set")
}

/// One request. `token` is `None` for the public calls.
async fn send(
    c: &Client,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = c.request(method, format!("{}{path}", base()));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    if let Some(b) = body {
        req = req.json(&b);
    }
    let r = req.send().await.expect("request");
    let status = r.status();
    (status, r.json().await.unwrap_or(Value::Null))
}

fn client() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client")
}

/// Starts a request with the given client text and returns (device_code, user_code).
async fn start(c: &Client, client_text: &str) -> (String, String) {
    let (s, v) = send(
        c,
        Method::POST,
        "/auth/device/start",
        None,
        Some(json!({ "client": client_text })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "start: {v}");
    let device_code = v["device_code"].as_str().expect("device_code").to_string();
    let user_code = v["user_code"].as_str().expect("user_code").to_string();
    assert_eq!(user_code.len(), 9, "XXXX-XXXX: {user_code}");
    assert_eq!(&user_code[4..5], "-", "XXXX-XXXX: {user_code}");
    (device_code, user_code)
}

async fn poll(c: &Client, device_code: &str) -> (StatusCode, Value) {
    send(
        c,
        Method::POST,
        "/auth/device/token",
        None,
        Some(json!({ "device_code": device_code })),
    )
    .await
}

#[tokio::test]
#[ignore]
async fn e2e_device_sign_in_approve_collect_list_revoke() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();

    // The server says that it has device sign-in.
    let (s, v) = send(&c, Method::GET, "/capabilities", None, None).await;
    assert_eq!(s, StatusCode::OK, "capabilities: {v}");
    assert!(
        v["features"].as_array().is_some_and(|f| f.contains(&json!("device_sign_in"))),
        "device_sign_in is a feature: {v}"
    );

    let (device_code, user_code) = start(&c, "e2e test").await;

    // The portal shows the request to the signed-in user, with the client's text.
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/auth/device/{user_code}"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "show: {v}");
    assert_eq!(v["client"], json!("e2e test"), "{v}");

    // Nothing is approved yet.
    let (s, v) = poll(&c, &device_code).await;
    assert_eq!(s, StatusCode::CONFLICT, "pending: {v}");
    assert_eq!(v["error"]["reason"], json!("authorization_pending"), "{v}");

    // The user approves.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/auth/device/{user_code}/approve"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "approve: {v}");

    // The client collects the token, once.
    let (s, v) = poll(&c, &device_code).await;
    assert_eq!(s, StatusCode::OK, "collect: {v}");
    let token = v["token"].as_str().expect("token").to_string();
    assert!(v["user"]["id"].is_string(), "{v}");

    // The new token works.
    let (s, v) = send(&c, Method::GET, "/me", Some(&token), None).await;
    assert_eq!(s, StatusCode::OK, "me with the new token: {v}");

    // The token is listed under its name, and the request that lists it says it is the current one.
    let (s, v) = send(&c, Method::GET, "/me/tokens", Some(&token), None).await;
    assert_eq!(s, StatusCode::OK, "my tokens: {v}");
    let listed = v["tokens"]
        .as_array()
        .expect("tokens")
        .iter()
        .find(|t| t["name"] == json!("Device sign-in: e2e test"))
        .unwrap_or_else(|| panic!("the device token is listed: {v}"))
        .clone();
    let token_id = listed["id"].as_str().expect("token id").to_string();
    assert_eq!(v["current"], json!(token_id), "{v}");
    assert_eq!(listed["kind"], json!("api"), "a device sign-in makes an access token: {v}");
    assert!(
        listed.get("token_hash").is_none() && listed.get("token").is_none(),
        "no token value is listed: {v}"
    );

    // A second collect finds nothing: the request was used.
    let (s, v) = poll(&c, &device_code).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "second collect: {v}");
    assert_eq!(v["error"]["reason"], json!("expired"), "{v}");

    // The user revokes the token from its own sign-in. Then the token no longer works.
    let (s, v) = send(
        &c,
        Method::DELETE,
        &format!("/me/tokens/{token_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "revoke: {v}");
    let (s, v) = send(&c, Method::GET, "/me", Some(&token), None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "revoked token: {v}");
}

#[tokio::test]
#[ignore]
async fn e2e_device_sign_in_refused_in_the_portal() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();

    let (device_code, user_code) = start(&c, "e2e refused").await;
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/auth/device/{user_code}/deny"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "deny: {v}");

    let (s, v) = poll(&c, &device_code).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "refused: {v}");
}
