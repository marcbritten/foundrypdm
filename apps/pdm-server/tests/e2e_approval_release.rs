//! End-to-end check that an approved release keeps its version, label and note, and that the
//! decision and the release succeed or fail together.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE   (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!
//! Run against a disposable server, never one people use: it turns the organization's release
//! approval on and off and creates users, a project, items and revisions.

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

/// A new editor of the admin's organization, and a token for them.
async fn editor(c: &Client, key: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/users",
        &admin_token(),
        Some(json!({ "email": format!("editor-{key}@test.invalid"), "role": "editor" })),
    )
    .await;
    assert!(s.is_success(), "create editor: {s}");
    let id = v["user"]["id"].as_str().expect("user id").to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/users/{id}/tokens"),
        &admin_token(),
        Some(json!({ "name": "e2e-approval-release" })),
    )
    .await;
    assert!(s.is_success(), "token for editor: {s}");
    v["token"].as_str().expect("token").to_string()
}

async fn new_item(c: &Client, token: &str, project: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/projects/{project}/items"),
        token,
        Some(json!({ "description": "approval release test" })),
    )
    .await;
    assert!(s.is_success(), "create item: {s}");
    v["item"]["id"].as_str().unwrap().to_string()
}

/// Check in one new version on top of version `base` (`None` for the first); returns its id.
async fn check_in(c: &Client, token: &str, item: &str, base: Option<i64>) -> String {
    let (s, _) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        token,
        Some(json!({ "workstation": "e2e" })),
    )
    .await;
    assert!(s.is_success(), "checkout: {s}");
    let bytes = format!("approval release {item} {}", uuid::Uuid::new_v4());
    let (s, blob) = upload(c, token, bytes.into_bytes()).await;
    assert!(s.is_success(), "upload: {s}");
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkin"),
        token,
        Some(json!({
            "sha256": blob["blob"]["sha256"],
            "filename": format!("part-{item}.step"),
            "base_version": base,
        })),
    )
    .await;
    assert!(s.is_success(), "checkin: {s} {v}");
    let _ = send(
        c,
        Method::DELETE,
        &format!("/items/{item}/checkout"),
        token,
        None,
    )
    .await;
    v["version"]["id"].as_str().expect("version id").to_string()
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

async fn revisions(c: &Client, token: &str, item: &str) -> Vec<Value> {
    let (_, v) = send(
        c,
        Method::GET,
        &format!("/items/{item}/revisions"),
        token,
        None,
    )
    .await;
    v["revisions"].as_array().cloned().unwrap_or_default()
}

async fn lifecycle(c: &Client, token: &str, item: &str) -> Value {
    let (_, d) = send(c, Method::GET, &format!("/items/{item}"), token, None).await;
    d["item"]["lifecycle_state"].clone()
}

async fn request_status(c: &Client, token: &str, item: &str) -> Vec<Value> {
    let (_, v) = send(c, Method::GET, "/approvals?limit=200", token, None).await;
    v["approvals"]
        .as_array()
        .expect("approvals")
        .iter()
        .filter(|a| a["item_id"] == json!(item))
        .map(|a| a["status"].clone())
        .collect()
}

#[tokio::test]
#[ignore]
async fn e2e_approved_releases_keep_what_was_asked_and_fail_as_one_step() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = uuid::Uuid::new_v4().to_string();
    let ed = editor(&c, &key).await;
    let (s, v) = send(
        &c,
        Method::POST,
        "/projects",
        &ed,
        Some(json!({ "name": format!("approval-release-{key}") })),
    )
    .await;
    assert!(s.is_success(), "editor creates a project: {s}");
    let project = v["project"]["id"].as_str().unwrap().to_string();
    let (_, v) = send(&c, Method::GET, "/settings/release-approval", &admin, None).await;
    let started_on = v["require_approval_on_release"] == json!(true);

    // Without approval: a release names the version it means, and a stale one is refused.
    gate(&c, false).await;
    let item = new_item(&c, &ed, &project).await;
    let v1 = check_in(&c, &ed, &item, None).await;
    check_in(&c, &ed, &item, Some(1)).await;
    let (stale, _) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/release"),
        &ed,
        Some(json!({ "version_id": v1, "label": "A" })),
    )
    .await;
    let stale_revisions = revisions(&c, &ed, &item).await.len();

    // With approval: the request keeps v1, label R1 and its note, though v2 arrives first.
    gate(&c, true).await;
    let asked = new_item(&c, &ed, &project).await;
    let v1 = check_in(&c, &ed, &asked, None).await;
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{asked}/release"),
        &ed,
        Some(json!({ "version_id": v1, "label": "R1", "note": "asked note" })),
    )
    .await;
    assert!(s.is_success(), "gated release: {s} {v}");
    let request = v["approval_request"]["id"].as_str().unwrap().to_string();
    check_in(&c, &ed, &asked, Some(1)).await;
    let (approved, answer) = send(
        &c,
        Method::POST,
        &format!("/approvals/{request}/decide"),
        &admin,
        Some(json!({ "decision": "approve", "note": "approver note" })),
    )
    .await;
    let kept = revisions(&c, &ed, &asked).await;
    // The label is checked when the release is asked for.
    let (taken, _) = send(
        &c,
        Method::POST,
        &format!("/items/{asked}/release"),
        &ed,
        Some(json!({ "label": "R1" })),
    )
    .await;

    // A request for an item with no file: approving fails and stores nothing.
    let empty = new_item(&c, &ed, &project).await;
    let (s, v) = send(
        &c,
        Method::POST,
        "/approvals",
        &ed,
        Some(json!({ "item_id": empty })),
    )
    .await;
    assert!(s.is_success(), "request for an empty item: {s}");
    let request = v["approval_request"]["id"].as_str().unwrap().to_string();
    let (failed, _) = send(
        &c,
        Method::POST,
        &format!("/approvals/{request}/decide"),
        &admin,
        Some(json!({ "decision": "approve" })),
    )
    .await;
    let after_failure = request_status(&c, &ed, &empty).await;
    let (rejected, _) = send(
        &c,
        Method::POST,
        &format!("/approvals/{request}/decide"),
        &admin,
        Some(json!({ "decision": "reject" })),
    )
    .await;
    let after_reject = request_status(&c, &ed, &empty).await;
    gate(&c, started_on).await;

    assert_eq!(stale, StatusCode::CONFLICT, "a stale version was released");
    assert_eq!(stale_revisions, 0, "a refused release made a revision");
    assert!(approved.is_success(), "approve: {approved} {answer}");
    assert_eq!(answer["item"]["lifecycle_state"], json!("released"));
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0]["label"], json!("R1"));
    assert_eq!(kept[0]["version_id"], json!(v1));
    assert_eq!(kept[0]["release_note"], json!("asked note"));
    assert_eq!(taken, StatusCode::CONFLICT, "a taken label was accepted");
    assert_eq!(lifecycle(&c, &ed, &asked).await, json!("released"));
    assert_eq!(failed, StatusCode::NOT_FOUND, "approve of an empty item");
    assert_eq!(after_failure, vec![json!("pending")], "failed approve left");
    assert!(
        rejected.is_success(),
        "reject after a failed approve: {rejected}"
    );
    assert_eq!(after_reject, vec![json!("reject")]);
}
