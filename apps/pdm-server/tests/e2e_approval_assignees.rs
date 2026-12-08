//! End-to-end check that approval requests name only active users of the caller's organization.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE   (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!   PDM_E2E_OTHER_ORG_TOKEN  (a user of a second organization; the test skips without it)
//!
//! Run against a disposable server, never one people use: it creates users, a project and
//! items, deactivates a user, and turns the organization's release approval on and off.

use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;

fn base() -> String {
    std::env::var("PDM_E2E_BASE").unwrap_or_else(|_| "http://127.0.0.1:8080".into())
}

fn admin_token() -> String {
    std::env::var("PDM_E2E_ADMIN_TOKEN").expect("PDM_E2E_ADMIN_TOKEN must be set")
}

fn client() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client")
}

/// Send a request; returns the status and the JSON body (`Null` when there is none).
async fn send(
    c: &Client,
    method: Method,
    path: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = c
        .request(method, format!("{}{path}", base()))
        .bearer_auth(token);
    if let Some(b) = body {
        req = req.json(&b);
    }
    let r = req.send().await.expect("request");
    let status = r.status();
    let body = r.json().await.unwrap_or(Value::Null);
    (status, body)
}

async fn upload(c: &Client, token: &str, bytes: Vec<u8>) -> (StatusCode, Value) {
    let r = c
        .put(format!("{}/blobs", base()))
        .bearer_auth(token)
        .header("Content-Type", "application/octet-stream")
        .body(bytes)
        .send()
        .await
        .expect("PUT /blobs");
    let status = r.status();
    (status, r.json().await.unwrap_or(Value::Null))
}

/// A new user of the admin's organization with the given role, and a token for them.
async fn user_with_role(c: &Client, key: &str, role: &str) -> (String, String) {
    let (s, v) = send(
        c,
        Method::POST,
        "/users",
        &admin_token(),
        Some(json!({ "email": format!("{role}-{key}@test.invalid"), "role": role })),
    )
    .await;
    assert!(s.is_success(), "create {role}: {s}");
    let id = v["user"]["id"].as_str().expect("user id").to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/users/{id}/tokens"),
        &admin_token(),
        Some(json!({ "name": "e2e-assignees" })),
    )
    .await;
    assert!(s.is_success(), "token for {role}: {s}");
    (id, v["token"].as_str().expect("token").to_string())
}

/// A new item in `project` with one checked-in version.
async fn item_with_version(c: &Client, token: &str, project: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/projects/{project}/items"),
        token,
        Some(json!({ "description": "assignee test" })),
    )
    .await;
    assert!(s.is_success(), "create item: {s}");
    let item = v["item"]["id"].as_str().unwrap().to_string();
    let (s, _) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        token,
        Some(json!({ "workstation": "e2e" })),
    )
    .await;
    assert!(s.is_success(), "checkout: {s}");
    let (s, blob) = upload(c, token, format!("assignee test {item}").into_bytes()).await;
    assert!(s.is_success(), "upload: {s}");
    let (s, _) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkin"),
        token,
        Some(json!({ "sha256": blob["blob"]["sha256"], "filename": format!("part-{item}.step") })),
    )
    .await;
    assert!(s.is_success(), "checkin: {s}");
    let _ = send(
        c,
        Method::DELETE,
        &format!("/items/{item}/checkout"),
        token,
        None,
    )
    .await;
    item
}

async fn gate(c: &Client, on: bool) {
    let (s, _) = send(
        c,
        Method::PUT,
        "/settings/release-approval",
        &admin_token(),
        Some(json!({ "require_approval_on_release": on })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "set release approval to {on}");
}

async fn lifecycle(c: &Client, token: &str, item: &str) -> Value {
    let (_, d) = send(c, Method::GET, &format!("/items/{item}"), token, None).await;
    d["item"]["lifecycle_state"].clone()
}

#[tokio::test]
#[ignore]
async fn e2e_approvals_name_only_active_users_of_this_organization() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let Ok(other) = std::env::var("PDM_E2E_OTHER_ORG_TOKEN") else {
        eprintln!("PDM_E2E_OTHER_ORG_TOKEN not set; skipping");
        return;
    };
    let c = client();
    let admin = admin_token();
    let key = uuid::Uuid::new_v4().to_string();
    let (_, editor) = user_with_role(&c, &key, "editor").await;
    let (viewer_id, _) = user_with_role(&c, &key, "viewer").await;
    let (gone_id, _) = user_with_role(&c, &format!("gone-{key}"), "editor").await;
    let (s, _) = send(
        &c,
        Method::PUT,
        &format!("/users/{gone_id}"),
        &admin,
        Some(json!({ "active": false })),
    )
    .await;
    assert!(s.is_success(), "deactivate a user: {s}");
    let (s, me) = send(&c, Method::GET, "/me", &other, None).await;
    assert_eq!(s, StatusCode::OK, "other organization's /me");
    let other_id = me["user"]["id"]
        .as_str()
        .expect("other user id")
        .to_string();

    let (s, v) = send(
        &c,
        Method::POST,
        "/projects",
        &editor,
        Some(json!({ "name": format!("assignees-{key}") })),
    )
    .await;
    assert!(s.is_success(), "editor creates a project: {s}");
    let project = v["project"]["id"].as_str().unwrap().to_string();
    let item = item_with_version(&c, &editor, &project).await;

    // Another organization's user, a deactivated user and an unknown id: one refusal, nothing stored.
    let mut refusals = Vec::new();
    for id in [
        other_id.clone(),
        gone_id.clone(),
        uuid::Uuid::new_v4().to_string(),
    ] {
        let (s, v) = send(
            &c,
            Method::POST,
            "/approvals",
            &editor,
            Some(json!({ "item_id": item, "assignee_ids": [id] })),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "assignee {id} accepted: {v}");
        let text = v["error"]["message"].as_str().unwrap_or_default();
        refusals.push(text.replace(&id, "<id>"));
    }
    assert!(refusals.windows(2).all(|w| w[0] == w[1]), "{refusals:?}");
    let (_, v) = send(
        &c,
        Method::GET,
        "/approvals?status=pending&limit=200",
        &editor,
        None,
    )
    .await;
    let stored = v["approvals"]
        .as_array()
        .expect("approvals")
        .iter()
        .filter(|a| a["item_id"] == json!(item))
        .count();
    assert_eq!(stored, 0, "a refused request was stored");

    // An active viewer of the organization may be named (and may decide, as before).
    let (s, v) = send(
        &c,
        Method::POST,
        "/approvals",
        &editor,
        Some(json!({ "item_id": item, "assignee_ids": [viewer_id] })),
    )
    .await;
    assert!(s.is_success(), "name an active viewer: {s} {v}");
    assert_eq!(v["approval_request"]["assignees"], json!([viewer_id]));

    // The same rule holds for a release that needs approval.
    let (_, v) = send(&c, Method::GET, "/settings/release-approval", &admin, None).await;
    let started_on = v["require_approval_on_release"] == json!(true);
    gate(&c, true).await;
    let item2 = item_with_version(&c, &editor, &project).await;
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{item2}/release"),
        &editor,
        Some(json!({ "assignee_ids": [other_id] })),
    )
    .await;
    let refused = s == StatusCode::BAD_REQUEST;
    let state = lifecycle(&c, &editor, &item2).await;
    // With no names, the request goes to the active editors and admins only.
    let item3 = item_with_version(&c, &editor, &project).await;
    let (s3, v3) = send(
        &c,
        Method::POST,
        &format!("/items/{item3}/release"),
        &editor,
        Some(json!({})),
    )
    .await;
    gate(&c, started_on).await;
    assert!(refused, "gated release named another org's user: {s} {v}");
    assert_eq!(state, json!("wip"), "a refused release changed the item");
    assert!(s3.is_success(), "gated release with no names: {s3} {v3}");
    let named = v3["approval_request"]["assignees"]
        .as_array()
        .expect("assignees")
        .clone();
    assert!(!named.contains(&json!(gone_id)), "deactivated editor named");
    assert!(!named.is_empty(), "no reviewers named");
}
