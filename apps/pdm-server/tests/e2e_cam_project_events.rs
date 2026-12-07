//! End-to-end test for CAM project events.
//!
//! Requires: PDM_E2E=1, PDM_E2E_BASE (default http://127.0.0.1:8080), PDM_E2E_ADMIN_TOKEN.
//!
//! Records a build of a CAM project with a post input, and a resent request returns the stored
//! event. The same id for a second project is refused with id_taken. A version of another item
//! and a wrong digest are refused with 422. The event list shows the build, not outdated. A new
//! major version of the part makes the build outdated. A refresh to that version moves the setup,
//! and the list then shows two events, newest first, and the new one is not outdated.

use reqwest::{Client, StatusCode};
use serde_json::json;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

/// A new item with one checked-in version. Returns the item id and the version id.
async fn checked_in_item(
    client: &Client,
    project_id: &str,
    description: &str,
    filename: &str,
    bytes: &[u8],
) -> (String, String) {
    let item = post_ok(
        client,
        &format!("/projects/{project_id}/items"),
        json!({ "description": description, "classification": "BE" }),
    )
    .await;
    let item_id = item["item"]["id"].as_str().unwrap().to_string();
    assert_eq!(put_blob(client, bytes).await, sha256_hex(bytes));
    post_ok(
        client,
        &format!("/items/{item_id}/checkout"),
        json!({ "workstation": "cam-events-e2e" }),
    )
    .await;
    let version = post_ok(
        client,
        &format!("/items/{item_id}/checkin"),
        json!({ "sha256": sha256_hex(bytes), "commit_message": "first", "base_version": null, "filename": filename }),
    )
    .await;
    (item_id, version["version"]["id"].as_str().unwrap().to_string())
}

/// The event with this id in the list of a project, or None.
async fn listed_event(client: &Client, project_id: &str, event_id: &str) -> Option<serde_json::Value> {
    let (status, body) = send(
        client,
        reqwest::Method::GET,
        &format!("/cam-projects/{project_id}/events"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list events: {body}");
    body["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == event_id)
        .cloned()
}

#[tokio::test]
#[ignore]
async fn e2e_cam_project_events() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let client = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    // A client id must be new on every run, so the run uses the clock.
    let run = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_nanos() as u64;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_secs() as i64;
    let event_id = format!("00000000-0000-4000-b000-{:012x}", run & 0xffff_ffff_ffff);
    let other_id = format!("00000000-0000-4000-b100-{:012x}", run & 0xffff_ffff_ffff);
    let refreshed_id = format!("00000000-0000-4000-b200-{:012x}", run & 0xffff_ffff_ffff);

    // 1. A part and a post, each with one checked-in version. A setup for the part on version 1.
    let project = post_ok(
        &client,
        "/projects",
        json!({ "name": format!("cam-events-e2e-{run}"), "description": "CAM project events e2e" }),
    )
    .await;
    let project_id = project["project"]["id"].as_str().unwrap().to_string();
    let design_a = br#"{"format":"solvecraft/5","name":"cam-events-e2e","units":"mm","rev":"A"}"#;
    let (part_id, part_v1) =
        checked_in_item(&client, &project_id, "CAM events part", "part.solidcraft", design_a).await;
    let post_bytes = b"; post revision A\n";
    let (post_id, post_v1) =
        checked_in_item(&client, &project_id, "CAM events post", "post.txt", post_bytes).await;
    let setup = post_ok(
        &client,
        "/mfg-setups",
        json!({ "item_id": part_id, "file_version_id": part_v1, "name": format!("CAM events setup {run}"), "wcs": "G54" }),
    )
    .await;
    let setup_id = setup["mfg_setup"]["id"].as_str().unwrap().to_string();

    // 2. A CAM project with its generator fields.
    let cam = post_ok(
        &client,
        "/cam-projects",
        json!({ "mfg_setup_id": setup_id, "name": format!("CAM events job {run}"), "source": "external", "generator": " CamCraft ", "generator_version": "0.30.0" }),
    )
    .await;
    let cam_id = cam["cam_project"]["id"].as_str().unwrap().to_string();
    assert_eq!(cam["cam_project"]["generator"], "CamCraft", "generator trimmed: {cam}");
    assert_eq!(cam["cam_project"]["generator_version"], "0.30.0");

    // 3. A built event with the post as an input → new.
    let built = json!({
        "id": event_id,
        "event": "built",
        "item_id": part_id,
        "file_version_id": part_v1,
        "sha256": sha256_hex(design_a),
        "inputs": [{ "role": "post", "item_id": post_id, "file_version_id": post_v1, "sha256": sha256_hex(post_bytes) }],
        "warnings": ["tool 3 is not in the library"],
        "happened_at": now - 60,
    });
    let first = post_ok(&client, &format!("/cam-projects/{cam_id}/events"), built.clone()).await;
    assert_eq!(first["duplicate"], false, "new event: {first}");
    assert_eq!(first["event"]["id"], event_id.as_str(), "client id kept: {first}");
    assert!(!first["event"]["by_user"].is_null(), "caller recorded: {first}");

    // 4. The same request again returns the stored event with duplicate true.
    let again = post_ok(&client, &format!("/cam-projects/{cam_id}/events"), built.clone()).await;
    assert_eq!(again["duplicate"], true, "resend is a duplicate: {again}");
    assert_eq!(again["event"]["id"], event_id.as_str());

    // 5. The same id for a second CAM project is refused with id_taken.
    let cam_b = post_ok(
        &client,
        "/cam-projects",
        json!({ "mfg_setup_id": setup_id, "name": format!("CAM events job B {run}") }),
    )
    .await;
    let cam_b_id = cam_b["cam_project"]["id"].as_str().unwrap().to_string();
    let (status, body) = send(
        &client,
        reqwest::Method::POST,
        &format!("/cam-projects/{cam_b_id}/events"),
        Some(built.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "id for another project: {body}");
    assert_eq!(reason(&body), "id_taken");

    // 6. A version of another item is refused with 422.
    let (status, body) = send(
        &client,
        reqwest::Method::POST,
        &format!("/cam-projects/{cam_id}/events"),
        Some(json!({
            "id": other_id, "event": "built", "item_id": post_id, "file_version_id": post_v1,
            "sha256": sha256_hex(post_bytes), "happened_at": now - 50,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "version of another item: {body}");

    // 7. A wrong digest is refused with 422.
    let (status, body) = send(
        &client,
        reqwest::Method::POST,
        &format!("/cam-projects/{cam_id}/events"),
        Some(json!({
            "id": other_id, "event": "built", "item_id": part_id, "file_version_id": part_v1,
            "sha256": "f".repeat(64), "happened_at": now - 50,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "wrong digest: {body}");

    // 8. The list shows the build, and it is not outdated.
    let listed = listed_event(&client, &cam_id, &event_id).await.expect("built event listed");
    assert_eq!(listed["outdated"], false, "built on the newest version: {listed}");

    // 9. A new major version of the part makes the build outdated.
    let design_b = br#"{"format":"solvecraft/5","name":"cam-events-e2e","units":"mm","rev":"B"}"#;
    assert_eq!(put_blob(&client, design_b).await, sha256_hex(design_b));
    post_ok(
        &client,
        &format!("/items/{part_id}/checkout"),
        json!({ "workstation": "cam-events-e2e" }),
    )
    .await;
    let part_v2 = post_ok(
        &client,
        &format!("/items/{part_id}/checkin"),
        json!({ "sha256": sha256_hex(design_b), "commit_message": "second", "base_version": 1, "filename": "part.solidcraft", "new_version": true }),
    )
    .await;
    let part_v2_id = part_v2["version"]["id"].as_str().unwrap().to_string();
    let listed = listed_event(&client, &cam_id, &event_id).await.expect("built event listed");
    assert_eq!(listed["outdated"], true, "a newer part version: {listed}");

    // 10. A refresh to the new version. The setup moves to it, and the list shows two events.
    let refreshed = post_ok(
        &client,
        &format!("/cam-projects/{cam_id}/events"),
        json!({
            "id": refreshed_id, "event": "refreshed", "item_id": part_id, "file_version_id": part_v2_id,
            "sha256": sha256_hex(design_b), "happened_at": now - 30,
        }),
    )
    .await;
    assert_eq!(refreshed["duplicate"], false, "refresh is new: {refreshed}");
    let (status, body) = send(&client, reqwest::Method::GET, "/mfg-setups", None).await;
    assert_eq!(status, StatusCode::OK, "list setups: {body}");
    let moved = body["mfg_setups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == setup_id.as_str())
        .expect("setup listed");
    assert_eq!(moved["file_version_id"], part_v2_id.as_str(), "setup on the new version: {moved}");

    let (status, body) = send(
        &client,
        reqwest::Method::GET,
        &format!("/cam-projects/{cam_id}/events"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list events: {body}");
    let events = body["events"].as_array().unwrap();
    assert_eq!(events.len(), 2, "two events: {body}");
    assert_eq!(events[0]["id"], refreshed_id.as_str(), "newest first: {body}");
    assert_eq!(events[0]["outdated"], false, "refresh is on the newest version: {body}");
    assert_eq!(events[1]["id"], event_id.as_str());

    // 11. An unknown project id gives 404.
    let (status, body) = send(
        &client,
        reqwest::Method::POST,
        &format!("/cam-projects/{UNKNOWN_ID}/events"),
        Some(json!({
            "id": format!("00000000-0000-4000-c000-{:012x}", run & 0xffff_ffff_ffff),
            "event": "built", "item_id": part_id, "file_version_id": part_v1,
            "sha256": sha256_hex(design_a), "happened_at": now,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown project: {body}");
    println!("CAM project events e2e: PASS");
}
