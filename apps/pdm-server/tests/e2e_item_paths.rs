//! End-to-end check of the project path routes: `GET /items/by-path`, `POST /items/by-path` and
//! `GET /items/paths`.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE              (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN       an admin of the organization
//!
//! Every name carries a unique suffix, so the test can run twice on one server. It creates
//! projects, folders, items and users: run it against a disposable server.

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

async fn send(c: &Client, token: &str, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = c.request(method, format!("{}{path}", base())).bearer_auth(token);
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
async fn e2e_item_paths_lookup_add_and_list() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = Client::builder().timeout(Duration::from_secs(30)).build().expect("client");
    let admin = admin_token();
    let u = uuid::Uuid::new_v4().simple().to_string();

    // 1. A project for the paths.
    let (s, v) = send(&c, &admin, Method::POST, "/projects", Some(json!({ "name": format!("Paths-{u}") }))).await;
    assert!(s.is_success(), "create project: {s} {v}");
    let project_id = v["project"]["id"].as_str().expect("project id").to_string();
    let project_name = format!("Paths-{u}");

    // 2. Adding an item makes the two folders and the item. The same path in other case is taken.
    let (s, v) = send(
        &c,
        &admin,
        Method::POST,
        "/items/by-path",
        Some(json!({ "path": format!("{project_name}/Sub/Deep/Bracket.sc") })),
    )
    .await;
    assert!(s.is_success(), "add by path: {s} {v}");
    let item_id = v["item"]["id"].as_str().expect("item id").to_string();
    assert_eq!(v["path"], format!("{project_name}/Sub/Deep/Bracket.sc"), "{v}");
    assert!(v["head_version"].is_null(), "a new item has no version: {v}");
    assert!(v["head_blob"].is_null(), "a new item has no blob: {v}");
    assert!(!v["item"]["part_number"].as_str().unwrap_or("").is_empty(), "a part number: {v}");

    let (s, v) = send(
        &c,
        &admin,
        Method::POST,
        "/items/by-path",
        Some(json!({ "path": format!("paths-{u}/sub/deep/BRACKET.SC") })),
    )
    .await;
    assert_refused("the same path in other case", s, &v, StatusCode::CONFLICT, "path_taken");

    // 3. The lookup finds the item in other case, and the answer keeps the stored case.
    let (s, v) = send(
        &c,
        &admin,
        Method::GET,
        &format!("/items/by-path?path=paths-{u}/SUB/deep/bracket.sc"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "lookup by path: {v}");
    assert_eq!(v["path"], format!("{project_name}/Sub/Deep/Bracket.sc"), "{v}");
    assert!(v["head_version"].is_null(), "{v}");
    assert!(v["head_blob"].is_null(), "{v}");
    assert_eq!(v["item"]["id"], item_id, "{v}");
    let (s, v) = send(&c, &admin, Method::GET, &format!("/items/{item_id}"), None).await;
    assert_eq!(s, StatusCode::OK, "get item: {v}");
    assert_eq!(v["path"], format!("{project_name}/Sub/Deep/Bracket.sc"), "{v}");

    // 3b. An item with no path: the answer has the key `path`, and it is null.
    let (s, v) = send(
        &c,
        &admin,
        Method::POST,
        &format!("/projects/{project_id}/items"),
        Some(json!({ "description": "no path", "classification": "BE" })),
    )
    .await;
    assert!(s.is_success(), "create item without path: {s} {v}");
    let nopath_id = v["item"]["id"].as_str().expect("item id").to_string();
    let (s, v) = send(&c, &admin, Method::GET, &format!("/items/{nopath_id}"), None).await;
    assert_eq!(s, StatusCode::OK, "get item without path: {v}");
    assert!(v.as_object().unwrap().contains_key("path"), "{v}");
    assert!(v["path"].is_null(), "{v}");

    // 4. Refusals: no project, no item, one part, and a device name.
    let (s, v) = send(&c, &admin, Method::GET, &format!("/items/by-path?path=Nope-{u}/x.sc"), None).await;
    assert_refused("no project", s, &v, StatusCode::NOT_FOUND, "no_project");
    let (s, v) = send(
        &c,
        &admin,
        Method::GET,
        &format!("/items/by-path?path={project_name}/Sub/missing.sc"),
        None,
    )
    .await;
    assert_refused("no item", s, &v, StatusCode::NOT_FOUND, "no_item");
    let (s, v) = send(&c, &admin, Method::GET, &format!("/items/by-path?path={project_name}"), None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "one part: {v}");
    let (s, v) = send(
        &c,
        &admin,
        Method::POST,
        "/items/by-path",
        Some(json!({ "path": format!("{project_name}/CON/x.sc") })),
    )
    .await;
    assert_refused("device name", s, &v, StatusCode::BAD_REQUEST, "bad_name");

    // 5. A version on the item. The lookup then gives the head blob.
    let (s, v) = send(&c, &admin, Method::POST, &format!("/items/{item_id}/checkout"), Some(json!({ "workstation": "e2e" }))).await;
    assert!(s.is_success(), "checkout: {s} {v}");
    let sha = upload(&c, &admin, b"bracket design").await;
    let (s, v) = send(
        &c,
        &admin,
        Method::POST,
        &format!("/items/{item_id}/checkin"),
        Some(json!({ "sha256": sha, "filename": "Bracket.sc", "commit_message": "e2e" })),
    )
    .await;
    assert!(s.is_success(), "checkin: {s} {v}");
    let (s, v) = send(
        &c,
        &admin,
        Method::GET,
        &format!("/items/by-path?path=paths-{u}/sub/deep/bracket.sc"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "lookup after checkin: {v}");
    assert!(!v["head_version"].is_null(), "a head version: {v}");
    assert_eq!(v["head_blob"]["sha256"], sha, "{v}");

    // 6. The list has the item with its path and its head version.
    let row = find_row(&c, &admin, &item_id).await.expect("the item is in the list");
    assert_eq!(row["path"], format!("{project_name}/Sub/Deep/Bracket.sc"), "{row}");
    let head = &row["head"];
    assert!(head["version"].as_i64().is_some(), "{row}");
    assert_eq!(head["sha256"], sha, "{row}");
    assert_eq!(head["size_bytes"], b"bracket design".len() as i64, "{row}");
    assert!(head["seq"].as_i64().is_some(), "{row}");
    assert!(head["committed_at"].is_string(), "{row}");
    assert!(head["author_name"].is_string(), "{row}");
    assert!(row["lock"].is_null(), "the check-in ended the lease: {row}");

    // The row head is the same object as head_version in GET /items/{id}, without measurements.
    // Background jobs can fill the thumbnail and derived fields between the two reads, so those
    // fields are not compared.
    assert!(head.get("measurements").is_none(), "{row}");
    let (s, item) = send(&c, &admin, Method::GET, &format!("/items/{item_id}"), None).await;
    assert_eq!(s, StatusCode::OK, "get item: {item}");
    let head_version = &item["head_version"];
    let head_keys: Vec<String> = sorted_keys(head_version).into_iter().filter(|k| k != "measurements").collect();
    assert_eq!(sorted_keys(head), head_keys, "{row}");
    for (key, value) in head_version.as_object().expect("head_version object") {
        if key == "measurements" || key.starts_with("thumbnail_") || key.starts_with("derived_") {
            continue;
        }
        assert_eq!(&head[key], value, "head field {key}");
    }

    // 6b. A checkout shows the holder and the workstation in the row lock.
    let (s, v) = send(&c, &admin, Method::POST, &format!("/items/{item_id}/checkout"), Some(json!({ "workstation": "e2e-lock" }))).await;
    assert!(s.is_success(), "checkout for the lock: {s} {v}");
    let row = find_row(&c, &admin, &item_id).await.expect("the item is in the list");
    assert_eq!(
        sorted_keys(&row["lock"]),
        ["acquired_at", "display_name", "email", "lease_expires_at", "user_id", "workstation"],
        "{row}"
    );
    assert_eq!(row["lock"]["workstation"], "e2e-lock", "{row}");
    for key in ["user_id", "email", "acquired_at", "lease_expires_at"] {
        assert!(row["lock"][key].is_string(), "lock {key}: {row}");
    }
    let (s, v) = send(&c, &admin, Method::DELETE, &format!("/items/{item_id}/checkout"), None).await;
    assert!(s.is_success(), "undo the checkout: {s} {v}");

    // 7. A viewer reads the paths and is refused the add.
    let (_, viewer) = user_with_role(&c, &u, "viewer").await;
    let (s, v) = send(&c, &viewer, Method::GET, &format!("/items/by-path?path=paths-{u}/sub/deep/bracket.sc"), None).await;
    assert_eq!(s, StatusCode::OK, "viewer lookup: {v}");
    let (s, v) = send(&c, &viewer, Method::GET, &format!("/items/{item_id}"), None).await;
    assert_eq!(s, StatusCode::OK, "viewer get item: {v}");
    assert_eq!(v["path"], format!("{project_name}/Sub/Deep/Bracket.sc"), "{v}");
    let (s, v) = send(&c, &viewer, Method::GET, "/items/paths?limit=5", None).await;
    assert_eq!(s, StatusCode::OK, "viewer list: {v}");
    let (s, v) = send(
        &c,
        &viewer,
        Method::POST,
        "/items/by-path",
        Some(json!({ "path": format!("{project_name}/Viewer/x.sc") })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "viewer add: {v}");
}

/// The keys of a JSON object, sorted.
fn sorted_keys(v: &Value) -> Vec<String> {
    let mut keys: Vec<String> = v.as_object().expect("object").keys().cloned().collect();
    keys.sort();
    keys
}

/// The row of one item in `GET /items/paths`, found by paging through the list. `None` when the
/// item is not in it.
async fn find_row(c: &Client, token: &str, item_id: &str) -> Option<Value> {
    let mut offset = 0;
    loop {
        let (s, v) = send(c, token, Method::GET, &format!("/items/paths?limit=2000&offset={offset}"), None).await;
        assert_eq!(s, StatusCode::OK, "list: {v}");
        let rows = v["items"].as_array().cloned().unwrap_or_default();
        if let Some(row) = rows.iter().find(|r| r["item_id"] == item_id) {
            return Some(row.clone());
        }
        if rows.is_empty() || offset + rows.len() as i64 >= v["total"].as_i64().unwrap_or(0) {
            return None;
        }
        offset += rows.len() as i64;
    }
}

/// A new user of one role in the admin's organization, with a token. Returns the user id and the token.
async fn user_with_role(c: &Client, key: &str, role: &str) -> (String, String) {
    let admin = admin_token();
    let (s, v) = send(
        c,
        &admin,
        Method::POST,
        "/users",
        Some(json!({ "email": format!("{role}-{key}@test.invalid"), "role": role })),
    )
    .await;
    assert!(s.is_success(), "create {role}: {s} {v}");
    let id = v["user"]["id"].as_str().expect("user id").to_string();
    let (s, v) = send(
        c,
        &admin,
        Method::POST,
        &format!("/users/{id}/tokens"),
        Some(json!({ "name": "e2e-paths" })),
    )
    .await;
    assert!(s.is_success(), "token for {role}: {s} {v}");
    (id, v["token"].as_str().expect("token").to_string())
}

/// Upload bytes to the blob store and return the SHA-256 of the blob.
async fn upload(c: &Client, token: &str, data: &[u8]) -> String {
    let r = c
        .put(format!("{}/blobs", base()))
        .bearer_auth(token)
        .header("Content-Type", "application/octet-stream")
        .body(data.to_vec())
        .send()
        .await
        .expect("PUT /blobs");
    assert!(r.status().is_success(), "PUT /blobs: {}", r.status());
    let v: Value = r.json().await.expect("blob JSON");
    let sha = v["blob"]["sha256"].as_str().expect("sha256").to_string();
    let expected = format!("{:x}", Sha256::digest(data));
    assert_eq!(sha, expected, "blob hash");
    sha
}
