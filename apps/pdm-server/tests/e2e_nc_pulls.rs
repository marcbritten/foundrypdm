//! End-to-end shop-floor pull test for NC programs.
//!
//! Requires: PDM_E2E=1, PDM_E2E_BASE (default http://127.0.0.1:8080), PDM_E2E_ADMIN_TOKEN.
//!
//! Creates a viewer, then walks one NC program with a G-code file through the pull rules: the
//! file must be in the organization, a viewer sees and downloads only a released program, a GET
//! adds one pull row and a HEAD adds none, editors see the pull log, and a program with no file
//! answers 409.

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

/// A GET or HEAD of a file route. Returns the status, the digest and disposition headers, and the body.
async fn fetch_file(
    client: &Client,
    token: &str,
    method: Method,
    path: &str,
) -> (StatusCode, Option<String>, Option<String>, Vec<u8>) {
    let r = client
        .request(method, format!("{}{}", base(), path))
        .bearer_auth(token)
        .send()
        .await
        .expect("file request");
    let status = r.status();
    let digest = r
        .headers()
        .get("content-digest")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let disposition = r
        .headers()
        .get("content-disposition")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let bytes = r.bytes().await.expect("file bytes").to_vec();
    (status, digest, disposition, bytes)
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

/// A new viewer of the admin's organization, and a token for them. Returns (user id, token).
async fn viewer(client: &Client, run: u32) -> (String, String) {
    let admin = admin_token();
    let (s, v) = send(
        client,
        &admin,
        Method::POST,
        "/users",
        Some(json!({ "email": format!("viewer-pull-{run}@test.invalid"), "role": "viewer" })),
    )
    .await;
    assert!(s.is_success(), "create viewer: {s} {v}");
    let id = v["user"]["id"].as_str().expect("user id").to_string();
    let (s, v) = send(
        client,
        &admin,
        Method::POST,
        &format!("/users/{id}/tokens"),
        Some(json!({ "name": "e2e-nc-pulls" })),
    )
    .await;
    assert!(s.is_success(), "token for viewer: {s} {v}");
    (id, v["token"].as_str().expect("token").to_string())
}

#[tokio::test]
#[ignore]
async fn e2e_nc_pulls() {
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

    // 1. A part, and a G-code file that is not in the organization yet.
    let project = post_ok(
        &client,
        "/projects",
        json!({ "name": format!("nc-pull-e2e-{run}"), "description": "NC pull e2e" }),
    )
    .await;
    let project_id = project["project"]["id"].as_str().unwrap().to_string();
    let item = post_ok(
        &client,
        &format!("/projects/{project_id}/items"),
        json!({ "description": "NC pull bracket", "classification": "BE" }),
    )
    .await;
    let item_id = item["item"]["id"].as_str().unwrap().to_string();

    let gcode = b"G21\nG90\nG0 X0 Y0\nM30\n";
    // The create route does not check the digest. A digest with no upload has no file.
    let missing_sha = sha256_hex(b"no such file in this organization");
    let unknown = post_ok(
        &client,
        "/nc-programs",
        json!({ "item_id": item_id, "gcode_sha256": missing_sha, "file_name": "bracket.nc" }),
    )
    .await;
    let unknown_id = unknown["nc_program"]["id"].as_str().unwrap().to_string();
    let (status, _, _, _) = fetch_file(
        &client,
        &admin,
        Method::GET,
        &format!("/nc-programs/{unknown_id}/file"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "a digest with no upload has no file");

    // 2. Upload the file. Create a program with it and a file name.
    let sha = put_blob(&client, gcode).await;
    assert_eq!(sha, sha256_hex(gcode));
    let nc = post_ok(
        &client,
        "/nc-programs",
        json!({ "item_id": item_id, "gcode_sha256": sha, "file_name": " bracket 01.nc " }),
    )
    .await;
    let nc_id = nc["nc_program"]["id"].as_str().unwrap().to_string();
    assert_eq!(nc["nc_program"]["file_name"], "bracket 01.nc", "the name is trimmed: {nc}");
    let file_path = format!("/nc-programs/{nc_id}/file");
    let pulls_path = format!("/nc-programs/{nc_id}/pulls");
    let expected_disposition = "attachment; filename=\"bracket 01.nc\"";
    let expected_digest = format!("sha-256={sha}");

    // 3. A viewer does not see the unreleased program, and gets 404 on its file.
    let (viewer_id, viewer_token) = viewer(&client, run).await;
    let (status, body) = send(&client, &viewer_token, Method::GET, "/nc-programs", None).await;
    assert_eq!(status, StatusCode::OK, "viewer list: {body}");
    let listed: Vec<&str> = body["nc_programs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert!(!listed.contains(&nc_id.as_str()), "viewer must not see an unreleased program");
    let (status, _, _, _) = fetch_file(&client, &viewer_token, Method::GET, &file_path).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "viewer file before release");

    // 4. The editor sees the program and downloads it. The GET adds one pull row.
    let (status, digest, disposition, bytes) = fetch_file(&client, &admin, Method::GET, &file_path).await;
    assert_eq!(status, StatusCode::OK, "editor download");
    assert_eq!(bytes, gcode, "the bytes equal the upload");
    assert_eq!(digest.as_deref(), Some(expected_digest.as_str()));
    assert_eq!(disposition.as_deref(), Some(expected_disposition));

    // 5. Release. The viewer sees the program now, and downloads it.
    post_ok(&client, &format!("/nc-programs/{nc_id}/release"), json!({ "note": "pull test" })).await;
    let (status, body) = send(&client, &viewer_token, Method::GET, "/nc-programs?released=true", None).await;
    assert_eq!(status, StatusCode::OK, "viewer released list: {body}");
    assert!(
        body["nc_programs"].as_array().unwrap().iter().any(|p| p["id"] == nc_id.as_str()),
        "viewer sees the released program: {body}"
    );
    let (status, digest, disposition, bytes) = fetch_file(&client, &viewer_token, Method::GET, &file_path).await;
    assert_eq!(status, StatusCode::OK, "viewer download");
    assert_eq!(bytes, gcode, "the viewer gets the same bytes");
    assert_eq!(digest.as_deref(), Some(expected_digest.as_str()));
    assert_eq!(disposition.as_deref(), Some(expected_disposition));

    // 6. A HEAD adds no pull row.
    let (status, _, _, bytes) = fetch_file(&client, &viewer_token, Method::HEAD, &file_path).await;
    assert_eq!(status, StatusCode::OK, "viewer HEAD");
    assert!(bytes.is_empty(), "HEAD sends no body");

    // 7. The pull log lists the two GET downloads, newest first. Only an editor reads it.
    let (status, body) = send(&client, &admin, Method::GET, &pulls_path, None).await;
    assert_eq!(status, StatusCode::OK, "pulls: {body}");
    let pulls = body["pulls"].as_array().unwrap();
    assert_eq!(pulls.len(), 2, "one row for each GET, none for the HEAD: {body}");
    assert_eq!(pulls[0]["by_user"], viewer_id.as_str(), "the newest pull is the viewer's: {body}");
    assert_eq!(pulls[0]["sha256"], sha.as_str());
    assert!(pulls[0]["id"].as_i64().unwrap() > pulls[1]["id"].as_i64().unwrap(), "newest first");
    let (status, body) = send(&client, &viewer_token, Method::GET, &pulls_path, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewer reads the pulls: {body}");

    // 8. Withdraw. The viewer gets 404 again, and the released list leaves the program out.
    post_ok(&client, &format!("/nc-programs/{nc_id}/withdraw"), json!({})).await;
    let (status, _, _, _) = fetch_file(&client, &viewer_token, Method::GET, &file_path).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "viewer file after withdraw");
    let (status, body) = send(&client, &viewer_token, Method::GET, "/nc-programs?released=true", None).await;
    assert_eq!(status, StatusCode::OK, "viewer released list after withdraw: {body}");
    assert!(
        !body["nc_programs"].as_array().unwrap().iter().any(|p| p["id"] == nc_id.as_str()),
        "a withdrawn program leaves the released list: {body}"
    );

    // 9. A program with no file answers 409 for the editor.
    let bare = post_ok(&client, "/nc-programs", json!({ "item_id": item_id })).await;
    let bare_id = bare["nc_program"]["id"].as_str().unwrap().to_string();
    let (status, _, _, _) =
        fetch_file(&client, &admin, Method::GET, &format!("/nc-programs/{bare_id}/file")).await;
    assert_eq!(status, StatusCode::CONFLICT, "a program with no file");
    let (status, body) = send(
        &client,
        &admin,
        Method::GET,
        &format!("/nc-programs/{UNKNOWN_ID}/file"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown id: {body}");
    println!("NC pull e2e: PASS");
}
