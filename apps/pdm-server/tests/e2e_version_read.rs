//! End-to-end check of `GET /versions/{version_id}` and the workstation of a version.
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
//!   1. A check-in with a `workstation` stores it on the new version.
//!   2. `GET /versions/{id}` gives that version with `workstation`.
//!   3. The rows of `GET /items/{id}/versions` carry `workstation` too.
//!   4. A check-in with no `workstation` stores null.
//!   5. An unknown version id gives 404.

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
        .json(&json!({ "email": email, "display_name": "Read Test", "role": "editor" }))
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
        .expect("POST /users/{id}/tokens");
    assert!(r.status().is_success(), "create token: {}", r.status());
    r.json::<Value>().await.expect("token JSON")["token"]
        .as_str()
        .expect("token")
        .to_string()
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
    let sha = r.json::<Value>().await.expect("blob JSON")["blob"]["sha256"]
        .as_str()
        .expect("blob sha")
        .to_string();
    assert_eq!(sha, sha256_hex(bytes));
    sha
}

async fn checkout(client: &Client, token: &str, item_id: &str, workstation: &str) {
    let r = client
        .post(format!("{}/items/{item_id}/checkout", base()))
        .bearer_auth(token)
        .json(&json!({ "workstation": workstation }))
        .send()
        .await
        .expect("POST checkout");
    assert_eq!(r.status(), StatusCode::OK, "checkout on {workstation}");
}

/// Checks in `sha` on `base_version` (the head's `seq`, none for the first version).
/// `workstation` is sent only when it is `Some`. Returns the version id.
async fn checkin(
    client: &Client,
    token: &str,
    item_id: &str,
    sha: &str,
    base_version: Option<i32>,
    workstation: Option<&str>,
) -> String {
    let mut body = json!({ "sha256": sha, "base_version": base_version, "filename": "read.solvecraft" });
    if let Some(ws) = workstation {
        body["workstation"] = json!(ws);
    }
    let r = client
        .post(format!("{}/items/{item_id}/checkin", base()))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .expect("POST checkin");
    assert!(r.status().is_success(), "check-in: {}", r.status());
    r.json::<Value>().await.expect("check-in JSON")["version"]["id"]
        .as_str()
        .expect("version id")
        .to_string()
}

#[tokio::test]
#[ignore]
async fn e2e_version_read_gives_the_workstation() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let client = Client::builder().timeout(Duration::from_secs(30)).build().expect("client");
    let admin = admin_token();
    let u = uuid::Uuid::new_v4().simple().to_string();
    let token = create_editor(&client, &format!("read-{u}@test.dev")).await;

    // 1. A project and an item.
    let r = client
        .post(format!("{}/projects", base()))
        .bearer_auth(&admin)
        .json(&json!({ "name": format!("VersionRead-{u}") }))
        .send()
        .await
        .expect("POST /projects");
    assert!(r.status().is_success(), "create project: {}", r.status());
    let project_id = r.json::<Value>().await.expect("project JSON")["project"]["id"]
        .as_str()
        .expect("project id")
        .to_string();

    let r = client
        .post(format!("{}/projects/{project_id}/items", base()))
        .bearer_auth(&token)
        .json(&json!({ "description": "E2E version read part", "classification": "BE" }))
        .send()
        .await
        .expect("create item");
    assert!(r.status().is_success(), "create item: {}", r.status());
    let item_id = r.json::<Value>().await.expect("item JSON")["item"]["id"]
        .as_str()
        .expect("item id")
        .to_string();

    // 2. A check-in with a workstation stores it on the new version.
    let sha_1 = upload(&client, &token, b"version read first").await;
    checkout(&client, &token, &item_id, "e2e-read-ws").await;
    let v1 = checkin(&client, &token, &item_id, &sha_1, None, Some("e2e-read-ws")).await;

    let r = client
        .get(format!("{}/versions/{v1}", base()))
        .bearer_auth(&token)
        .send()
        .await
        .expect("GET /versions/{id}");
    assert_eq!(r.status(), StatusCode::OK, "read one version");
    let body: Value = r.json().await.expect("version JSON");
    assert_eq!(body["version"]["id"], v1, "{body}");
    assert_eq!(body["version"]["workstation"], "e2e-read-ws", "{body}");
    assert_eq!(body["version"]["sha256"], sha_1, "{body}");
    assert_eq!(body["version"]["author_name"], "Read Test", "{body}");

    // 3. The version list carries the same workstation.
    let r = client
        .get(format!("{}/items/{item_id}/versions", base()))
        .bearer_auth(&token)
        .send()
        .await
        .expect("GET versions");
    assert_eq!(r.status(), StatusCode::OK, "list versions");
    let list: Value = r.json().await.expect("list JSON");
    let row = list["versions"]
        .as_array()
        .expect("versions array")
        .iter()
        .find(|v| v["id"] == v1)
        .expect("the version is listed");
    assert_eq!(row["workstation"], "e2e-read-ws", "{row}");

    // 4. A check-in with no workstation stores null.
    let sha_2 = upload(&client, &token, b"version read second").await;
    checkout(&client, &token, &item_id, "e2e-read-ws").await;
    let v2 = checkin(&client, &token, &item_id, &sha_2, Some(1), None).await;
    let r = client
        .get(format!("{}/versions/{v2}", base()))
        .bearer_auth(&token)
        .send()
        .await
        .expect("GET second version");
    assert_eq!(r.status(), StatusCode::OK, "read the second version");
    let second: Value = r.json().await.expect("version JSON");
    assert!(second["version"]["workstation"].is_null(), "no workstation: {second}");

    // 5. An unknown version id gives 404.
    let unknown = uuid::Uuid::new_v4();
    let r = client
        .get(format!("{}/versions/{unknown}", base()))
        .bearer_auth(&token)
        .send()
        .await
        .expect("GET unknown version");
    assert_eq!(r.status(), StatusCode::NOT_FOUND, "unknown version");
}
