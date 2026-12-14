//! End-to-end check of revision order and labels: the latest revision is the one released last
//! (AA after Z), the server picks the next label, and a version gets one label.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE   (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!
//! Run against a disposable server, never one people use: it turns the organization's release
//! approval on and off and creates a user, a project, an item and revisions.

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

/// A new editor of the admin's organization, and a token for them.
async fn editor(c: &Client, key: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/users",
        &admin_token(),
        Some(json!({ "email": format!("rev-editor-{key}@test.invalid"), "role": "editor" })),
    )
    .await;
    assert!(s.is_success(), "create editor: {s}");
    let id = v["user"]["id"].as_str().expect("user id").to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/users/{id}/tokens"),
        &admin_token(),
        Some(json!({ "name": "e2e-revision-order" })),
    )
    .await;
    assert!(s.is_success(), "token for editor: {s}");
    v["token"].as_str().expect("token").to_string()
}

/// Check in one new version on top of version `base` (`None` for the first).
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
    let contents = format!("revision order {item} {}", uuid::Uuid::new_v4());
    let r = c
        .put(format!("{}/blobs", self::base()))
        .bearer_auth(token)
        .header("Content-Type", "application/octet-stream")
        .body(contents.clone())
        .send()
        .await
        .expect("PUT /blobs");
    assert!(r.status().is_success(), "upload: {}", r.status());
    let blob: Value = r.json().await.expect("blob");
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkin"),
        token,
        Some(json!({ "sha256": blob["blob"]["sha256"], "filename": format!("part-{item}.step"), "base_version": base })),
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
    contents
}

async fn revision_contents(
    c: &Client,
    token: &str,
    item: &str,
    label: &str,
) -> (StatusCode, String) {
    let response = c
        .get(format!("{}/items/{item}/revisions/{label}/blob", base()))
        .bearer_auth(token)
        .send()
        .await
        .expect("revision download");
    (
        response.status(),
        response.text().await.expect("revision contents"),
    )
}

async fn release(c: &Client, token: &str, item: &str, label: Option<&str>) -> (StatusCode, Value) {
    send(
        c,
        Method::POST,
        &format!("/items/{item}/release"),
        token,
        Some(json!({ "label": label })),
    )
    .await
}

async fn next_label(c: &Client, token: &str, item: &str) -> Value {
    let (s, v) = send(
        c,
        Method::GET,
        &format!("/items/{item}/revisions/next"),
        token,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "next label: {v}");
    v["label"].clone()
}

async fn labels(c: &Client, token: &str, item: &str) -> Vec<Value> {
    let (_, v) = send(
        c,
        Method::GET,
        &format!("/items/{item}/revisions"),
        token,
        None,
    )
    .await;
    v["revisions"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|r| r["label"].clone())
        .collect()
}

async fn latest_in_list(c: &Client, token: &str, project: &str, item: &str) -> Value {
    // The project's own item list: GET /items is org-wide and has no project filter, so a busy
    // organization would page this item off the first page.
    let (_, v) = send(
        c,
        Method::GET,
        &format!("/projects/{project}/items?limit=100"),
        token,
        None,
    )
    .await;
    v["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|i| i["id"] == json!(item))
        .map(|i| i["latest_revision"].clone())
        .unwrap_or(Value::Null)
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

#[tokio::test]
#[ignore]
async fn e2e_revisions_follow_release_order_and_one_label_per_version() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = uuid::Uuid::new_v4().to_string();
    let ed = editor(&c, &key).await;
    let (_, v) = send(&c, Method::GET, "/settings/release-approval", &admin, None).await;
    let started_on = v["require_approval_on_release"] == json!(true);
    gate(&c, false).await;
    let (s, v) = send(
        &c,
        Method::POST,
        "/projects",
        &ed,
        Some(json!({ "name": format!("revision-order-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s}");
    let project = v["project"]["id"].as_str().expect("project").to_string();
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/projects/{project}/items"),
        &ed,
        Some(json!({ "description": "revision order test" })),
    )
    .await;
    assert!(s.is_success(), "create item: {s}");
    let item = v["item"]["id"].as_str().expect("item").to_string();

    // v1 released as Z. The same version is not released again.
    let first_contents = check_in(&c, &ed, &item, None).await;
    let (_, history) = send(
        &c,
        Method::GET,
        &format!("/items/{item}/versions"),
        &admin,
        None,
    )
    .await;
    assert_eq!(history["versions"].as_array().expect("versions").len(), 1);
    assert_eq!(
        revision_contents(&c, &admin, &item, "Z").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(next_label(&c, &ed, &item).await, json!("A"));
    let (s, v) = release(&c, &ed, &item, Some("Z")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = release(&c, &ed, &item, Some("Y")).await;
    assert_eq!(s, StatusCode::CONFLICT, "a second label on v1: {v}");
    assert!(
        v.to_string()
            .contains("v1 is already released as revision Z"),
        "{v}"
    );
    assert_eq!(labels(&c, &ed, &item).await, vec![json!("Z")]);

    // AA follows Z, from the server, and the item list shows AA as the latest.
    assert_eq!(next_label(&c, &ed, &item).await, json!("AA"));
    let second_contents = check_in(&c, &ed, &item, Some(1)).await;
    let (_, history) = send(
        &c,
        Method::GET,
        &format!("/items/{item}/versions"),
        &admin,
        None,
    )
    .await;
    assert_eq!(history["versions"].as_array().expect("versions").len(), 2);
    let version_id = history["versions"][1]["id"].as_str().expect("v1 id");
    let history_download = c
        .get(format!("{}/versions/{version_id}/blob", base()))
        .bearer_auth(&admin)
        .send()
        .await
        .expect("history download");
    assert_eq!(history_download.status(), StatusCode::OK);
    assert_eq!(
        history_download.text().await.expect("historical contents"),
        first_contents
    );
    assert_eq!(
        revision_contents(&c, &admin, &item, "Z").await,
        (StatusCode::OK, first_contents)
    );
    let (s, v) = release(&c, &ed, &item, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["revision"]["label"], json!("AA"));
    assert_eq!(
        revision_contents(&c, &admin, &item, "AA").await,
        (StatusCode::OK, second_contents)
    );
    assert_eq!(latest_in_list(&c, &ed, &project, &item).await, json!("AA"));

    // A typed label is the latest. The next label follows it.
    check_in(&c, &ed, &item, Some(2)).await;
    let (s, v) = release(&c, &ed, &item, Some("Q")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(latest_in_list(&c, &ed, &project, &item).await, json!("Q"));
    assert_eq!(next_label(&c, &ed, &item).await, json!("R"));

    // With approval: the approved release gets the server's next label, and a released version
    // cannot be asked for again.
    gate(&c, true).await;
    let approved_contents = check_in(&c, &ed, &item, Some(3)).await;
    let (s, v) = release(&c, &ed, &item, None).await;
    assert!(s.is_success(), "gated release: {s} {v}");
    assert_eq!(
        revision_contents(&c, &admin, &item, "R").await.0,
        StatusCode::NOT_FOUND
    );
    let request = v["approval_request"]["id"]
        .as_str()
        .expect("request")
        .to_string();
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/approvals/{request}/decide"),
        &admin,
        Some(json!({ "decision": "approve", "note": "ok" })),
    )
    .await;
    assert!(s.is_success(), "approve: {s} {v}");
    assert_eq!(
        labels(&c, &ed, &item).await,
        vec![json!("Z"), json!("AA"), json!("Q"), json!("R")]
    );
    let (s, v) = release(&c, &ed, &item, Some("S")).await;
    assert_eq!(s, StatusCode::CONFLICT, "a request for a released v4: {v}");
    assert!(
        v.to_string()
            .contains("v4 is already released as revision R"),
        "{v}"
    );
    // One pending request per version.
    check_in(&c, &ed, &item, Some(4)).await;
    assert_eq!(
        revision_contents(&c, &admin, &item, "R").await,
        (StatusCode::OK, approved_contents)
    );
    let (s, v) = release(&c, &ed, &item, None).await;
    assert!(s.is_success(), "request for v5: {s} {v}");
    let (s, v) = release(&c, &ed, &item, Some("T")).await;
    assert_eq!(s, StatusCode::CONFLICT, "a second request for v5: {v}");
    assert!(
        v.to_string()
            .contains("already asks to release this version"),
        "{v}"
    );

    gate(&c, started_on).await;
}
