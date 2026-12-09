//! End-to-end checks of the limits and the refusals of desktop device sign-in.
//!
//! Default run (`PDM_E2E=1`):
//!   1. Start: 200, the user code is `XXXX-XXXX` from the code's alphabet, the device code is 64 hex
//!      characters, `expires_in` is 600 and `interval` is 3.
//!   2. Show, approve and deny without a token: 401.
//!   3. An unknown user code: show, approve and deny give 404 `expired`. An unknown device code
//!      gives 404 `expired` on the poll.
//!   4. After an approval: a second approve, a deny and a show each give 404 `expired`. The poll
//!      still gives the token.
//!   5. After a deny: approve gives 404 `expired`. The poll gives 403.
//!   6. A user cannot revoke another user's device token: 404.
//!   7. The client text loses its control characters, is trimmed and is cut to 80 characters.
//!   8. With `PDM_E2E_DATABASE_URL`: an expired request gives 404 `expired` on approve and on the
//!      poll. Without it, the step prints "skipped".
//!   9. With `PDM_E2E_DATABASE_URL`: a device token past its expiry gets 401 on GET /me. Without it,
//!      the step prints "skipped".
//!
//! Flood run (`PDM_E2E_DEVICE_FLOOD=1` and `PDM_E2E_DATABASE_URL`):
//!   10. Starts are accepted until the global cap of 500 waiting requests. The next start gives
//!       409 `too_many_pending`. Then one expired request is purged at the next start, which frees
//!       one slot. Then the cap applies again. The test removes its own rows at the end.
//!       Run it with `PDM_LOGIN_IP_FAILURES=0`, or the per-address limit refuses the starts first.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE           (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN    an admin's API token (it approves the requests)
//!   PDM_E2E_DATABASE_URL   (optional) the server's database, for steps 8, 9 and 10
//!   PDM_E2E_DEVICE_FLOOD   (optional) set to 1 to run step 10
//!
//! Run against a disposable server, never one people use. Each run makes its own users and
//! requests with a random tag.

use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;

/// The pending cap in crates/pdm-api/src/routes.rs (`DEVICE_LOGIN_MAX_PENDING`). It counts all
/// organizations.
const PENDING_CAP: i64 = 500;

/// The letters of a user code, as in crates/pdm-api/src/routes.rs (`USER_CODE_ALPHABET`).
const USER_CODE_ALPHABET: &str = "BCDFGHJKLMNPQRSTVWXZ23456789";

fn base() -> String {
    std::env::var("PDM_E2E_BASE").unwrap_or_else(|_| "http://127.0.0.1:8080".into())
}

fn admin_token() -> String {
    std::env::var("PDM_E2E_ADMIN_TOKEN").expect("PDM_E2E_ADMIN_TOKEN must be set")
}

/// Whether to run (`PDM_E2E=1`).
fn enabled() -> bool {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return false;
    }
    true
}

fn client() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client")
}

fn new_tag() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// One request. `token` is `None` for the public calls.
async fn send(
    c: &Client,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = c.request(method, format!("{}{path}", base()));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    if let Some(b) = body {
        req = req.json(&b);
    }
    let r = req.send().await.expect("request");
    let status = r.status();
    (status, r.json().await.unwrap_or(Value::Null))
}

/// One start request, with the status as it came back.
async fn start_raw(c: &Client, client_text: &str) -> (StatusCode, Value) {
    send(
        c,
        Method::POST,
        "/auth/device/start",
        None,
        Some(json!({ "client": client_text })),
    )
    .await
}

/// A start that must succeed. Returns the whole answer.
async fn start(c: &Client, client_text: &str) -> Value {
    let (s, v) = start_raw(c, client_text).await;
    assert_eq!(s, StatusCode::OK, "start: {v}");
    v
}

async fn poll(c: &Client, device_code: &str) -> (StatusCode, Value) {
    send(
        c,
        Method::POST,
        "/auth/device/token",
        None,
        Some(json!({ "device_code": device_code })),
    )
    .await
}

/// A new user with a password, made by the admin. Returns (email, password).
async fn create_user(c: &Client, tag: &str) -> (String, String) {
    let email = format!("limits-{tag}-{}@example.test", uuid::Uuid::new_v4());
    let password = format!("pw-{}", uuid::Uuid::new_v4());
    let (s, v) = send(
        c,
        Method::POST,
        "/users",
        Some(&admin_token()),
        Some(json!({ "email": email, "display_name": tag, "role": "editor", "password": password })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "create user: {v}");
    (email, password)
}

/// A web sign-in for the user. Returns its token.
async fn sign_in(c: &Client, email: &str, password: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/auth/login",
        None,
        Some(json!({ "username": email, "password": password })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "sign in: {v}");
    v["token"].as_str().expect("token").to_string()
}

/// The database of the server, when `PDM_E2E_DATABASE_URL` is set.
async fn db_pool() -> Option<sqlx::PgPool> {
    let url = std::env::var("PDM_E2E_DATABASE_URL").ok()?;
    Some(sqlx::PgPool::connect(&url).await.expect("PDM_E2E_DATABASE_URL"))
}

/// Waiting requests, as the server counts them: not collected and not yet expired.
async fn count_pending(pool: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM device_logins WHERE collected_at IS NULL AND expires_at >= now()")
        .fetch_one(pool)
        .await
        .expect("count pending requests")
}

fn user_code_of(v: &Value) -> String {
    v["user_code"].as_str().expect("user_code").to_string()
}

fn device_code_of(v: &Value) -> String {
    v["device_code"].as_str().expect("device_code").to_string()
}

#[tokio::test]
#[ignore]
async fn e2e_device_limits_start_shape() {
    if !enabled() {
        return;
    }
    let c = client();
    let v = start(&c, &format!("limits start {}", new_tag())).await;

    let user_code = user_code_of(&v);
    let chars: Vec<char> = user_code.chars().collect();
    assert_eq!(chars.len(), 9, "XXXX-XXXX: {user_code}");
    assert_eq!(chars[4], '-', "the dash is in the middle: {user_code}");
    for (i, ch) in chars.iter().enumerate() {
        if i != 4 {
            assert!(USER_CODE_ALPHABET.contains(*ch), "letter {i} is outside the alphabet: {user_code}");
        }
    }

    let device_code = device_code_of(&v);
    assert_eq!(device_code.len(), 64, "device code has 64 characters: {device_code}");
    assert!(device_code.chars().all(|ch| ch.is_ascii_hexdigit()), "device code is hex: {device_code}");

    assert_eq!(v["expires_in"], json!(600), "10 minutes: {v}");
    assert_eq!(v["interval"], json!(3), "poll every 3 seconds: {v}");
}

#[tokio::test]
#[ignore]
async fn e2e_device_limits_no_token_is_refused() {
    if !enabled() {
        return;
    }
    let c = client();
    // The code needs no real request: the auth layer refuses first.
    let code = "BCDF-GHJK";
    for (method, path) in [
        (Method::GET, format!("/auth/device/{code}")),
        (Method::POST, format!("/auth/device/{code}/approve")),
        (Method::POST, format!("/auth/device/{code}/deny")),
    ] {
        let (s, v) = send(&c, method, &path, None, None).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{path} without a token: {v}");
    }
}

#[tokio::test]
#[ignore]
async fn e2e_device_limits_unknown_codes_are_expired() {
    if !enabled() {
        return;
    }
    let c = client();
    let admin = admin_token();
    let code = "ZZZZ-BBBB";
    for (method, path) in [
        (Method::GET, format!("/auth/device/{code}")),
        (Method::POST, format!("/auth/device/{code}/approve")),
        (Method::POST, format!("/auth/device/{code}/deny")),
    ] {
        let (s, v) = send(&c, method, &path, Some(&admin), None).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{path}: {v}");
        assert_eq!(v["error"]["code"], json!("not_found"), "{path}: {v}");
        assert_eq!(v["error"]["reason"], json!("expired"), "{path}: {v}");
    }
    // A device code that was never issued.
    let unknown_device = "00".repeat(32);
    let (s, v) = poll(&c, &unknown_device).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "poll with an unknown device code: {v}");
    assert_eq!(v["error"]["reason"], json!("expired"), "{v}");
}

#[tokio::test]
#[ignore]
async fn e2e_device_limits_approved_request_takes_no_more_decisions() {
    if !enabled() {
        return;
    }
    let c = client();
    let admin = admin_token();
    let v = start(&c, &format!("limits approved {}", new_tag())).await;
    let user_code = user_code_of(&v);
    let device_code = device_code_of(&v);

    let (s, v) = send(&c, Method::POST, &format!("/auth/device/{user_code}/approve"), Some(&admin), None).await;
    assert_eq!(s, StatusCode::OK, "approve: {v}");

    let (s, v) = send(&c, Method::POST, &format!("/auth/device/{user_code}/approve"), Some(&admin), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "second approve: {v}");
    assert_eq!(v["error"]["reason"], json!("expired"), "second approve: {v}");

    let (s, v) = send(&c, Method::POST, &format!("/auth/device/{user_code}/deny"), Some(&admin), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "deny after approve: {v}");
    assert_eq!(v["error"]["reason"], json!("expired"), "deny after approve: {v}");

    let (s, v) = send(&c, Method::GET, &format!("/auth/device/{user_code}"), Some(&admin), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "show after approve: {v}");
    assert_eq!(v["error"]["reason"], json!("expired"), "show after approve: {v}");

    // The refused decision did not undo the approval.
    let (s, v) = poll(&c, &device_code).await;
    assert_eq!(s, StatusCode::OK, "the poll still gets the token: {v}");
    assert!(v["token"].is_string(), "{v}");
}

#[tokio::test]
#[ignore]
async fn e2e_device_limits_refused_request_is_forbidden_to_poll() {
    if !enabled() {
        return;
    }
    let c = client();
    let admin = admin_token();
    let v = start(&c, &format!("limits refused {}", new_tag())).await;
    let user_code = user_code_of(&v);
    let device_code = device_code_of(&v);

    let (s, v) = send(&c, Method::POST, &format!("/auth/device/{user_code}/deny"), Some(&admin), None).await;
    assert_eq!(s, StatusCode::OK, "deny: {v}");

    let (s, v) = send(&c, Method::POST, &format!("/auth/device/{user_code}/approve"), Some(&admin), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "approve after deny: {v}");
    assert_eq!(v["error"]["reason"], json!("expired"), "approve after deny: {v}");

    let (s, v) = poll(&c, &device_code).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "poll after deny: {v}");
    assert_eq!(v["error"]["code"], json!("forbidden"), "{v}");
}

#[tokio::test]
#[ignore]
async fn e2e_device_limits_user_cannot_revoke_another_users_device_token() {
    if !enabled() {
        return;
    }
    let c = client();
    let admin = admin_token();
    let tag = new_tag();
    let (email, password) = create_user(&c, &tag).await;
    let owner = sign_in(&c, &email, &password).await;

    let client_text = format!("limits owner {tag}");
    let v = start(&c, &client_text).await;
    let user_code = user_code_of(&v);
    let device_code = device_code_of(&v);

    // The owner approves with the owner's own sign-in, so the token belongs to the owner.
    let (s, v) = send(&c, Method::POST, &format!("/auth/device/{user_code}/approve"), Some(&owner), None).await;
    assert_eq!(s, StatusCode::OK, "owner approves: {v}");
    let (s, v) = poll(&c, &device_code).await;
    assert_eq!(s, StatusCode::OK, "collect: {v}");
    let device_token = v["token"].as_str().expect("token").to_string();

    let (s, v) = send(&c, Method::GET, "/me/tokens", Some(&device_token), None).await;
    assert_eq!(s, StatusCode::OK, "owner's tokens: {v}");
    let token_id = v["tokens"]
        .as_array()
        .expect("tokens")
        .iter()
        .find(|t| t["name"] == json!(format!("Device sign-in: {client_text}")))
        .unwrap_or_else(|| panic!("the device token is listed: {v}"))["id"]
        .as_str()
        .expect("token id")
        .to_string();

    // Another user (the admin) tries to revoke it: not found, and the token stays.
    let (s, v) = send(&c, Method::DELETE, &format!("/me/tokens/{token_id}"), Some(&admin), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "another user revokes: {v}");
    assert_eq!(v["error"]["code"], json!("not_found"), "{v}");

    let (s, v) = send(&c, Method::GET, "/me", Some(&device_token), None).await;
    assert_eq!(s, StatusCode::OK, "the owner's device token still works: {v}");
}

#[tokio::test]
#[ignore]
async fn e2e_device_limits_client_text_is_cleaned() {
    if !enabled() {
        return;
    }
    let c = client();
    let admin = admin_token();
    // Control characters: a bell, a tab and the start of an escape. Then 120 letters, so the
    // cut to 80 characters applies.
    let raw = format!("\u{7}  Bench\tPC\u{1b}{}", "x".repeat(120));
    let v = start(&c, &raw).await;
    let user_code = user_code_of(&v);

    // After the control characters go, the text is "  BenchPC" and 71 letters. The cut keeps
    // 80 characters, and the trim removes the two leading spaces.
    let expected = format!("BenchPC{}", "x".repeat(71));
    assert_eq!(expected.chars().count(), 78, "the expected text is 78 characters");

    let (s, v) = send(&c, Method::GET, &format!("/auth/device/{user_code}"), Some(&admin), None).await;
    assert_eq!(s, StatusCode::OK, "show: {v}");
    assert_eq!(v["client"], json!(expected), "the client text is cleaned: {v}");
}

#[tokio::test]
#[ignore]
async fn e2e_device_limits_expired_request_is_refused() {
    if !enabled() {
        return;
    }
    let Some(pool) = db_pool().await else {
        eprintln!("PDM_E2E_DATABASE_URL not set; skipping the expired request step");
        return;
    };
    let c = client();
    let admin = admin_token();
    let v = start(&c, &format!("limits expired {}", new_tag())).await;
    let user_code = user_code_of(&v);
    let device_code = device_code_of(&v);

    let done = sqlx::query("UPDATE device_logins SET expires_at = now() - interval '1 minute' WHERE user_code = $1")
        .bind(&user_code)
        .execute(&pool)
        .await
        .expect("expire the request");
    assert_eq!(done.rows_affected(), 1, "the request row was found: {user_code}");

    let (s, v) = send(&c, Method::POST, &format!("/auth/device/{user_code}/approve"), Some(&admin), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "approve an expired request: {v}");
    assert_eq!(v["error"]["reason"], json!("expired"), "{v}");

    let (s, v) = poll(&c, &device_code).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "poll an expired request: {v}");
    assert_eq!(v["error"]["reason"], json!("expired"), "{v}");
}

#[tokio::test]
#[ignore]
async fn e2e_device_limits_expired_device_token_is_refused() {
    if !enabled() {
        return;
    }
    let Some(pool) = db_pool().await else {
        eprintln!("PDM_E2E_DATABASE_URL not set; skipping the expired device token step");
        return;
    };
    let c = client();
    let admin = admin_token();
    let tag = new_tag();
    let client_text = format!("limits token {tag}");
    let v = start(&c, &client_text).await;
    let user_code = user_code_of(&v);
    let device_code = device_code_of(&v);

    let (s, v) = send(&c, Method::POST, &format!("/auth/device/{user_code}/approve"), Some(&admin), None).await;
    assert_eq!(s, StatusCode::OK, "approve: {v}");
    let (s, v) = poll(&c, &device_code).await;
    assert_eq!(s, StatusCode::OK, "collect: {v}");
    let device_token = v["token"].as_str().expect("token").to_string();

    let (s, v) = send(&c, Method::GET, "/me", Some(&device_token), None).await;
    assert_eq!(s, StatusCode::OK, "the token works before its expiry: {v}");

    let done = sqlx::query("UPDATE api_tokens SET expires_at = now() - interval '1 minute' WHERE name = $1")
        .bind(format!("Device sign-in: {client_text}"))
        .execute(&pool)
        .await
        .expect("expire the token");
    assert_eq!(done.rows_affected(), 1, "the device token row was found");

    let (s, v) = send(&c, Method::GET, "/me", Some(&device_token), None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "an expired device token: {v}");
}

#[tokio::test]
#[ignore]
async fn e2e_device_limits_pending_cap_and_purge() {
    if std::env::var("PDM_E2E_DEVICE_FLOOD").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E_DEVICE_FLOOD not set; skipping the pending cap check");
        return;
    }
    if !enabled() {
        return;
    }
    let Some(pool) = db_pool().await else {
        eprintln!("PDM_E2E_DATABASE_URL not set; skipping the pending cap check");
        return;
    };
    let c = client();
    let tag = new_tag();
    let text = format!("limits flood {tag}");

    // Other requests may wait already. The cap leaves room for the rest only.
    let baseline = count_pending(&pool).await;
    let room = PENDING_CAP - baseline;
    assert!(room > 0, "the cap is already full: {baseline} waiting");

    let mut first_code: Option<String> = None;
    let mut accepted: i64 = 0;
    let mut refused: Option<(StatusCode, Value)> = None;
    for _ in 0..=room {
        let (s, v) = start_raw(&c, &text).await;
        if s == StatusCode::OK {
            accepted += 1;
            if first_code.is_none() {
                first_code = Some(user_code_of(&v));
            }
        } else {
            refused = Some((s, v));
            break;
        }
    }
    let (s, v) = refused.expect("the cap refused a start");
    assert_eq!(accepted, room, "starts accepted up to the cap of {PENDING_CAP}");
    assert_eq!(s, StatusCode::CONFLICT, "the start past the cap: {v}");
    assert_eq!(v["error"]["reason"], json!("too_many_pending"), "{v}");

    // An expired request is purged at the next start, so that start gets the freed slot.
    let first = first_code.expect("one start was accepted");
    let done = sqlx::query("UPDATE device_logins SET expires_at = now() - interval '1 minute' WHERE user_code = $1")
        .bind(&first)
        .execute(&pool)
        .await
        .expect("expire one request");
    assert_eq!(done.rows_affected(), 1, "the request row was found: {first}");

    let (s, v) = start_raw(&c, &text).await;
    assert_eq!(s, StatusCode::OK, "the purge frees one slot: {v}");
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM device_logins WHERE user_code = $1")
        .bind(&first)
        .fetch_one(&pool)
        .await
        .expect("count the purged request");
    assert_eq!(left, 0, "the expired request was deleted at the start");

    let (s, v) = start_raw(&c, &text).await;
    assert_eq!(s, StatusCode::CONFLICT, "the cap applies again: {v}");
    assert_eq!(v["error"]["reason"], json!("too_many_pending"), "{v}");

    // Remove this run's requests, so the rest of the file starts with its own room.
    sqlx::query("DELETE FROM device_logins WHERE client = $1")
        .bind(&text)
        .execute(&pool)
        .await
        .expect("remove this run's requests");
    assert_eq!(count_pending(&pool).await, baseline, "the waiting count is back to the start");
}
