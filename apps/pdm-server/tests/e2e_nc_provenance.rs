//! End-to-end provenance test for NC programs.
//!
//! Requires: PDM_E2E=1, PDM_E2E_BASE (default http://127.0.0.1:8080), PDM_E2E_ADMIN_TOKEN.
//!
//! Records an NC program with a client id, a generator, two warnings and a post input. A resent
//! request returns the stored program. The id is refused for another item, and a wrong digest
//! and a version of another item are refused with 422. The inputs list shows the post input, and
//! a new major version of the post marks the program and the input outdated. A release then
//! needs acknowledge, because of the warnings and the outdated input. A program with no inputs
//! and no warnings releases without acknowledge.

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

/// The message of a refused request (`error.message`), or "" when there is none.
fn message(value: &serde_json::Value) -> &str {
    value["error"]["message"].as_str().unwrap_or("")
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
        json!({ "workstation": "nc-provenance-e2e" }),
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

#[tokio::test]
#[ignore]
async fn e2e_nc_provenance() {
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
    let client_id = format!("00000000-0000-4000-8000-{:012x}", run & 0xffff_ffff_ffff);
    let other_id = format!("00000000-0000-4000-9000-{:012x}", run & 0xffff_ffff_ffff);

    // 1. A part, a post and a machine. The post has one checked-in version.
    let project = post_ok(
        &client,
        "/projects",
        json!({ "name": format!("nc-provenance-e2e-{run}"), "description": "NC provenance e2e" }),
    )
    .await;
    let project_id = project["project"]["id"].as_str().unwrap().to_string();
    let design_a = br#"{"format":"solvecraft/5","name":"nc-provenance-e2e","units":"mm","rev":"A"}"#;
    let (part_id, part_v1) =
        checked_in_item(&client, &project_id, "NC provenance part", "part.solidcraft", design_a).await;
    let post_a = b"; post revision A\n";
    let (post_id, post_v1) =
        checked_in_item(&client, &project_id, "NC provenance post", "post.txt", post_a).await;
    let post_sha = sha256_hex(post_a);
    let machine = post_ok(
        &client,
        "/machines",
        json!({ "name": format!("Provenance cell {run}"), "kind": "cnc_mill", "manufacturer": "Test", "model": "T-1" }),
    )
    .await;
    let machine_id = machine["machine"]["id"].as_str().unwrap().to_string();

    // 2. Record a program with an id, a generator, two warnings and a post input. The answer is
    //    new.
    let request = json!({
        "id": client_id,
        "item_id": part_id,
        "file_version_id": part_v1,
        "machine_id": machine_id,
        "post_processor_version": "1.0",
        "generator": " CamCraft ",
        "generator_version": "0.30.0",
        "warnings": ["tool 3 is not in the library", "pocket depth is near the limit"],
        "inputs": [{ "role": "post", "item_id": post_id, "file_version_id": post_v1, "sha256": post_sha }],
    });
    let first = post_ok(&client, "/nc-programs", request.clone()).await;
    assert_eq!(first["duplicate"], false, "new program: {first}");
    assert_eq!(first["nc_program"]["id"], client_id.as_str(), "client id kept: {first}");
    assert_eq!(first["nc_program"]["generator"], "CamCraft", "generator trimmed: {first}");
    assert_eq!(first["nc_program"]["generator_version"], "0.30.0");
    assert_eq!(first["nc_program"]["warnings"].as_array().unwrap().len(), 2, "two warnings: {first}");
    assert_eq!(first["nc_program"]["released"], false);
    let nc_path = format!("/nc-programs/{client_id}");
    let release_path = format!("{nc_path}/release");
    let inputs_path = format!("{nc_path}/inputs");

    // 3. The same request again returns the stored program with duplicate true.
    let again = post_ok(&client, "/nc-programs", request.clone()).await;
    assert_eq!(again["duplicate"], true, "resend is a duplicate: {again}");
    assert_eq!(again["nc_program"]["id"], client_id.as_str());
    assert_eq!(again["nc_program"]["warnings"].as_array().unwrap().len(), 2);

    // 4. The same id for another item is refused with id_taken.
    let (status, body) = send(
        &client,
        reqwest::Method::POST,
        "/nc-programs",
        Some(json!({ "id": client_id, "item_id": post_id })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "id for another item: {body}");
    assert_eq!(reason(&body), "id_taken");

    // 5. A wrong digest and a version of another item are refused with 422.
    let (status, body) = send(
        &client,
        reqwest::Method::POST,
        "/nc-programs",
        Some(json!({
            "id": other_id,
            "item_id": part_id,
            "inputs": [{ "role": "post", "item_id": post_id, "file_version_id": post_v1, "sha256": "f".repeat(64) }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "wrong digest: {body}");
    assert!(message(&body).contains("input 1"), "the message names the input: {body}");
    let (status, body) = send(
        &client,
        reqwest::Method::POST,
        "/nc-programs",
        Some(json!({
            "id": other_id,
            "item_id": part_id,
            "inputs": [{ "role": "template", "item_id": part_id, "file_version_id": post_v1, "sha256": post_sha }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "version of another item: {body}");
    assert!(message(&body).contains("input 1"), "the message names the input: {body}");

    for (stage, problem) in [(4, "router program stage"), (1, "does not match the nest sheet")] {
        let mut invalid = request.clone();
        invalid["id"] = json!(other_id);
        invalid["router_sheet"] = json!({"nest_id": UNKNOWN_ID, "sheet_index": 0, "stage": stage});
        let (status, body) = send(&client, reqwest::Method::POST, "/nc-programs", Some(invalid)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "invalid nest reference: {body}");
        assert!(message(&body).contains(problem), "{body}");
    }

    // 6. The inputs list shows the post input, not outdated.
    let (status, body) = send(&client, reqwest::Method::GET, &inputs_path, None).await;
    assert_eq!(status, StatusCode::OK, "inputs: {body}");
    let inputs = body["inputs"].as_array().unwrap();
    assert_eq!(inputs.len(), 1, "one input: {body}");
    assert_eq!(inputs[0]["role"], "post");
    assert_eq!(inputs[0]["item_id"], post_id.as_str());
    assert_eq!(inputs[0]["sha256"], post_sha.as_str());
    assert_eq!(inputs[0]["outdated"], false, "not outdated yet: {body}");

    // 7. Release without acknowledge is refused. The message names the warnings.
    let (status, body) = send(&client, reqwest::Method::POST, &release_path, Some(json!({}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "release with warnings: {body}");
    assert_eq!(reason(&body), "needs_acknowledge");
    assert!(message(&body).contains("the program has 2 warnings"), "names the warnings: {body}");

    // 8. A new major version of the post makes the program and the input outdated.
    let post_b = b"; post revision B\n";
    assert_eq!(put_blob(&client, post_b).await, sha256_hex(post_b));
    post_ok(
        &client,
        &format!("/items/{post_id}/checkout"),
        json!({ "workstation": "nc-provenance-e2e" }),
    )
    .await;
    let post_v2 = post_ok(
        &client,
        &format!("/items/{post_id}/checkin"),
        json!({ "sha256": sha256_hex(post_b), "commit_message": "second", "base_version": 1, "filename": "post.txt", "new_version": true }),
    )
    .await;
    let post_v2_id = post_v2["version"]["id"].as_str().unwrap().to_string();
    let list = send(&client, reqwest::Method::GET, "/nc-programs", None).await;
    let program = list
        .1["nc_programs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == client_id.as_str())
        .cloned()
        .expect("program in the list");
    assert_eq!(program["outdated"], true, "outdated after the post's new version");
    let (status, body) = send(&client, reqwest::Method::GET, &inputs_path, None).await;
    assert_eq!(status, StatusCode::OK, "inputs: {body}");
    assert_eq!(body["inputs"][0]["outdated"], true, "the input is outdated: {body}");
    assert_eq!(body["inputs"][0]["current_version_id"], post_v2_id.as_str());
    assert_eq!(body["inputs"][0]["version_seq"], 1);

    // 9. Release with acknowledge.
    let (status, body) = send(
        &client,
        reqwest::Method::POST,
        &release_path,
        Some(json!({ "note": "released with the warnings", "acknowledge": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "release with acknowledge: {body}");
    assert_eq!(body["nc_program"]["released"], true);

    // 10. A program with no inputs and no warnings, not outdated, releases without acknowledge.
    let plain_id = format!("00000000-0000-4000-a000-{:012x}", run & 0xffff_ffff_ffff);
    let plain = post_ok(
        &client,
        "/nc-programs",
        json!({ "id": plain_id, "item_id": part_id, "file_version_id": part_v1, "post_processor_version": "1.0" }),
    )
    .await;
    assert_eq!(plain["duplicate"], false);
    assert_eq!(plain["nc_program"]["warnings"].as_array().unwrap().len(), 0);
    let plain_release = post_ok(&client, &format!("/nc-programs/{plain_id}/release"), json!({})).await;
    assert_eq!(plain_release["nc_program"]["released"], true, "no acknowledge needed: {plain_release}");

    // 11. An unknown id gives 404 on the inputs list.
    let (status, body) = send(
        &client,
        reqwest::Method::GET,
        &format!("/nc-programs/{UNKNOWN_ID}/inputs"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown id: {body}");
    println!("NC provenance e2e: PASS");
}
