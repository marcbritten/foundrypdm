//! End-to-end test for checks on NC programs, and for the floor-edit details.
//!
//! Requires: PDM_E2E=1, PDM_E2E_BASE (default http://127.0.0.1:8080), PDM_E2E_ADMIN_TOKEN.
//!
//! Makes its own project, item, G-code blob and programs. Then it reads one program, lists with
//! the item and CAM project filters, releases a program with a failed check (refused, then
//! released with acknowledge), releases a program whose checks all passed, refuses bad check
//! names, and records a floor edit with its details.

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

/// Send one request as the admin. Returns the status and the JSON body (Null when there is none).
async fn send(client: &Client, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = client
        .request(method, format!("{}{}", base(), path))
        .bearer_auth(admin_token());
    if let Some(b) = body {
        req = req.json(&b);
    }
    let r = req.send().await.expect("request");
    let status = r.status();
    let value = r.json().await.unwrap_or(Value::Null);
    (status, value)
}

async fn post_ok(client: &Client, path: &str, body: Value) -> Value {
    let (status, value) = send(client, Method::POST, path, Some(body)).await;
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
    let body: Value = r.json().await.expect("blob json");
    body["blob"]["sha256"].as_str().unwrap().to_string()
}

/// The reason a refused request names (`error.reason`), or "" when there is none.
fn reason(value: &Value) -> &str {
    value["error"]["reason"].as_str().unwrap_or("")
}

/// The ids of the programs in a list answer.
fn ids(value: &Value) -> Vec<String> {
    value["nc_programs"]
        .as_array()
        .map(|rows| rows.iter().map(|r| r["id"].as_str().unwrap_or("").to_string()).collect())
        .unwrap_or_default()
}

#[tokio::test]
#[ignore]
async fn e2e_nc_checks() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let client = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    let run = std::process::id();

    // 1. A project and an item. The G-code blob is the file the programs point at.
    let project = post_ok(
        &client,
        "/projects",
        json!({ "name": format!("nc-checks-e2e-{run}"), "description": "NC checks e2e" }),
    )
    .await;
    let project_id = project["project"]["id"].as_str().unwrap().to_string();
    let item = post_ok(
        &client,
        &format!("/projects/{project_id}/items"),
        json!({ "description": "NC checks bracket", "classification": "BE" }),
    )
    .await;
    let item_id = item["item"]["id"].as_str().unwrap().to_string();
    let gcode = b"G21\nG90\nG0 X0 Y0\nM30\n";
    assert_eq!(put_blob(&client, gcode).await, sha256_hex(gcode));
    let gcode_sha = sha256_hex(gcode);

    // 2. Program A has one failed check. Program B has two checks, and both passed.
    let failed = post_ok(
        &client,
        "/nc-programs",
        json!({
            "item_id": item_id,
            "gcode_sha256": gcode_sha,
            "file_name": "checks 01.nc",
            "checks": [
                { "name": "bore_depth", "passed": false, "detail": "0.3 mm deep, 0.5 mm wanted" },
                { "name": "tab_count", "passed": true }
            ]
        }),
    )
    .await;
    let failed_id = failed["nc_program"]["id"].as_str().unwrap().to_string();
    assert_eq!(failed["nc_program"]["failed_checks"], 1, "one failed check is counted");
    assert_eq!(failed["nc_program"]["checks"].as_array().unwrap().len(), 2);

    let passed = post_ok(
        &client,
        "/nc-programs",
        json!({
            "item_id": item_id,
            "gcode_sha256": gcode_sha,
            "checks": [
                { "name": "bore_depth", "passed": true },
                { "name": "tab_count", "passed": true }
            ]
        }),
    )
    .await;
    let passed_id = passed["nc_program"]["id"].as_str().unwrap().to_string();
    assert_eq!(passed["nc_program"]["failed_checks"], 0, "no failed check");

    // 3. Read one program. An unknown id gives 404.
    let (status, body) = send(&client, Method::GET, &format!("/nc-programs/{failed_id}"), None).await;
    assert_eq!(status, StatusCode::OK, "read one program: {body}");
    assert_eq!(body["nc_program"]["id"], failed_id.as_str());
    assert_eq!(body["nc_program"]["failed_checks"], 1);
    assert_eq!(body["nc_program"]["checks"][0]["detail"], "0.3 mm deep, 0.5 mm wanted");
    let (status, _) = send(&client, Method::GET, &format!("/nc-programs/{UNKNOWN_ID}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "an unknown id gives 404");

    // 4. The filters. The item filter keeps this item's programs. An unknown CAM project keeps none.
    let (status, body) = send(&client, Method::GET, &format!("/nc-programs?item_id={item_id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    let by_item = ids(&body);
    assert!(by_item.contains(&failed_id) && by_item.contains(&passed_id), "item filter keeps both");
    let (status, body) = send(
        &client,
        Method::GET,
        &format!("/nc-programs?cam_project_id={UNKNOWN_ID}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(ids(&body).is_empty(), "an unknown CAM project keeps no program");
    let (status, _) = send(&client, Method::GET, "/nc-programs?item_id=not-a-uuid", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a bad UUID gives 400");

    // 5. Release the program with a failed check. It is refused, then released with acknowledge.
    let release_path = format!("/nc-programs/{failed_id}/release");
    let (status, body) = send(&client, Method::POST, &release_path, Some(json!({ "note": "first try" }))).await;
    assert_eq!(status, StatusCode::CONFLICT, "a failed check needs acknowledge: {body}");
    assert_eq!(reason(&body), "needs_acknowledge");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("the program has 1 failed check"),
        "the refusal names the failed check: {body}"
    );
    let released = post_ok(&client, &release_path, json!({ "note": "released anyway", "acknowledge": true })).await;
    assert_eq!(released["nc_program"]["released"], true, "released with acknowledge");
    assert_eq!(released["nc_program"]["failed_checks"], 1, "the answer keeps the count");

    // 6. A program whose checks all passed releases without acknowledge.
    let released_ok = post_ok(
        &client,
        &format!("/nc-programs/{passed_id}/release"),
        json!({ "note": "all checks passed" }),
    )
    .await;
    assert_eq!(released_ok["nc_program"]["released"], true, "all checks passed, no acknowledge");

    // 7. Bad check names, duplicate names and an extra check are refused with 422.
    for checks in [
        json!([{ "name": "Bore Depth", "passed": true }]),
        json!([{ "name": "a", "passed": true }, { "name": "a", "passed": false }]),
        json!([{ "name": "", "passed": true }]),
    ] {
        let (status, body) = send(
            &client,
            Method::POST,
            "/nc-programs",
            Some(json!({ "item_id": item_id, "gcode_sha256": gcode_sha, "checks": checks })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "bad checks refused: {body}");
    }

    // 8. A floor edit with its details lists them back. The admin pulls the file first. Its digest
    // is then a pulled digest of the program.
    let r = client
        .get(format!("{}/nc-programs/{failed_id}/file", base()))
        .bearer_auth(admin_token())
        .send()
        .await
        .expect("file request");
    assert_eq!(r.status(), StatusCode::OK, "the admin pulls the file");
    let edit_id = uuid::Uuid::new_v4().to_string();
    let edit_path = format!("/nc-programs/{failed_id}/floor-edits");
    let after = sha256_hex(b"G21\nG90\nG0 X5 Y0\nM30\n");
    let noticed_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64;
    let edit = post_ok(
        &client,
        &edit_path,
        json!({
            "id": edit_id,
            "sha256_before": gcode_sha,
            "sha256_after": after,
            "size_after": 22,
            "lines_added": 1,
            "lines_removed": 0,
            "noticed_at": noticed_at,
            "workstation": "PC-7",
            "os_user": "shop",
            "file_name": "checks 01.nc",
            "file_modified_at": "2026-12-01T09:50:00Z"
        }),
    )
    .await;
    assert_eq!(edit["floor_edit"]["workstation"], "PC-7");
    let (status, body) = send(&client, Method::GET, &edit_path, None).await;
    assert_eq!(status, StatusCode::OK);
    let row = body["floor_edits"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["id"] == edit_id.as_str()))
        .expect("the floor edit is listed");
    assert_eq!(row["workstation"], "PC-7");
    assert_eq!(row["os_user"], "shop");
    assert_eq!(row["file_name"], "checks 01.nc");
    assert_eq!(row["file_modified_at"], "2026-12-01T09:50:00Z");

    // A control character in the computer name, and a file time that is not a time, are refused.
    let (status, body) = send(
        &client,
        Method::POST,
        &edit_path,
        Some(json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "sha256_before": gcode_sha,
            "sha256_after": after,
            "size_after": 22,
            "noticed_at": noticed_at,
            "workstation": "PC\u{7}7"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "a control character is refused: {body}");
    let (status, body) = send(
        &client,
        Method::POST,
        &edit_path,
        Some(json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "sha256_before": gcode_sha,
            "sha256_after": after,
            "size_after": 22,
            "noticed_at": noticed_at,
            "file_modified_at": "yesterday"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "a bad file time is refused: {body}");
}
