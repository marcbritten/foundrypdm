//! End-to-end check of the name rules (migration 0051 and the checks in the API).
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE              (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN       an admin of the organization
//!
//! Every name carries a unique suffix, so the test can run twice on one server. It creates
//! projects, folders and items: run it against a disposable server.

use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::Duration;

fn base() -> String {
    std::env::var("PDM_E2E_BASE").unwrap_or_else(|_| "http://127.0.0.1:8080".into())
}

fn admin_token() -> String {
    std::env::var("PDM_E2E_ADMIN_TOKEN").expect("PDM_E2E_ADMIN_TOKEN must be set")
}

async fn send(
    c: &Client,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = c
        .request(method, format!("{}{path}", base()))
        .bearer_auth(admin_token());
    if let Some(b) = body {
        req = req.json(&b);
    }
    let r = req.send().await.expect("request");
    let status = r.status();
    (status, r.json().await.unwrap_or(Value::Null))
}

/// Assert the status and the `error.reason` of a refused request.
fn assert_refused(what: &str, status: StatusCode, body: &Value, code: StatusCode, reason: &str) {
    assert_eq!(status, code, "{what}: {body}");
    assert_eq!(body["error"]["reason"], reason, "{what}: {body}");
}

#[tokio::test]
#[ignore]
async fn e2e_name_rules_project_folder_and_file_names() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    let u = uuid::Uuid::new_v4().simple().to_string();

    // 1. Projects. Names that differ only by case are one name.
    let (s, v) = send(&c, Method::POST, "/projects", Some(json!({ "name": format!("Names-{u}") }))).await;
    assert!(s.is_success(), "create project: {s} {v}");
    let project_id = v["project"]["id"].as_str().expect("project id").to_string();

    let (s, v) = send(&c, Method::POST, "/projects", Some(json!({ "name": format!("names-{u}") }))).await;
    assert_refused("project differs by case", s, &v, StatusCode::CONFLICT, "name_taken");

    let (s, v) = send(&c, Method::POST, "/projects", Some(json!({ "name": format!("Bad:{u}") }))).await;
    assert_refused("project with a colon", s, &v, StatusCode::BAD_REQUEST, "bad_name");

    // A save that keeps the name works. A rename to a bad name is refused.
    let (s, v) = send(
        &c,
        Method::PATCH,
        &format!("/projects/{project_id}"),
        Some(json!({ "name": format!("Names-{u}"), "description": "same name" })),
    )
    .await;
    assert!(s.is_success(), "save with the same name: {s} {v}");
    let (s, v) = send(
        &c,
        Method::PATCH,
        &format!("/projects/{project_id}"),
        Some(json!({ "name": format!("Names-{u}."), "description": "" })),
    )
    .await;
    assert_refused("rename to a name with a trailing dot", s, &v, StatusCode::BAD_REQUEST, "bad_name");

    // 2. Folders in the project.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/projects/{project_id}/folders"),
        Some(json!({ "name": "Parts" })),
    )
    .await;
    assert!(s.is_success(), "create folder: {s} {v}");
    let parts_id = v["folder"]["id"].as_str().expect("folder id").to_string();

    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/projects/{project_id}/folders"),
        Some(json!({ "name": "parts", "parent_id": null })),
    )
    .await;
    assert_refused("folder differs by case", s, &v, StatusCode::CONFLICT, "name_taken");

    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/projects/{project_id}/folders"),
        Some(json!({ "name": "CON" })),
    )
    .await;
    assert_refused("folder CON", s, &v, StatusCode::BAD_REQUEST, "bad_name");

    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/projects/{project_id}/folders"),
        Some(json!({ "name": "Trail." })),
    )
    .await;
    assert_refused("folder with a trailing dot", s, &v, StatusCode::BAD_REQUEST, "bad_name");

    // 3. An item in "Parts" with the file "Bracket.sc".
    let bracket = make_item_with_file(&c, &project_id, &parts_id, "Bracket.sc").await;
    assert!(bracket.is_some(), "the first file should check in");

    // A second item with the same name, ignoring case, in the same folder.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/projects/{project_id}/items"),
        Some(json!({ "folder_id": parts_id, "description": "second", "classification": "BE" })),
    )
    .await;
    assert!(s.is_success(), "create second item: {s} {v}");
    let second_id = v["item"]["id"].as_str().expect("item id").to_string();
    let (s, v) = send(&c, Method::POST, &format!("/items/{second_id}/checkout"), Some(json!({ "workstation": "e2e" }))).await;
    assert!(s.is_success(), "checkout second item: {s} {v}");
    let sha = upload(&c, b"second design").await;
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{second_id}/checkin"),
        Some(json!({ "sha256": sha, "filename": "bracket.SC", "commit_message": "" })),
    )
    .await;
    assert_refused("file differs by case", s, &v, StatusCode::CONFLICT, "name_taken");

    // A folder named like the file, in the same folder.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/projects/{project_id}/folders"),
        Some(json!({ "name": "Bracket.sc", "parent_id": parts_id })),
    )
    .await;
    assert_refused("folder named like a file", s, &v, StatusCode::CONFLICT, "name_taken");

    // 4. The admin list answers with its three arrays.
    let (s, v) = send(&c, Method::GET, "/paths/problems", None).await;
    assert_eq!(s, StatusCode::OK, "GET /paths/problems: {v}");
    for key in ["projects", "folders", "items"] {
        assert!(v[key].is_array(), "{key} is not an array: {v}");
    }
}

/// A new item in a folder, with a file of this name checked in. Returns the item id.
async fn make_item_with_file(c: &Client, project_id: &str, folder_id: &str, filename: &str) -> Option<String> {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/projects/{project_id}/items"),
        Some(json!({ "folder_id": folder_id, "description": "first", "classification": "BE" })),
    )
    .await;
    assert!(s.is_success(), "create item: {s} {v}");
    let item_id = v["item"]["id"].as_str().expect("item id").to_string();
    let (s, v) = send(c, Method::POST, &format!("/items/{item_id}/checkout"), Some(json!({ "workstation": "e2e" }))).await;
    assert!(s.is_success(), "checkout: {s} {v}");
    let sha = upload(c, b"first design").await;
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item_id}/checkin"),
        Some(json!({ "sha256": sha, "filename": filename, "commit_message": "" })),
    )
    .await;
    assert!(s.is_success(), "checkin {filename}: {s} {v}");
    Some(item_id)
}

/// Upload bytes to the blob store and return the SHA-256 of the blob.
async fn upload(c: &Client, data: &[u8]) -> String {
    let r = c
        .put(format!("{}/blobs", base()))
        .bearer_auth(admin_token())
        .header("Content-Type", "application/octet-stream")
        .body(data.to_vec())
        .send()
        .await
        .expect("PUT /blobs");
    assert!(r.status().is_success(), "PUT /blobs: {}", r.status());
    let v: Value = r.json().await.expect("blob JSON");
    let sha = v["blob"]["sha256"].as_str().expect("sha256").to_string();
    // The upload's hash must match the bytes sent.
    let expected = format!("{:x}", Sha256::digest(data));
    assert_eq!(sha, expected, "blob hash");
    sha
}
