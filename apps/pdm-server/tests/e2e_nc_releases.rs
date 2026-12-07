//! End-to-end release log test for NC programs.
//!
//! Requires: PDM_E2E=1, PDM_E2E_BASE (default http://127.0.0.1:8080), PDM_E2E_ADMIN_TOKEN.
//!
//! Walks one NC program through the release log: release with a note, a second release
//! (refused), withdraw, a second withdraw (refused), a new design major version (the program is
//! outdated), a release that needs acknowledge, and a release with acknowledge. The history
//! must then list three events in order. Unknown ids give 404 on every route.

use reqwest::{Client, StatusCode};
use serde_json::json;
use std::time::Duration;

const UNKNOWN_ID: &str = "00000000-0000-0000-0000-000000000000";

fn base() -> String {
    std::env::var("PDM_E2E_BASE").unwrap_or_else(|_| "http://127.0.0.1:8080".into())
}
fn admin_token() -> String {
    std::env::var("PDM_E2E_ADMIN_TOKEN").expect("PDM_E2E_ADMIN_TOKEN must be set")
}
fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(data);
    hex::encode(h.finalize())
}

/// Send one request. Returns the status and the JSON body (Null when there is none).
async fn send(
    client: &Client,
    method: reqwest::Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let mut req = client
        .request(method, format!("{}{}", base(), path))
        .bearer_auth(admin_token());
    if let Some(b) = body {
        req = req.json(&b);
    }
    let r = req.send().await.expect("request");
    let status = r.status();
    let value = r.json().await.unwrap_or(serde_json::Value::Null);
    (status, value)
}

async fn post_ok(client: &Client, path: &str, body: serde_json::Value) -> serde_json::Value {
    let (status, value) = send(client, reqwest::Method::POST, path, Some(body)).await;
    assert!(status.is_success(), "POST {path}: {status} {value}");
    value
}

async fn put_blob(client: &Client, bytes: &[u8]) -> String {
    let r = client
        .put(format!("{}/blobs", base()))
        .bearer_auth(admin_token())
        .header("Content-Type", "application/octet-stream")
        .body(bytes.to_vec())
        .send()
        .await
        .expect("upload");
    let status = r.status();
    assert!(status.is_success(), "PUT /blobs: {status}");
    let body: serde_json::Value = r.json().await.expect("blob json");
    body["blob"]["sha256"].as_str().unwrap().to_string()
}

/// The reason a refused request names (`error.reason`), or "" when there is none.
fn reason(value: &serde_json::Value) -> &str {
    value["error"]["reason"].as_str().unwrap_or("")
}

#[tokio::test]
#[ignore]
async fn e2e_nc_release_log() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let client = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    let run = std::process::id();

    // 1. A part with one checked-in version, a machine and an NC program on that version.
    let project = post_ok(
        &client,
        "/projects",
        json!({ "name": format!("nc-release-e2e-{run}"), "description": "NC release log e2e" }),
    )
    .await;
    let project_id = project["project"]["id"].as_str().unwrap().to_string();
    let item = post_ok(
        &client,
        &format!("/projects/{project_id}/items"),
        json!({ "description": "NC release bracket", "classification": "BE" }),
    )
    .await;
    let item_id = item["item"]["id"].as_str().unwrap().to_string();

    let design_a = br#"{"format":"solvecraft/5","name":"nc-release-e2e","units":"mm","rev":"A"}"#;
    let design_b = br#"{"format":"solvecraft/5","name":"nc-release-e2e","units":"mm","rev":"B"}"#;
    assert_eq!(put_blob(&client, design_a).await, sha256_hex(design_a));
    assert_eq!(put_blob(&client, design_b).await, sha256_hex(design_b));
    post_ok(
        &client,
        &format!("/items/{item_id}/checkout"),
        json!({ "workstation": "nc-release-e2e" }),
    )
    .await;
    let v1 = post_ok(
        &client,
        &format!("/items/{item_id}/checkin"),
        json!({ "sha256": sha256_hex(design_a), "commit_message": "bracket rev A", "base_version": null, "filename": "bracket.solidcraft" }),
    )
    .await;
    let v1_id = v1["version"]["id"].as_str().unwrap().to_string();

    let machine = post_ok(
        &client,
        "/machines",
        json!({ "name": format!("Release cell {run}"), "kind": "cnc_mill", "manufacturer": "Haas", "model": "VF-2" }),
    )
    .await;
    let machine_id = machine["machine"]["id"].as_str().unwrap().to_string();
    let nc = post_ok(
        &client,
        "/nc-programs",
        json!({ "item_id": item_id, "file_version_id": v1_id, "machine_id": machine_id, "post_processor_version": "1.0" }),
    )
    .await;
    let nc_id = nc["nc_program"]["id"].as_str().unwrap().to_string();
    let release_path = format!("/nc-programs/{nc_id}/release");
    let withdraw_path = format!("/nc-programs/{nc_id}/withdraw");
    let releases_path = format!("/nc-programs/{nc_id}/releases");

    // 2. Release with a note. A second release is refused.
    let first = post_ok(&client, &release_path, json!({ "note": "checked on the shop floor" })).await;
    assert_eq!(first["nc_program"]["released"], true, "NC released");
    let (status, body) = send(&client, reqwest::Method::POST, &release_path, Some(json!({}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "second release: {body}");
    assert_eq!(reason(&body), "already_released");

    // The log lists one released event with the note.
    let (status, body) = send(&client, reqwest::Method::GET, &releases_path, None).await;
    assert_eq!(status, StatusCode::OK, "history: {body}");
    let events = body["releases"].as_array().unwrap();
    assert_eq!(events.len(), 1, "one event after the first release: {body}");
    assert_eq!(events[0]["action"], "released");
    assert_eq!(events[0]["note"], "checked on the shop floor");

    // 3. Withdraw. A second withdraw is refused.
    let withdrawn = post_ok(&client, &withdraw_path, json!({ "note": "re-check before the next run" })).await;
    assert_eq!(withdrawn["nc_program"]["released"], false, "NC withdrawn");
    let (status, body) = send(&client, reqwest::Method::POST, &withdraw_path, Some(json!({}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "second withdraw: {body}");
    assert_eq!(reason(&body), "not_released");

    // 4. A new design major version marks the program outdated. A release now needs acknowledge.
    post_ok(
        &client,
        &format!("/items/{item_id}/checkout"),
        json!({ "workstation": "nc-release-e2e" }),
    )
    .await;
    post_ok(
        &client,
        &format!("/items/{item_id}/checkin"),
        json!({ "sha256": sha256_hex(design_b), "commit_message": "bracket rev B", "base_version": 1, "filename": "bracket.solidcraft", "new_version": true }),
    )
    .await;
    let (status, body) = send(&client, reqwest::Method::POST, &release_path, Some(json!({ "note": "try" }))).await;
    assert_eq!(status, StatusCode::CONFLICT, "outdated release: {body}");
    assert_eq!(reason(&body), "needs_acknowledge");

    // 5. Release with acknowledge.
    let released = post_ok(
        &client,
        &release_path,
        json!({ "note": "released anyway", "acknowledge": true }),
    )
    .await;
    assert_eq!(released["nc_program"]["released"], true, "NC released with acknowledge");

    // 6. The history has three events, oldest first.
    let (status, body) = send(&client, reqwest::Method::GET, &releases_path, None).await;
    assert_eq!(status, StatusCode::OK, "history: {body}");
    let events = body["releases"].as_array().unwrap();
    let actions: Vec<&str> = events.iter().map(|e| e["action"].as_str().unwrap()).collect();
    assert_eq!(actions, ["released", "withdrawn", "released"], "event order: {body}");
    assert_eq!(events[1]["note"], "re-check before the next run");
    assert_eq!(events[2]["note"], "released anyway");
    assert!(events[2]["by_name"].is_string(), "events name the user: {body}");

    // 7. An unknown id gives 404 on every route.
    let unknown_release = format!("/nc-programs/{UNKNOWN_ID}/release");
    let unknown_withdraw = format!("/nc-programs/{UNKNOWN_ID}/withdraw");
    let unknown_history = format!("/nc-programs/{UNKNOWN_ID}/releases");
    for (method, path, body) in [
        (reqwest::Method::POST, unknown_release.as_str(), Some(json!({}))),
        (reqwest::Method::POST, unknown_withdraw.as_str(), Some(json!({}))),
        (reqwest::Method::GET, unknown_history.as_str(), None),
    ] {
        let (status, value) = send(&client, method, path, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {value}");
    }
    println!("NC release log e2e: PASS");
}
