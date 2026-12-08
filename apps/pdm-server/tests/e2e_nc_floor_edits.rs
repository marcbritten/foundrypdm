//! End-to-end floor-edit log test for NC programs.
//!
//! Requires: PDM_E2E=1, PDM_E2E_BASE (default http://127.0.0.1:8080), PDM_E2E_ADMIN_TOKEN.
//!
//! Creates a viewer, then walks one released NC program through the floor-edit rules: the viewer
//! pulls the file, then reports an edit against the pulled digest. A resent report is a duplicate,
//! a digest that was never pulled answers 422, a viewer cannot read the log, and an editor reads
//! the rows as sent.

use reqwest::{Client, Method, StatusCode};
use serde_json::{json, Value};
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

/// Send one JSON request. Returns the status and the JSON body (Null when there is none).
async fn send(
    client: &Client,
    token: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = client
        .request(method, format!("{}{}", base(), path))
        .bearer_auth(token);
    if let Some(b) = body {
        req = req.json(&b);
    }
    let r = req.send().await.expect("request");
    let status = r.status();
    let value = r.json().await.unwrap_or(Value::Null);
    (status, value)
}

/// A GET of the G-code file. Returns the status and the body.
async fn fetch_file(client: &Client, token: &str, path: &str) -> (StatusCode, Vec<u8>) {
    let r = client
        .get(format!("{}{}", base(), path))
        .bearer_auth(token)
        .send()
        .await
        .expect("file request");
    let status = r.status();
    let bytes = r.bytes().await.expect("file bytes").to_vec();
    (status, bytes)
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
    let body: Value = r.json().await.expect("blob json");
    body["blob"]["sha256"].as_str().unwrap().to_string()
}

async fn post_ok(client: &Client, path: &str, body: Value) -> Value {
    let (status, value) = send(client, &admin_token(), Method::POST, path, Some(body)).await;
    assert!(status.is_success(), "POST {path}: {status} {value}");
    value
}

/// A floor-edit report with a fixed id, for any program. The lines and counts are fixed too.
fn fixed_report(id: &str, sha: &str, after: &str, noticed_at: i64) -> Value {
    json!({
        "id": id,
        "sha256_before": sha,
        "sha256_after": after,
        "size_after": 22,
        "lines": [{ "at": 3, "op": "+", "text": "G0 X5 Y0" }],
        "lines_added": 1,
        "lines_removed": 0,
        "noticed_at": noticed_at
    })
}

/// A new viewer of the admin's organization, and a token for them. Returns (user id, token).
async fn viewer(client: &Client, run: u32) -> (String, String) {
    let admin = admin_token();
    let (s, v) = send(
        client,
        &admin,
        Method::POST,
        "/users",
        Some(json!({ "email": format!("viewer-floor-{run}@test.invalid"), "role": "viewer" })),
    )
    .await;
    assert!(s.is_success(), "create viewer: {s} {v}");
    let id = v["user"]["id"].as_str().expect("user id").to_string();
    let (s, v) = send(
        client,
        &admin,
        Method::POST,
        &format!("/users/{id}/tokens"),
        Some(json!({ "name": "e2e-nc-floor-edits" })),
    )
    .await;
    assert!(s.is_success(), "token for viewer: {s} {v}");
    (id, v["token"].as_str().expect("token").to_string())
}

#[tokio::test]
#[ignore]
async fn e2e_nc_floor_edits() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let client = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    let run = std::process::id();
    let admin = admin_token();

    // 1. A part, a G-code file, and a released program with that file.
    let project = post_ok(
        &client,
        "/projects",
        json!({ "name": format!("nc-floor-e2e-{run}"), "description": "NC floor-edit e2e" }),
    )
    .await;
    let project_id = project["project"]["id"].as_str().unwrap().to_string();
    let item = post_ok(
        &client,
        &format!("/projects/{project_id}/items"),
        json!({ "description": "NC floor-edit bracket", "classification": "BE" }),
    )
    .await;
    let item_id = item["item"]["id"].as_str().unwrap().to_string();

    let gcode = b"G21\nG90\nG0 X0 Y0\nM30\n";
    let sha = put_blob(&client, gcode).await;
    assert_eq!(sha, sha256_hex(gcode));
    let nc = post_ok(
        &client,
        "/nc-programs",
        json!({ "item_id": item_id, "gcode_sha256": sha, "file_name": "floor 01.nc" }),
    )
    .await;
    let nc_id = nc["nc_program"]["id"].as_str().unwrap().to_string();
    post_ok(&client, &format!("/nc-programs/{nc_id}/release"), json!({ "note": "floor test" })).await;
    let file_path = format!("/nc-programs/{nc_id}/file");
    let edits_path = format!("/nc-programs/{nc_id}/floor-edits");

    // 2. The viewer pulls the file. That digest is now a pulled digest of the program.
    let (viewer_id, viewer_token) = viewer(&client, run).await;
    let (status, bytes) = fetch_file(&client, &viewer_token, &file_path).await;
    assert_eq!(status, StatusCode::OK, "viewer pull");
    assert_eq!(bytes, gcode, "the viewer gets the upload");

    // 3. The viewer reports an edit against the pulled digest.
    let after = sha256_hex(b"G21\nG90\nG0 X5 Y0\nM30\n");
    let noticed_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64;
    let edit_id = uuid::Uuid::new_v4().to_string();
    let report = json!({
        "id": edit_id,
        "sha256_before": sha,
        "sha256_after": after,
        "size_after": 22,
        "lines": [
            { "at": 3, "op": "-", "text": "G0 X0 Y0" },
            { "at": 3, "op": "+", "text": "G0 X5 Y0" }
        ],
        "lines_added": 1,
        "lines_removed": 1,
        "note": "moved the lead-in",
        "noticed_at": noticed_at
    });
    let (status, body) = send(&client, &viewer_token, Method::POST, &edits_path, Some(report.clone())).await;
    assert_eq!(status, StatusCode::OK, "floor edit: {body}");
    assert_eq!(body["duplicate"], false, "first report is new: {body}");
    assert_eq!(body["floor_edit"]["id"], edit_id.as_str());

    // 4. The same report again is a duplicate. The log still has one row.
    let (status, body) = send(&client, &viewer_token, Method::POST, &edits_path, Some(report)).await;
    assert_eq!(status, StatusCode::OK, "resent floor edit: {body}");
    assert_eq!(body["duplicate"], true, "a resent id is a duplicate: {body}");

    // 5. A digest that was never pulled for this program answers 422.
    let never = sha256_hex(b"never pulled for this program");
    let (status, body) = send(
        &client,
        &viewer_token,
        Method::POST,
        &edits_path,
        Some(json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "sha256_before": never,
            "sha256_after": after,
            "size_after": 1,
            "noticed_at": noticed_at
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "unpulled digest: {body}");

    // 6. A viewer cannot read the log. An editor reads one row, as sent.
    let (status, body) = send(&client, &viewer_token, Method::GET, &edits_path, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewer reads the log: {body}");
    let (status, body) = send(&client, &admin, Method::GET, &edits_path, None).await;
    assert_eq!(status, StatusCode::OK, "editor reads the log: {body}");
    let rows = body["floor_edits"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "one row after the resend: {body}");
    let row = &rows[0];
    assert_eq!(row["id"], edit_id.as_str());
    assert_eq!(row["sha256_before"], sha.as_str());
    assert_eq!(row["sha256_after"], after.as_str());
    assert_eq!(row["lines_added"], 1);
    assert_eq!(row["lines_removed"], 1);
    assert_eq!(row["note"], "moved the lead-in");
    assert_eq!(row["recorded_by"], viewer_id.as_str());
    assert!(row["recorded_by_name"].is_string(), "the recorder's name is set: {body}");
    let lines = row["lines"].as_array().expect("lines are stored");
    assert_eq!(lines.len(), 2, "both changed lines: {body}");
    assert_eq!(lines[0]["op"], "-");
    assert_eq!(lines[1]["op"], "+");
    assert_eq!(lines[1]["text"], "G0 X5 Y0");

    // 7. An unknown program answers 404.
    let (status, body) = send(
        &client,
        &admin,
        Method::GET,
        &format!("/nc-programs/{UNKNOWN_ID}/floor-edits"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown program: {body}");
    let (status, body) = send(
        &client,
        &viewer_token,
        Method::POST,
        &format!("/nc-programs/{UNKNOWN_ID}/floor-edits"),
        Some(json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "sha256_before": sha,
            "sha256_after": after,
            "size_after": 1,
            "noticed_at": noticed_at
        })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown program on POST: {body}");

    // 8. A second program of the organization, released and pulled by the viewer. The same
    // edit id sent for it answers 409 id_taken. The first program still answers the resend as
    // a duplicate, and its log keeps one row.
    let second = post_ok(
        &client,
        "/nc-programs",
        json!({ "item_id": item_id, "gcode_sha256": sha, "file_name": "floor 02.nc" }),
    )
    .await;
    let second_id = second["nc_program"]["id"].as_str().unwrap().to_string();
    post_ok(&client, &format!("/nc-programs/{second_id}/release"), json!({ "note": "floor test 2" })).await;
    let (status, _) = fetch_file(&client, &viewer_token, &format!("/nc-programs/{second_id}/file")).await;
    assert_eq!(status, StatusCode::OK, "viewer pulls the second program");
    let (status, body) = send(
        &client,
        &viewer_token,
        Method::POST,
        &format!("/nc-programs/{second_id}/floor-edits"),
        Some(fixed_report(&edit_id, &sha, &after, noticed_at)),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "the id belongs to another program: {body}");
    assert_eq!(body["error"]["reason"], "id_taken", "reason: {body}");
    let (status, body) = send(&client, &admin, Method::GET, &format!("/nc-programs/{second_id}/floor-edits"), None).await;
    assert_eq!(status, StatusCode::OK, "second program log: {body}");
    assert!(body["floor_edits"].as_array().unwrap().is_empty(), "nothing recorded for the second program: {body}");
    let (status, body) = send(&client, &viewer_token, Method::POST, &edits_path, Some(fixed_report(&edit_id, &sha, &after, noticed_at))).await;
    assert_eq!(status, StatusCode::OK, "resend to the first program: {body}");
    assert_eq!(body["duplicate"], true, "the first program still answers a resend: {body}");
    let (status, body) = send(&client, &admin, Method::GET, &edits_path, None).await;
    assert_eq!(status, StatusCode::OK, "first program log: {body}");
    assert_eq!(body["floor_edits"].as_array().unwrap().len(), 1, "one row on the first program: {body}");
    println!("NC floor-edit e2e: PASS");
}
