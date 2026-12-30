//! End-to-end check of version references: what a check-in records, the two reads and the
//! where-used list of assemblies.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE              (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN       an admin of the organization
//!
//! Every name carries a unique suffix, so the test can run twice on one server. It creates
//! projects, items, users and versions: run it against a disposable server.
//!
//! Checks:
//!   1. An assembly version that uses two part versions (counts 2 and 1, kinds model and drawing).
//!   2. `GET /versions/{id}/references` gives both, with `total`, and paging with `offset` and `limit`.
//!   3. `GET /versions/{id}/used-by` from a part version gives the assembly.
//!   4. `GET /items/{id}/where-used` gives the assembly in `assemblies`.
//!   5. `GET /items/{id}/versions` gives `reference_items` for the assembly version.
//!   6. A repeated version id, an unknown version id, a count of 0 and a list page of 0 are refused.
//!   7. Deleting a part alone is refused. Deleting the project with the assembly and parts works.
//!   8. `GET /capabilities` lists `version_references`.

use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::Duration;

fn base() -> String {
    std::env::var("PDM_E2E_BASE").unwrap_or_else(|_| "http://127.0.0.1:8080".into())
}

fn admin_token() -> String {
    std::env::var("PDM_E2E_ADMIN_TOKEN").expect("PDM_E2E_ADMIN_TOKEN must be set")
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex::encode(h.finalize())
}

fn reason(body: &Value) -> &str {
    body["error"]["reason"].as_str().unwrap_or("")
}

async fn create_editor(client: &Client, email: &str) -> String {
    let r = client
        .post(format!("{}/users", base()))
        .bearer_auth(admin_token())
        .json(&json!({ "email": email, "display_name": "Refs Test", "role": "editor" }))
        .send()
        .await
        .expect("POST /users");
    assert!(r.status().is_success(), "create user {email}: {}", r.status());
    let user_id = r.json::<Value>().await.expect("user JSON")["user"]["id"]
        .as_str()
        .expect("user id")
        .to_string();
    let r = client
        .post(format!("{}/users/{user_id}/tokens", base()))
        .bearer_auth(admin_token())
        .json(&json!({ "name": "e2e" }))
        .send()
        .await
        .expect("POST tokens");
    assert!(r.status().is_success(), "create token: {}", r.status());
    r.json::<Value>().await.expect("token JSON")["token"].as_str().expect("token").to_string()
}

async fn new_item(client: &Client, token: &str, project_id: &str, label: &str) -> String {
    let r = client
        .post(format!("{}/projects/{project_id}/items", base()))
        .bearer_auth(token)
        .json(&json!({ "description": label, "classification": "BE" }))
        .send()
        .await
        .expect("create item");
    assert!(r.status().is_success(), "create item {label}: {}", r.status());
    r.json::<Value>().await.expect("item JSON")["item"]["id"].as_str().expect("item id").to_string()
}

async fn upload(client: &Client, token: &str, bytes: &'static [u8]) -> String {
    let r = client
        .put(format!("{}/blobs", base()))
        .bearer_auth(token)
        .header("Content-Type", "application/octet-stream")
        .body(bytes.to_vec())
        .send()
        .await
        .expect("PUT /blobs");
    assert!(r.status().is_success(), "PUT /blobs: {}", r.status());
    let sha = r.json::<Value>().await.expect("blob JSON")["blob"]["sha256"].as_str().expect("sha").to_string();
    assert_eq!(sha, sha256_hex(bytes));
    sha
}

async fn checkout(client: &Client, token: &str, item_id: &str) {
    let r = client
        .post(format!("{}/items/{item_id}/checkout", base()))
        .bearer_auth(token)
        .json(&json!({ "workstation": "e2e-refs" }))
        .send()
        .await
        .expect("checkout");
    assert_eq!(r.status(), StatusCode::OK, "checkout");
}

/// Checks in `sha` with `references` (may be `Value::Null` for none) and returns the status, the body
/// and the new version id when the check-in succeeds.
async fn checkin(client: &Client, token: &str, item_id: &str, sha: &str, references: Value) -> (StatusCode, Value) {
    let mut body = json!({ "sha256": sha, "base_version": null, "filename": format!("refs-{item_id}.solvecraft"), "workstation": "e2e-refs" });
    if !references.is_null() {
        body["references"] = references;
    }
    let r = client
        .post(format!("{}/items/{item_id}/checkin", base()))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .expect("checkin");
    let status = r.status();
    (status, r.json::<Value>().await.unwrap_or(Value::Null))
}

async fn get_json(client: &Client, token: &str, path: &str) -> (StatusCode, Value) {
    let r = client.get(format!("{}{path}", base())).bearer_auth(token).send().await.expect("GET");
    let status = r.status();
    (status, r.json::<Value>().await.unwrap_or(Value::Null))
}

#[tokio::test]
#[ignore]
async fn e2e_version_references_record_read_and_delete() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let client = Client::builder().timeout(Duration::from_secs(30)).build().expect("client");
    let admin = admin_token();
    let u = uuid::Uuid::new_v4().simple().to_string();
    let token = create_editor(&client, &format!("refs-{u}@test.dev")).await;

    let r = client
        .post(format!("{}/projects", base()))
        .bearer_auth(&admin)
        .json(&json!({ "name": format!("VersionRefs-{u}") }))
        .send()
        .await
        .expect("POST /projects");
    assert!(r.status().is_success(), "create project: {}", r.status());
    let project_id = r.json::<Value>().await.expect("project JSON")["project"]["id"]
        .as_str()
        .expect("project id")
        .to_string();

    // Two parts, each with one version.
    let part_a = new_item(&client, &token, &project_id, "E2E refs part A").await;
    let part_b = new_item(&client, &token, &project_id, "E2E refs part B").await;
    checkout(&client, &token, &part_a).await;
    let (s, v) = checkin(&client, &token, &part_a, &upload(&client, &token, b"refs part a").await, Value::Null).await;
    assert!(s.is_success(), "check in part A: {s} {v}");
    let ver_a = v["version"]["id"].as_str().expect("version a").to_string();
    checkout(&client, &token, &part_b).await;
    let (s, v) = checkin(&client, &token, &part_b, &upload(&client, &token, b"refs part b").await, Value::Null).await;
    assert!(s.is_success(), "check in part B: {s} {v}");
    let ver_b = v["version"]["id"].as_str().expect("version b").to_string();

    // An assembly, checked out before the refused check-ins below.
    let assembly = new_item(&client, &token, &project_id, "E2E refs assembly").await;
    checkout(&client, &token, &assembly).await;
    let asm_sha = upload(&client, &token, b"refs assembly").await;

    // 6. Refused check-ins write nothing.
    let repeated = json!([
        { "version_id": ver_a, "occurrences": 2 },
        { "version_id": ver_a, "occurrences": 1 },
    ]);
    let (s, v) = checkin(&client, &token, &assembly, &asm_sha, repeated).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "a repeated version: {v}");
    assert_eq!(v["error"]["code"], "validation", "{v}");
    let unknown = json!([{ "version_id": uuid::Uuid::new_v4(), "occurrences": 1 }]);
    let (s, v) = checkin(&client, &token, &assembly, &asm_sha, unknown).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "an unknown version: {v}");
    let zero = json!([{ "version_id": ver_a, "occurrences": 0 }]);
    let (s, v) = checkin(&client, &token, &assembly, &asm_sha, zero).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "a count of 0: {v}");
    let bad_kind = json!([{ "version_id": ver_a, "kind": "sketch" }]);
    let (s, v) = checkin(&client, &token, &assembly, &asm_sha, bad_kind).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "an unknown kind: {v}");

    // 1. The assembly uses A twice as a model and B once as a drawing. Kind defaults to model.
    let refs = json!([
        { "version_id": ver_a, "occurrences": 2, "kind": "model" },
        { "version_id": ver_b, "occurrences": 1, "kind": "drawing" },
    ]);
    let (s, v) = checkin(&client, &token, &assembly, &asm_sha, refs).await;
    assert!(s.is_success(), "check in the assembly: {s} {v}");
    let ver_asm = v["version"]["id"].as_str().expect("assembly version").to_string();

    // 2. The references, with the total and paging.
    let (s, v) = get_json(&client, &token, &format!("/versions/{ver_asm}/references")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 2, "{v}");
    let rows = v["references"].as_array().expect("references array");
    assert_eq!(rows.len(), 2, "{v}");
    let row_a = rows.iter().find(|r| r["version_id"] == ver_a.as_str()).expect("row for A");
    assert_eq!(row_a["item_id"], part_a.as_str());
    assert_eq!(row_a["kind"], "model");
    assert_eq!(row_a["occurrences"], 2);
    assert_eq!(row_a["version"], 1, "the version number is the seq");
    assert!(row_a["item_number"].is_string(), "{row_a}");
    let row_b = rows.iter().find(|r| r["version_id"] == ver_b.as_str()).expect("row for B");
    assert_eq!(row_b["kind"], "drawing");
    assert_eq!(row_b["occurrences"], 1);
    let (s, v) = get_json(&client, &token, &format!("/versions/{ver_asm}/references?offset=1&limit=1")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 2, "the total ignores the page");
    assert_eq!(v["references"].as_array().map(Vec::len), Some(1), "{v}");
    let (s, v) = get_json(&client, &token, &format!("/versions/{ver_asm}/references?limit=0")).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "a page of 0: {v}");

    // 3. Used-by from a part version.
    let (s, v) = get_json(&client, &token, &format!("/versions/{ver_a}/used-by")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 1, "{v}");
    assert_eq!(v["used_by"][0]["version_id"], ver_asm.as_str(), "{v}");
    assert_eq!(v["used_by"][0]["item_id"], assembly.as_str(), "{v}");

    // 4. Where used lists the assembly on the part.
    let (s, v) = get_json(&client, &token, &format!("/items/{part_a}/where-used")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let asms = v["where_used"]["assemblies"].as_array().expect("assemblies");
    assert!(asms.iter().any(|a| a["item_id"] == assembly.as_str() && a["version_id"] == ver_asm.as_str()), "{v}");

    // 5. The version list counts the items the assembly uses.
    let (s, v) = get_json(&client, &token, &format!("/items/{assembly}/versions")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["versions"][0]["reference_items"], 2, "{v}");

    // 7. A used part cannot be deleted alone. The project with both parts and the assembly can.
    let r = client
        .delete(format!("{}/items/{part_b}", base()))
        .bearer_auth(&token)
        .send()
        .await
        .expect("DELETE item");
    assert_eq!(r.status(), StatusCode::CONFLICT, "delete a used part");
    let body: Value = r.json().await.unwrap_or(Value::Null);
    assert_eq!(reason(&body), "version_in_use", "{body}");
    let (s, _) = get_json(&client, &token, &format!("/items/{part_b}")).await;
    assert_eq!(s, StatusCode::OK, "the used part still exists");

    // 8. The capability is listed.
    let (s, v) = get_json(&client, &token, "/capabilities").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(
        v["features"].as_array().is_some_and(|f| f.iter().any(|x| x == "version_references")),
        "{v}"
    );

    let r = client
        .delete(format!("{}/projects/{project_id}", base()))
        .bearer_auth(&token)
        .send()
        .await
        .expect("DELETE project");
    assert!(r.status().is_success(), "delete the project: {}", r.status());
}

/// A project delete that an item outside the project blocks names the pair, and answers 409.
#[tokio::test]
#[ignore]
async fn e2e_a_project_delete_names_the_items_outside_it() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let client = Client::builder().timeout(Duration::from_secs(30)).build().expect("client");
    let admin = admin_token();
    let u = uuid::Uuid::new_v4().simple().to_string();
    let token = create_editor(&client, &format!("delout-{u}@test.dev")).await;

    let mut project_ids = Vec::new();
    for name in ["DelOutside1", "DelOutside2"] {
        let r = client
            .post(format!("{}/projects", base()))
            .bearer_auth(&admin)
            .json(&json!({ "name": format!("{name}-{u}") }))
            .send()
            .await
            .expect("POST /projects");
        assert!(r.status().is_success(), "create project {name}: {}", r.status());
        let id = r.json::<Value>().await.expect("project JSON")["project"]["id"]
            .as_str()
            .expect("project id")
            .to_string();
        project_ids.push(id);
    }
    let (project1, project2) = (project_ids[0].clone(), project_ids[1].clone());

    // A part in project 1 with one version, and an assembly in project 2 that uses it.
    let part = new_item(&client, &token, &project1, "E2E delete part").await;
    checkout(&client, &token, &part).await;
    let (s, v) = checkin(&client, &token, &part, &upload(&client, &token, b"delete part").await, Value::Null).await;
    assert!(s.is_success(), "check in the part: {s} {v}");
    let ver_part = v["version"]["id"].as_str().expect("part version").to_string();
    let assembly = new_item(&client, &token, &project2, "E2E delete assembly").await;
    checkout(&client, &token, &assembly).await;
    let refs = json!([{ "version_id": ver_part, "occurrences": 1 }]);
    let (s, v) = checkin(&client, &token, &assembly, &upload(&client, &token, b"delete assembly").await, refs).await;
    assert!(s.is_success(), "check in the assembly: {s} {v}");
    let ver_asm = v["version"]["id"].as_str().expect("assembly version").to_string();

    let (s, part_body) = get_json(&client, &token, &format!("/items/{part}")).await;
    assert_eq!(s, StatusCode::OK, "{part_body}");
    let part_number = part_body["item"]["part_number"].as_str().expect("part number").to_string();
    let (s, asm_body) = get_json(&client, &token, &format!("/items/{assembly}")).await;
    assert_eq!(s, StatusCode::OK, "{asm_body}");
    let asm_number = asm_body["item"]["part_number"].as_str().expect("assembly number").to_string();

    // 1. The delete of project 1 is refused and names the pair.
    let r = client
        .delete(format!("{}/projects/{project1}", base()))
        .bearer_auth(&admin)
        .send()
        .await
        .expect("DELETE project 1");
    let status = r.status();
    let body: Value = r.json().await.unwrap_or(Value::Null);
    let text = format!("status {status}, body {body}");
    assert_eq!(status, StatusCode::CONFLICT, "{text}");
    assert_eq!(body["error"]["code"], "conflict", "{text}");
    assert_eq!(reason(&body), "project_version_in_use", "{text}");
    let message = body["error"]["message"].as_str().unwrap_or("");
    assert!(message.chars().count() <= 300, "the message is too long: {text}");
    assert!(message.contains(&format!("{asm_number} uses {part_number}")), "{text}");

    // 2. The part still exists, and its version still lists the assembly.
    let (s, v) = get_json(&client, &token, &format!("/items/{part}")).await;
    assert_eq!(s, StatusCode::OK, "the part still exists: {v}");
    let (s, v) = get_json(&client, &token, &format!("/versions/{ver_part}/used-by")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(
        v["used_by"].as_array().is_some_and(|rows| rows.iter().any(|r| r["version_id"] == ver_asm.as_str())),
        "{v}"
    );

    // 3. Both projects go, the one that uses the other first.
    for id in [&project2, &project1] {
        let r = client
            .delete(format!("{}/projects/{id}", base()))
            .bearer_auth(&admin)
            .send()
            .await
            .expect("DELETE project");
        assert!(r.status().is_success(), "delete project {id}: {}", r.status());
    }
}
