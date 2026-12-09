//! End-to-end races: the same request sent at the same moment.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE           (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN    an admin token (it makes the test users and projects)
//!
//! Each test makes its own users and data, with a uuid in the names, so the tests can run again
//! on the same server.
//!
//! Checks:
//!   1. 16 uploads of the same bytes at once all answer 2xx with the same sha256.
//!   2. Two check-ins on one lease, from one base, at once: exactly one new version. The other
//!      answers 409 `stale_base`.
//!   3. Two editors on two workstations check out a free item at once: exactly one holds the
//!      lease. The other answers 409 `held_elsewhere`.
//!   4. Eight collects of one approved device sign-in at once: exactly one token. The others
//!      answer 404 `expired`. A user turned off after approval gets 403 and no token.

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

fn client() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client")
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex::encode(h.finalize())
}

/// A short unique suffix for names and e-mail addresses.
fn suffix() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

/// The error reason of a refused request (`error.reason`), or "" when it has none.
fn reason(body: &Value) -> &str {
    body["error"]["reason"].as_str().unwrap_or("")
}

async fn create_user_and_token(c: &Client, email: &str, name: &str, role: &str) -> (String, String) {
    let r = c
        .post(format!("{}/users", base()))
        .bearer_auth(admin_token())
        .json(&json!({ "email": email, "display_name": name, "role": role }))
        .send()
        .await
        .expect("POST /users");
    assert!(r.status().is_success(), "create user {email}: {}", r.status());
    let body: Value = r.json().await.expect("user JSON");
    let user_id = body["user"]["id"].as_str().unwrap().to_string();

    let r2 = c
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

/// A new project with one item, made by the editor with the given token. Returns the item id.
async fn new_item(c: &Client, editor_token: &str, sfx: &str) -> String {
    let r = c
        .post(format!("{}/projects", base()))
        .bearer_auth(admin_token())
        .json(&json!({ "name": format!("e2e-races-{sfx}"), "description": "E2E races" }))
        .send()
        .await
        .expect("POST /projects");
    assert!(r.status().is_success(), "POST /projects: {}", r.status());
    let project_id = r.json::<Value>().await.unwrap()["project"]["id"].as_str().unwrap().to_string();

    let r = c
        .post(format!("{}/projects/{project_id}/items", base()))
        .bearer_auth(editor_token)
        .json(&json!({ "description": "E2E race part", "classification": "BE" }))
        .send()
        .await
        .expect("POST items");
    assert!(r.status().is_success(), "create item: {}", r.status());
    r.json::<Value>().await.unwrap()["item"]["id"].as_str().unwrap().to_string()
}

/// `PUT /blobs` with the given bytes. Returns the sha256 the server names.
async fn upload(c: &Client, token: &str, bytes: &[u8]) -> String {
    let r = c
        .put(format!("{}/blobs", base()))
        .bearer_auth(token)
        .header("Content-Type", "application/octet-stream")
        .body(bytes.to_vec())
        .send()
        .await
        .expect("PUT /blobs");
    assert!(r.status().is_success(), "PUT /blobs: {}", r.status());
    r.json::<Value>().await.unwrap()["blob"]["sha256"].as_str().unwrap().to_string()
}

/// `POST /items/{id}/checkout` for the given workstation. Returns the status and JSON.
async fn checkout(c: &Client, token: &str, item_id: &str, ws: &str) -> (StatusCode, Value) {
    let r = c
        .post(format!("{}/items/{item_id}/checkout", base()))
        .bearer_auth(token)
        .json(&json!({ "workstation": ws, "session": "" }))
        .send()
        .await
        .expect("POST checkout");
    let status = r.status();
    (status, r.json().await.unwrap_or(Value::Null))
}

/// `POST /items/{id}/checkin`. Returns the status and JSON.
async fn checkin(c: &Client, token: &str, item_id: &str, body: Value) -> (StatusCode, Value) {
    let r = c
        .post(format!("{}/items/{item_id}/checkin", base()))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .expect("POST checkin");
    let status = r.status();
    (status, r.json().await.unwrap_or(Value::Null))
}

/// `GET /items/{id}` as the given token sees it. Returns the JSON.
async fn item_answer(c: &Client, token: &str, item_id: &str) -> Value {
    let r = c
        .get(format!("{}/items/{item_id}", base()))
        .bearer_auth(token)
        .send()
        .await
        .expect("GET /items/{id}");
    assert_eq!(r.status(), StatusCode::OK, "GET /items/{item_id}");
    r.json().await.expect("item JSON")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore]
async fn e2e_races_same_bytes_uploaded_at_once() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let sfx = suffix();
    let (_uid, token) = create_user_and_token(&c, &format!("race-up-{sfx}@test.dev"), "Up", "editor").await;

    let mut bytes = format!("race upload {sfx}\n").into_bytes();
    bytes.resize(1_000_000, b'r');
    let expected = sha256_hex(&bytes);

    let tasks: Vec<_> = (0..16)
        .map(|_| {
            let c = c.clone();
            let token = token.clone();
            let bytes = bytes.clone();
            tokio::spawn(async move {
                let r = c
                    .put(format!("{}/blobs", base()))
                    .bearer_auth(token)
                    .header("Content-Type", "application/octet-stream")
                    .body(bytes)
                    .send()
                    .await
                    .expect("PUT /blobs");
                let status = r.status();
                (status, r.json::<Value>().await.unwrap_or(Value::Null))
            })
        })
        .collect();

    let mut answers = Vec::new();
    for t in tasks {
        answers.push(t.await.expect("upload task"));
    }
    assert_eq!(answers.len(), 16, "16 uploads ran");
    for (status, body) in &answers {
        assert!(status.is_success(), "a parallel upload answered {status}: {body}");
        assert_eq!(body["blob"]["sha256"], json!(expected), "every upload names the same blob: {body}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore]
async fn e2e_races_two_check_ins_on_one_lease() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let sfx = suffix();
    let (_uid, token) = create_user_and_token(&c, &format!("race-ci-{sfx}@test.dev"), "Cia", "editor").await;
    let item_id = new_item(&c, &token, &sfx).await;

    // Version 1: the first check-in makes it. The lease ends with the check-in.
    let sha_v1 = upload(&c, &token, format!("race v1 {sfx}").as_bytes()).await;
    let (s, b) = checkout(&c, &token, &item_id, "race-a").await;
    assert_eq!(s, StatusCode::OK, "checkout for v1: {b}");
    let (s, b) = checkin(
        &c,
        &token,
        &item_id,
        json!({ "sha256": sha_v1, "base_version": null, "filename": "race.solvecraft", "workstation": "race-a" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "check-in v1: {b}");

    // A new lease from v1. The holder keeps the lease in both check-ins, so the second one
    // reaches the base check and not the lease check.
    let before = item_answer(&c, &token, &item_id).await;
    let versions_before = before["versions"].as_array().map_or(0, |v| v.len());
    assert_eq!(versions_before, 1, "one version before the race");
    let base_seq = before["head_version"]["seq"].as_i64().expect("head seq");
    let (s, b) = checkout(&c, &token, &item_id, "race-a").await;
    assert_eq!(s, StatusCode::OK, "checkout from v1: {b}");

    let sha_x = upload(&c, &token, format!("race x {sfx}").as_bytes()).await;
    let sha_y = upload(&c, &token, format!("race y {sfx}").as_bytes()).await;
    let tasks: Vec<_> = [sha_x, sha_y]
        .into_iter()
        .map(|sha| {
            let c = c.clone();
            let token = token.clone();
            let item_id = item_id.clone();
            tokio::spawn(async move {
                checkin(
                    &c,
                    &token,
                    &item_id,
                    json!({
                        "sha256": sha,
                        "base_version": base_seq,
                        "filename": "race.solvecraft",
                        "workstation": "race-a",
                        "keep_lease": true
                    }),
                )
                .await
            })
        })
        .collect();

    let mut answers = Vec::new();
    for t in tasks {
        answers.push(t.await.expect("check-in task"));
    }
    let made = answers.iter().filter(|(s, _)| *s == StatusCode::OK).count();
    assert_eq!(made, 1, "exactly one check-in makes a version: {answers:?}");
    for (s, b) in &answers {
        if *s != StatusCode::OK {
            assert_eq!(*s, StatusCode::CONFLICT, "the other check-in is refused with 409: {b}");
            assert_eq!(reason(b), "stale_base", "the refusal names the stale base: {b}");
        }
    }

    let after = item_answer(&c, &token, &item_id).await;
    let versions_after = after["versions"].as_array().map_or(0, |v| v.len());
    assert_eq!(versions_after, versions_before + 1, "the item has exactly one new version");
    assert_eq!(after["head_version"]["seq"].as_i64(), Some(base_seq + 1), "the head moved by one save");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore]
async fn e2e_races_two_holders_check_out_at_once() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let sfx = suffix();
    let (uid_a, token_a) = create_user_and_token(&c, &format!("race-ha-{sfx}@test.dev"), "Hana", "editor").await;
    let (uid_b, token_b) = create_user_and_token(&c, &format!("race-hb-{sfx}@test.dev"), "Hugo", "editor").await;
    let item_id = new_item(&c, &token_a, &sfx).await;

    let ta = {
        let (c, token, item_id) = (c.clone(), token_a.clone(), item_id.clone());
        tokio::spawn(async move { checkout(&c, &token, &item_id, "race-pc-1").await })
    };
    let tb = {
        let (c, token, item_id) = (c.clone(), token_b.clone(), item_id.clone());
        tokio::spawn(async move { checkout(&c, &token, &item_id, "race-pc-2").await })
    };
    let (sa, ba) = ta.await.expect("checkout task a");
    let (sb, bb) = tb.await.expect("checkout task b");

    let (winner_uid, winner_ws, loser) = match (sa, sb) {
        (StatusCode::OK, StatusCode::CONFLICT) => (uid_a.clone(), "race-pc-1", bb),
        (StatusCode::CONFLICT, StatusCode::OK) => (uid_b.clone(), "race-pc-2", ba),
        other => panic!("exactly one checkout gets the lease, got {other:?}: {ba} / {bb}"),
    };
    assert_eq!(reason(&loser), "held_elsewhere", "the other checkout is refused: {loser}");
    assert!(loser["lock"]["user_id"].is_string(), "the refusal names the holder: {loser}");

    let v = item_answer(&c, &token_a, &item_id).await;
    assert_eq!(v["lease"]["user_id"], json!(winner_uid), "the lease holder is the winner");
    assert_eq!(v["lease"]["workstation"], json!(winner_ws), "the lease names the winning workstation");
}

/// POST /auth/device/start for the given client text. Returns (device_code, user_code).
async fn device_start(c: &Client, client_text: &str) -> (String, String) {
    let r = c
        .post(format!("{}/auth/device/start", base()))
        .json(&json!({ "client": client_text }))
        .send()
        .await
        .expect("device start");
    assert_eq!(r.status(), StatusCode::OK, "device start");
    let v: Value = r.json().await.expect("start JSON");
    (
        v["device_code"].as_str().expect("device_code").to_string(),
        v["user_code"].as_str().expect("user_code").to_string(),
    )
}

/// POST /auth/device/{user_code}/approve as the given user.
async fn device_approve(c: &Client, token: &str, user_code: &str) {
    let r = c
        .post(format!("{}/auth/device/{user_code}/approve", base()))
        .bearer_auth(token)
        .send()
        .await
        .expect("device approve");
    assert_eq!(r.status(), StatusCode::OK, "approve {user_code}");
}

/// POST /auth/device/token with the device code. Returns the status and JSON.
async fn device_collect(c: &Client, device_code: &str) -> (StatusCode, Value) {
    let r = c
        .post(format!("{}/auth/device/token", base()))
        .json(&json!({ "device_code": device_code }))
        .send()
        .await
        .expect("device token");
    let status = r.status();
    (status, r.json().await.unwrap_or(Value::Null))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore]
async fn e2e_races_device_collect_at_once() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let sfx = suffix();

    // Part 1: eight collects at once. One gets the token.
    let (uid, token) = create_user_and_token(&c, &format!("race-dev-{sfx}@test.dev"), "Dev", "editor").await;
    let (device_code, user_code) = device_start(&c, "e2e races").await;
    device_approve(&c, &token, &user_code).await;

    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let c = c.clone();
            let device_code = device_code.clone();
            tokio::spawn(async move { device_collect(&c, &device_code).await })
        })
        .collect();
    let mut answers = Vec::new();
    for t in tasks {
        answers.push(t.await.expect("collect task"));
    }
    let won: Vec<&(StatusCode, Value)> = answers.iter().filter(|(s, _)| *s == StatusCode::OK).collect();
    assert_eq!(won.len(), 1, "exactly one collect gets a token: {answers:?}");
    assert!(won[0].1["token"].as_str().is_some_and(|t| t.starts_with("pdm_")), "the winner has a token");
    assert_eq!(won[0].1["user"]["id"], json!(uid), "the token is for the approving user");
    for (s, b) in &answers {
        if *s != StatusCode::OK {
            assert_eq!(*s, StatusCode::NOT_FOUND, "a losing collect is 404: {b}");
            assert_eq!(reason(b), "expired", "a losing collect says expired: {b}");
            assert!(b.get("token").is_none(), "a losing collect has no token: {b}");
        }
    }

    // Part 2: approved, then the user is turned off before the collect. No token.
    let (uid2, token2) = create_user_and_token(&c, &format!("race-off-{sfx}@test.dev"), "Off", "editor").await;
    let (device_code2, user_code2) = device_start(&c, "e2e races off").await;
    device_approve(&c, &token2, &user_code2).await;

    let r = c
        .put(format!("{}/users/{uid2}", base()))
        .bearer_auth(admin_token())
        .json(&json!({ "active": false }))
        .send()
        .await
        .expect("PUT /users/{id}");
    assert!(r.status().is_success(), "deactivate the user: {}", r.status());

    let (s, b) = device_collect(&c, &device_code2).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a turned-off user is refused: {b}");
    assert!(b.get("token").is_none(), "a turned-off user gets no token: {b}");
}
