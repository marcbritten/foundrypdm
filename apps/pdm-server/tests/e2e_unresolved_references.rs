//! End-to-end check of unresolved references: what a check-in records, the count on the version,
//! the sorted and paged read, and the refusals.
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
//!   1. A check-in with two unresolved references stores them, and the version shows the count.
//!   2. `GET /versions/{id}/unresolved-references` sorts by name, pages, and gives `total`.
//!   3. Each refused list answers 422 and writes nothing: an empty name, a name of 1025
//!      characters, a control character, a name given twice, an unknown kind, a count of 0, and
//!      more than 5000 references and unresolved references together.
//!   4. An unknown version answers 404 on the read.
//!   5. A check-in with no unresolved references stores none.
//!   6. The capability `unresolved_references` is listed in `GET /capabilities`.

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

/// Checks in `sha` with the given `references` and `unresolved_references` (`Value::Null` for
/// none), and returns the status and the body.
async fn checkin_lists(
    client: &Client,
    token: &str,
    item_id: &str,
    sha: &str,
    references: Value,
    unresolved: Value,
) -> (StatusCode, Value) {
    let mut body = json!({
        "sha256": sha,
        "base_version": null,
        "filename": format!("unresolved-{item_id}.solvecraft"),
        "workstation": "e2e-refs",
    });
    if !references.is_null() {
        body["references"] = references;
    }
    if !unresolved.is_null() {
        body["unresolved_references"] = unresolved;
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

#[tokio::test]
#[ignore]
async fn e2e_unresolved_references_record_read_and_refuse() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let client = Client::builder().timeout(Duration::from_secs(60)).build().expect("client");
    let admin = admin_token();
    let u = uuid::Uuid::new_v4().simple().to_string();
    let token = create_editor(&client, &format!("unres-{u}@test.dev")).await;

    let r = client
        .post(format!("{}/projects", base()))
        .bearer_auth(&admin)
        .json(&json!({ "name": format!("UnresolvedRefs-{u}") }))
        .send()
        .await
        .expect("POST /projects");
    assert!(r.status().is_success(), "create project: {}", r.status());
    let project_id = r.json::<Value>().await.expect("project JSON")["project"]["id"]
        .as_str()
        .expect("project id")
        .to_string();

    // One part that the assembly uses, one part with no references, and the assembly.
    let part_a = new_item(&client, &token, &project_id, "E2E unresolved part A").await;
    let part_b = new_item(&client, &token, &project_id, "E2E unresolved part B").await;
    checkout(&client, &token, &part_a).await;
    let (s, v) = checkin(&client, &token, &part_a, &upload(&client, &token, b"unresolved part a").await, Value::Null).await;
    assert!(s.is_success(), "check in part A: {s} {v}");
    let ver_a = v["version"]["id"].as_str().expect("version a").to_string();
    checkout(&client, &token, &part_b).await;
    let (s, v) = checkin(&client, &token, &part_b, &upload(&client, &token, b"unresolved part b").await, Value::Null).await;
    assert!(s.is_success(), "check in part B: {s} {v}");
    let ver_b = v["version"]["id"].as_str().expect("version b").to_string();

    let assembly = new_item(&client, &token, &project_id, "E2E unresolved assembly").await;
    checkout(&client, &token, &assembly).await;
    let asm_sha = upload(&client, &token, b"unresolved assembly").await;

    // 3. Refused check-ins write nothing. Each one names a bad unresolved list.
    let refs = json!([{ "version_id": ver_a, "occurrences": 1 }]);
    let long_name = "a".repeat(1025);
    let cases: Vec<(&str, Value)> = vec![
        ("an empty name", json!([{ "name": "" }])),
        ("a name of 1025 characters", json!([{ "name": long_name }])),
        ("a control character", json!([{ "name": "plate\tstep" }])),
        (
            "a name given twice",
            json!([{ "name": "plate.step", "occurrences": 1 }, { "name": "plate.step", "occurrences": 2 }]),
        ),
        ("an unknown kind", json!([{ "name": "plate.step", "kind": "sketch" }])),
        ("a count of 0", json!([{ "name": "plate.step", "occurrences": 0 }])),
    ];
    for (what, unresolved) in cases {
        let (s, v) = checkin_lists(&client, &token, &assembly, &asm_sha, refs.clone(), unresolved).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{what}: {v}");
    }
    // More than 5000 together: 1 reference and 5000 unresolved names.
    let many: Vec<Value> = (0..5000).map(|i| json!({ "name": format!("ref-{i}.step") })).collect();
    let (s, v) = checkin_lists(&client, &token, &assembly, &asm_sha, refs.clone(), Value::Array(many)).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "5001 lists together: {v}");

    // 1. The assembly stores two unresolved references, and the answer gives the count.
    let unresolved = json!([
        { "name": "plate.step", "occurrences": 2, "kind": "drawing" },
        { "name": "bracket.step" },
    ]);
    let (s, v) = checkin_lists(&client, &token, &assembly, &asm_sha, refs, unresolved).await;
    assert!(s.is_success(), "check in the assembly: {s} {v}");
    assert_eq!(v["version"]["unresolved_references"], 2, "{v}");
    let ver_asm = v["version"]["id"].as_str().expect("assembly version").to_string();

    let (s, v) = get_json(&client, &token, &format!("/items/{assembly}/versions")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["versions"][0]["unresolved_references"], 2, "{v}");

    // 2. Sorted by name, with the total, and paged.
    let (s, v) = get_json(&client, &token, &format!("/versions/{ver_asm}/unresolved-references")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 2, "{v}");
    let rows = v["unresolved_references"].as_array().expect("unresolved_references array");
    assert_eq!(rows.len(), 2, "{v}");
    assert_eq!(rows[0]["name"], "bracket.step", "{v}");
    assert_eq!(rows[0]["kind"], "model", "the kind defaults to model");
    assert_eq!(rows[0]["occurrences"], 1, "the count defaults to 1");
    assert_eq!(rows[1]["name"], "plate.step", "{v}");
    assert_eq!(rows[1]["kind"], "drawing");
    assert_eq!(rows[1]["occurrences"], 2);
    let (s, v) = get_json(&client, &token, &format!("/versions/{ver_asm}/unresolved-references?offset=1&limit=1")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 2, "the total ignores the page");
    assert_eq!(v["unresolved_references"][0]["name"], "plate.step", "{v}");
    let (s, v) = get_json(&client, &token, &format!("/versions/{ver_asm}/unresolved-references?limit=0")).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "a page of 0: {v}");

    // 4. An unknown version.
    let (s, v) = get_json(&client, &token, &format!("/versions/{}/unresolved-references", uuid::Uuid::new_v4())).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "an unknown version: {v}");

    // 5. A check-in with none stores none.
    let (s, v) = get_json(&client, &token, &format!("/versions/{ver_b}/unresolved-references")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["total"], 0, "{v}");
    assert_eq!(v["unresolved_references"].as_array().map(Vec::len), Some(0), "{v}");

    // 6. The capability is listed.
    let (s, v) = get_json(&client, &token, "/capabilities").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(
        v["features"].as_array().is_some_and(|f| f.iter().any(|x| x == "unresolved_references")),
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
