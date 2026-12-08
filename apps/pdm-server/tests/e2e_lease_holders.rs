//! End-to-end test for lease holders: the holder is the user, the workstation and the session.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE   (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!   PDM_E2E_DATABASE_URL  (optional) the server's database, for the ended-lease step
//!
//! Checks:
//!   0. Before a check-out, `GET /items/{id}` has `lease: null`.
//!   1. The same holder renews a lease and keeps its start time. `GET /items/{id}` shows the lease with its holder, also to a viewer.
//!   2. The same user on another workstation is refused with `held_elsewhere` and the holder.
//!   3. A check-in from another workstation is refused with `held_elsewhere`.
//!   4. A check-in from the holder with `keep_lease` keeps the lease, with the new base.
//!   5. A check-in with a stale base is refused with `stale_base`.
//!   6. Undo from another workstation is refused without `force`, and `force` releases it.
//!   7. Undo with no lease answers `released: false`.
//!   8. Another user is refused, and an admin releases that lease with `force`.
//!   9. A lease that ended shows as `lease: null`, and the next caller takes it (needs PDM_E2E_DATABASE_URL).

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

async fn create_user_and_token(client: &Client, email: &str, name: &str, role: &str) -> (String, String) {
    let r = client
        .post(format!("{}/users", base()))
        .bearer_auth(admin_token())
        .json(&json!({ "email": email, "display_name": name, "role": role }))
        .send()
        .await
        .expect("POST /users");
    assert!(r.status().is_success(), "create user {email}: {}", r.status());
    let body: Value = r.json().await.expect("user JSON");
    let user_id = body["user"]["id"].as_str().unwrap().to_string();

    let r2 = client
        .post(format!("{}/users/{user_id}/tokens", base()))
        .bearer_auth(admin_token())
        .json(&json!({ "name": "e2e" }))
        .send()
        .await
        .expect("POST /users/{id}/tokens");
    assert!(r2.status().is_success(), "create token: {}", r2.status());
    let tok: Value = r2.json().await.expect("token JSON");
    (user_id, tok["token"].as_str().unwrap().to_string())
}

/// The error reason of a refused request (`error.reason`), or "" when it has none.
fn reason(body: &Value) -> &str {
    body["error"]["reason"].as_str().unwrap_or("")
}

/// `GET /items/{item_id}` as the given token sees it. Asserts status 200 and returns the JSON.
async fn item_answer(client: &Client, token: &str, item_id: &str) -> Value {
    let r = client
        .get(format!("{}/items/{item_id}", base()))
        .bearer_auth(token)
        .send()
        .await
        .expect("GET /items/{id}");
    assert_eq!(r.status(), StatusCode::OK, "GET /items/{item_id}");
    r.json().await.expect("item JSON")
}

/// The keys of a JSON object, sorted.
fn sorted_keys(v: &Value) -> Vec<String> {
    let mut keys: Vec<String> = v.as_object().expect("a JSON object").keys().cloned().collect();
    keys.sort();
    keys
}

#[tokio::test]
#[ignore]
async fn e2e_lease_holders() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let client = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");

    let (uid_a, token_a) = create_user_and_token(&client, "lease-a@test.dev", "Ana", "editor").await;
    let (_uid_b, token_b) = create_user_and_token(&client, "lease-b@test.dev", "Ben", "editor").await;
    let (_uid_v, token_v) = create_user_and_token(&client, "lease-v@test.dev", "Vic", "viewer").await;

    let proj_name = format!("e2e-lease-{}", std::process::id());
    let r = client
        .post(format!("{}/projects", base()))
        .bearer_auth(admin_token())
        .json(&json!({ "name": proj_name, "description": "E2E lease holders" }))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "POST /projects: {}", r.status());
    let project_id = r.json::<Value>().await.unwrap()["project"]["id"].as_str().unwrap().to_string();

    let r = client
        .post(format!("{}/projects/{project_id}/items", base()))
        .bearer_auth(&token_a)
        .json(&json!({ "description": "E2E lease part", "classification": "BE" }))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "create item: {}", r.status());
    let item_id = r.json::<Value>().await.unwrap()["item"]["id"].as_str().unwrap().to_string();

    let upload = |token: String, bytes: &'static [u8]| {
        let client = client.clone();
        async move {
            let r = client
                .put(format!("{}/blobs", base()))
                .bearer_auth(token)
                .header("Content-Type", "application/octet-stream")
                .body(bytes.to_vec())
                .send()
                .await
                .unwrap();
            assert!(r.status().is_success(), "PUT /blobs: {}", r.status());
            r.json::<Value>().await.unwrap()["blob"]["sha256"].as_str().unwrap().to_string()
        }
    };
    let sha_v1 = upload(token_a.clone(), b"lease design v1").await;
    assert_eq!(sha_v1, sha256_hex(b"lease design v1"));

    let checkout = |token: String, ws: &'static str, session: &'static str| {
        let client = client.clone();
        let item_id = item_id.clone();
        async move {
            client
                .post(format!("{}/items/{item_id}/checkout", base()))
                .bearer_auth(token)
                .json(&json!({ "workstation": ws, "session": session }))
                .send()
                .await
                .unwrap()
        }
    };

    // 0. No lease yet: the item answer has a lease key, and it is null.
    let v0 = item_answer(&client, &token_a, &item_id).await;
    assert!(v0.as_object().unwrap().contains_key("lease"), "the item answer has a lease key");
    assert!(v0["lease"].is_null(), "no lease yet");

    // 1. Ana checks out on WS-A, then renews from the same holder.
    let r = checkout(token_a.clone(), "e2e-a", "").await;
    assert_eq!(r.status(), StatusCode::OK, "first checkout");
    let first: Value = r.json().await.unwrap();
    let acquired = first["lock"]["acquired_at"].clone();
    let expires_first = first["lock"]["lease_expires_at"].as_str().unwrap().to_string();
    assert!(first["lock"]["base_version_id"].is_null(), "no version yet");

    let r = checkout(token_a.clone(), "e2e-a", "").await;
    assert_eq!(r.status(), StatusCode::OK, "renew");
    let renewed: Value = r.json().await.unwrap();
    assert_eq!(renewed["lock"]["acquired_at"], acquired, "renewal keeps the start time");
    let expires_renewed = renewed["lock"]["lease_expires_at"].as_str().unwrap().to_string();
    assert!(expires_renewed >= expires_first, "renewal moves the end forward");

    // The item answer shows the live lease with its holder, to the holder and to a viewer.
    let v = item_answer(&client, &token_a, &item_id).await;
    let live_lease = v["lease"].clone();
    assert_eq!(
        sorted_keys(&live_lease),
        ["acquired_at", "display_name", "email", "lease_expires_at", "session", "user_id", "workstation"]
    );
    assert_eq!(live_lease["user_id"], uid_a);
    assert_eq!(live_lease["display_name"], "Ana");
    assert_eq!(live_lease["email"], "lease-a@test.dev");
    assert_eq!(live_lease["workstation"], "e2e-a");
    assert_eq!(live_lease["session"], "");
    assert_eq!(live_lease["acquired_at"], acquired);
    assert_eq!(live_lease["lease_expires_at"], renewed["lock"]["lease_expires_at"]);
    let viewer_answer = item_answer(&client, &token_v, &item_id).await;
    assert_eq!(viewer_answer["lease"], live_lease, "a viewer sees the same lease");

    // 2. Ana on WS-B, the same user: refused, and the holder is named.
    let r = checkout(token_a.clone(), "e2e-b", "").await;
    assert_eq!(r.status(), StatusCode::CONFLICT, "same user, other workstation");
    let body: Value = r.json().await.unwrap();
    assert_eq!(reason(&body), "held_elsewhere");
    assert_eq!(body["lock"]["workstation"], "e2e-a");
    assert!(body["lock"]["user_id"].is_string(), "holder user id");
    assert_eq!(body["lock"]["display_name"], "Ana");
    assert!(body["lock"]["email"].is_string(), "holder email, which desktop clients read");
    assert_eq!(body["lock"], live_lease, "the refusal names the same lease as GET /items/{{id}}");

    // 3. A check-in from WS-B is refused. Nothing is written.
    let r = client
        .post(format!("{}/items/{item_id}/checkin", base()))
        .bearer_auth(&token_a)
        .json(&json!({ "sha256": sha_v1, "base_version": null, "filename": "lease.solvecraft",
                       "workstation": "e2e-b" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CONFLICT, "check-in from the other workstation");
    assert_eq!(reason(&r.json::<Value>().await.unwrap()), "held_elsewhere");

    // 4. The holder checks in and keeps the lease, with the new version as its base.
    let r = client
        .post(format!("{}/items/{item_id}/checkin", base()))
        .bearer_auth(&token_a)
        .json(&json!({ "sha256": sha_v1, "base_version": null, "filename": "lease.solvecraft",
                       "workstation": "e2e-a", "keep_lease": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK, "check-in v1 with keep_lease");
    let kept: Value = r.json().await.unwrap();
    let version_1 = kept["version"]["id"].as_str().unwrap().to_string();
    assert_eq!(kept["lock"]["base_version_id"], version_1, "the kept lease is based on v1");
    assert_eq!(kept["lock"]["user_id"], first["lock"]["user_id"]);

    // 5. A second version, sent on the old base (none), is a stale base for the lease holder.
    let sha_v2 = upload(token_a.clone(), b"lease design v2").await;
    let r = client
        .post(format!("{}/items/{item_id}/checkin", base()))
        .bearer_auth(&token_a)
        .json(&json!({ "sha256": sha_v2, "base_version": 0, "filename": "lease.solvecraft",
                       "workstation": "e2e-a" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CONFLICT, "stale base");
    assert_eq!(reason(&r.json::<Value>().await.unwrap()), "stale_base");

    // 6. Undo from WS-B is refused without force, and force releases it.
    let r = client
        .delete(format!("{}/items/{item_id}/checkout?workstation=e2e-b", base()))
        .bearer_auth(&token_a)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CONFLICT, "undo from the other workstation");
    assert_eq!(reason(&r.json::<Value>().await.unwrap()), "held_elsewhere");

    let r = client
        .delete(format!("{}/items/{item_id}/checkout?workstation=e2e-b&force=true", base()))
        .bearer_auth(&token_a)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK, "forced undo by the same user");
    assert_eq!(r.json::<Value>().await.unwrap()["released"], true);

    // 7. No lease left: undo answers released false.
    let r = client
        .delete(format!("{}/items/{item_id}/checkout?workstation=e2e-a", base()))
        .bearer_auth(&token_a)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK, "undo with no lease");
    assert_eq!(r.json::<Value>().await.unwrap()["released"], false);
    let v = item_answer(&client, &token_a, &item_id).await;
    assert!(v["lease"].is_null(), "no lease after the undo");

    // 8. Ana checks out again. Ben is refused. The admin releases Ana's lease with force.
    let r = checkout(token_a.clone(), "e2e-a", "").await;
    assert_eq!(r.status(), StatusCode::OK, "checkout for the other-user case");
    let r = checkout(token_b.clone(), "e2e-b", "").await;
    assert_eq!(r.status(), StatusCode::CONFLICT, "another user is refused");
    let body: Value = r.json().await.unwrap();
    assert_eq!(reason(&body), "held_elsewhere");
    assert_eq!(body["lock"]["display_name"], "Ana");

    let r = client
        .delete(format!("{}/items/{item_id}/checkout?workstation=admin-pc&force=true", base()))
        .bearer_auth(admin_token())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK, "admin force release");
    assert_eq!(r.json::<Value>().await.unwrap()["released"], true);

    // The audit trail names the forced release.
    let r = client
        .get(format!("{}/audit?item={item_id}", base()))
        .bearer_auth(admin_token())
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "GET /audit: {}", r.status());
    let audit: Value = r.json().await.unwrap();
    let forced = audit["events"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|e| e["action"] == "item.undo_checkout" && e["detail"]["forced"] == true);
    assert!(forced, "the forced release is in the audit trail");

    // 9. Ana checks out again. The item answer shows her lease. Then the lease ends in the database.
    let r = checkout(token_a.clone(), "e2e-a", "").await;
    assert_eq!(r.status(), StatusCode::OK, "checkout before the lease ends");
    let v = item_answer(&client, &token_a, &item_id).await;
    assert!(v["lease"].is_object(), "the live lease is shown");

    if let Ok(url) = std::env::var("PDM_E2E_DATABASE_URL") {
        let pool = sqlx::PgPool::connect(&url).await.expect("PDM_E2E_DATABASE_URL");
        let done = sqlx::query("UPDATE file_locks SET lease_expires_at = now() - interval '1 minute' WHERE item_id = $1")
            .bind(uuid::Uuid::parse_str(&item_id).unwrap())
            .execute(&pool)
            .await
            .expect("end the lease");
        assert_eq!(done.rows_affected(), 1, "one lease ended");

        let v = item_answer(&client, &token_a, &item_id).await;
        assert!(v["lease"].is_null(), "an ended lease shows as null");
        assert!(v["lock"].is_null(), "an ended lock shows as null");

        // Ben takes the ended lease.
        let r = checkout(token_b.clone(), "e2e-b", "").await;
        assert_eq!(r.status(), StatusCode::OK, "the next caller takes the ended lease");
    } else {
        eprintln!("PDM_E2E_DATABASE_URL not set: the ended-lease step is skipped");
    }
}
