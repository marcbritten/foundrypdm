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
//!   5. Eight `POST /items/by-path` for one path in eight cases, at once: exactly one item. The
//!      others answer 409 `path_taken`. The project then has one folder and one path row.
//!   6. Six `POST /items/by-path` at once into one folder chain, with the folder names in mixed
//!      case: all answer 2xx. There is one folder per level, and all six items are in the one
//!      `Chain` folder.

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

/// POST /items/by-path with one path. Returns the status and JSON.
async fn add_by_path(c: &Client, token: &str, path: &str) -> (StatusCode, Value) {
    let r = c
        .post(format!("{}/items/by-path", base()))
        .bearer_auth(token)
        .json(&json!({ "path": path }))
        .send()
        .await
        .expect("POST /items/by-path");
    let status = r.status();
    (status, r.json().await.unwrap_or(Value::Null))
}

/// Start one `POST /items/by-path` per path at the same moment. Returns every answer.
async fn add_all_at_once(c: &Client, token: &str, paths: Vec<String>) -> Vec<(StatusCode, Value)> {
    let tasks: Vec<_> = paths
        .into_iter()
        .map(|path| {
            let (c, token) = (c.clone(), token.to_string());
            tokio::spawn(async move { add_by_path(&c, &token, &path).await })
        })
        .collect();
    let mut answers = Vec::new();
    for t in tasks {
        answers.push(t.await.expect("add task"));
    }
    answers
}

/// GET with a path and query. Returns the status and JSON.
async fn get_json(c: &Client, token: &str, path_and_query: &str) -> (StatusCode, Value) {
    let r = c
        .get(format!("{}{path_and_query}", base()))
        .bearer_auth(token)
        .send()
        .await
        .expect("GET");
    let status = r.status();
    (status, r.json().await.unwrap_or(Value::Null))
}

/// POST /projects with a name, as the admin. Returns the project id.
async fn new_project(c: &Client, name: &str) -> String {
    let r = c
        .post(format!("{}/projects", base()))
        .bearer_auth(admin_token())
        .json(&json!({ "name": name }))
        .send()
        .await
        .expect("POST /projects");
    assert!(r.status().is_success(), "POST /projects: {}", r.status());
    r.json::<Value>().await.unwrap()["project"]["id"].as_str().unwrap().to_string()
}

/// The folders of a project, from `GET /projects/{id}/folders`.
async fn folders_of(c: &Client, token: &str, project_id: &str) -> Vec<Value> {
    let (s, v) = get_json(c, token, &format!("/projects/{project_id}/folders")).await;
    assert_eq!(s, StatusCode::OK, "list folders: {v}");
    v["folders"].as_array().cloned().unwrap_or_default()
}

/// Whether a folder row has this name, compared without case.
fn name_is(folder: &Value, name: &str) -> bool {
    folder["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(name))
}

/// The rows of `GET /items/paths` whose path starts with `prefix`, compared without case. Pages
/// through the whole list.
async fn path_rows_with_prefix(c: &Client, token: &str, prefix: &str) -> Vec<Value> {
    let want = prefix.to_lowercase();
    let mut found = Vec::new();
    let mut offset: i64 = 0;
    loop {
        let (s, v) = get_json(c, token, &format!("/items/paths?limit=2000&offset={offset}")).await;
        assert_eq!(s, StatusCode::OK, "list paths: {v}");
        let rows = v["items"].as_array().cloned().unwrap_or_default();
        found.extend(
            rows.iter()
                .filter(|r| r["path"].as_str().is_some_and(|p| p.to_lowercase().starts_with(&want)))
                .cloned(),
        );
        if rows.is_empty() || offset + rows.len() as i64 >= v["total"].as_i64().unwrap_or(0) {
            return found;
        }
        offset += rows.len() as i64;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore]
async fn e2e_races_same_path_in_other_case_added_at_once() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let sfx = suffix();
    let project = format!("PathRace-{sfx}");
    let project_id = new_project(&c, &project).await;

    // 1. Eight adds of one path in eight cases, at once. Exactly one makes the item.
    let cases = [
        "Race/Same.sc",
        "race/same.SC",
        "RACE/SAME.SC",
        "rAcE/sAmE.sc",
        "Race/same.sc",
        "RACE/Same.sc",
        "race/SAME.sc",
        "RaCe/SaMe.Sc",
    ];
    let answers = add_all_at_once(&c, &admin, cases.iter().map(|p| format!("{project}/{p}")).collect()).await;
    assert_eq!(answers.len(), 8, "8 adds ran");
    let won: Vec<&Value> = answers.iter().filter(|(s, _)| s.is_success()).map(|(_, b)| b).collect();
    assert_eq!(won.len(), 1, "exactly one add makes the item: {answers:?}");
    let item_id = won[0]["item"]["id"].as_str().expect("item id").to_string();
    for (s, b) in &answers {
        if !s.is_success() {
            assert!(!s.is_server_error(), "no add answers a 5xx: {s} {b}");
            assert_eq!(*s, StatusCode::CONFLICT, "the other adds are refused with 409: {b}");
            assert_eq!(reason(b), "path_taken", "the refusal names the taken path: {b}");
        }
    }

    // 2. Every case finds the same item.
    for case in cases {
        let (s, v) = get_json(&c, &admin, &format!("/items/by-path?path={project}/{case}")).await;
        assert_eq!(s, StatusCode::OK, "lookup {case}: {v}");
        assert_eq!(v["item"]["id"], json!(item_id), "lookup {case} finds the item: {v}");
    }

    // 3. The project has one folder, Race in any case, and one path row for the path.
    let folders = folders_of(&c, &admin, &project_id).await;
    assert_eq!(folders.len(), 1, "one folder in the project: {folders:?}");
    assert!(name_is(&folders[0], "Race"), "the folder is named Race: {folders:?}");
    let rows = path_rows_with_prefix(&c, &admin, &format!("{project}/")).await;
    assert_eq!(rows.len(), 1, "one path row for the path: {rows:?}");
    assert_eq!(rows[0]["item_id"], json!(item_id), "{rows:?}");
    assert_eq!(
        rows[0]["path"].as_str().unwrap_or("").to_lowercase(),
        format!("{project}/race/same.sc").to_lowercase(),
        "{rows:?}"
    );

    // 4. Six adds at once into one folder chain, with the folder names in mixed case.
    let files = [
        "New/Chain/f0.sc",
        "new/chain/f1.sc",
        "NEW/CHAIN/f2.sc",
        "New/chain/f3.sc",
        "new/Chain/f4.sc",
        "NEW/Chain/f5.sc",
    ];
    let answers = add_all_at_once(&c, &admin, files.iter().map(|p| format!("{project}/{p}")).collect()).await;
    for (s, b) in &answers {
        assert!(s.is_success(), "a parallel add answered {s}: {b}");
    }

    // One folder per level: Race, New at the top, and Chain under New.
    let folders = folders_of(&c, &admin, &project_id).await;
    assert_eq!(folders.len(), 3, "Race, New and Chain, one folder each: {folders:?}");
    let new_folder = folders
        .iter()
        .find(|f| f["parent_id"].is_null() && name_is(f, "New"))
        .expect("one New folder at the top");
    let chain = folders
        .iter()
        .find(|f| f["parent_id"] == new_folder["id"] && name_is(f, "Chain"))
        .expect("one Chain folder under New");
    for (s, b) in &answers {
        assert_eq!(b["item"]["folder_id"], chain["id"], "the item is in the Chain folder ({s}): {b}");
    }
    let rows = path_rows_with_prefix(&c, &admin, &format!("{project}/new/chain/")).await;
    assert_eq!(rows.len(), 6, "six path rows under the chain: {rows:?}");
}
