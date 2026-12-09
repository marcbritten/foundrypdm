//! End-to-end checks of the sign-in throttle: wrong passwords wait, a clear by an administrator,
//! the same answers for an unknown account, and the input limits of `POST /auth/login`.
//!
//! What it checks (numbered as the tests run):
//!   1. Five wrong passwords for a fresh account are 401 each. The sixth attempt is 429 with a
//!      `Retry-After` header (1 to 30 seconds) and a message that says when to try again. The right
//!      password waits too. (The hold at 100 failures is not reached here. That needs more failures
//!      than one run may make.)
//!   2. An unknown account gets the same status codes in the same order as the account in check 1.
//!   3. An administrator clears the lock: `cleared` is true, a second clear says false, and the right
//!      password signs in.
//!   4. An editor cannot clear a lock (403). An unknown user id gives 404.
//!   5. A 5000-byte username and a 100000-character password each give 401 (not 500 and not 413).
//!      The account with the long password is not held: its right password signs in.
//!   6. A successful sign-in resets the count: two failures, a sign-in, then four failures with no 429.
//!      The fifth failure starts the wait again, and the sixth attempt is 429.
//!
//! The defaults are used. The file makes 24 failed sign-ins in one run, under the 25 this file may
//! use. A per-address limit (`PDM_LOGIN_IP_FAILURES`, 100 in 15 minutes) counts the same failures.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE           (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN    an admin's API token (it creates the accounts and clears the locks)
//!
//! Run against a disposable server with the default sign-in settings.

use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;

/// The status codes of a fresh account's wrong passwords and the next attempt.
/// The fifth failure starts a 30 second wait (`PDM_LOGIN_FREE_ATTEMPTS` 5, `PDM_LOGIN_BASE_WAIT_SECS` 30).
const LOCK_SEQUENCE: [u16; 6] = [401, 401, 401, 401, 401, 429];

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
    Client::builder().timeout(Duration::from_secs(30)).build().expect("client")
}

fn tag() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..10].to_string()
}

/// One request. `token` is `None` for the public calls.
async fn send(c: &Client, method: Method, path: &str, token: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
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

/// One sign-in attempt: the status, the error code, the `Retry-After` header and the token.
struct Attempt {
    status: StatusCode,
    code: String,
    retry_after: Option<u64>,
    message: String,
    token: Option<String>,
}

async fn login(c: &Client, username: &str, password: &str) -> Attempt {
    let r = c
        .post(format!("{}/auth/login", base()))
        .json(&json!({ "username": username, "password": password }))
        .send()
        .await
        .expect("POST /auth/login");
    let status = r.status();
    let retry_after = r
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let v: Value = r.json().await.unwrap_or(Value::Null);
    Attempt {
        status,
        code: v["error"]["code"].as_str().unwrap_or("").to_string(),
        retry_after,
        message: v["error"]["message"].as_str().unwrap_or("").to_string(),
        token: v["token"].as_str().map(str::to_string),
    }
}

/// A new user with a password, made by the admin. Returns (user id, email, password).
async fn create_user(c: &Client, tag: &str, role: &str) -> (String, String, String) {
    let email = format!("lock-{tag}-{}@example.test", uuid::Uuid::new_v4());
    let password = format!("pw-{tag}");
    let (s, v) = send(
        c,
        Method::POST,
        "/users",
        Some(&admin_token()),
        Some(json!({ "email": email, "display_name": tag, "role": role, "password": password })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "create user: {v}");
    (v["user"]["id"].as_str().expect("user id").to_string(), email, password)
}

/// Wrong passwords until the account waits. Returns the codes of the attempts, with the last one.
async fn fail_until_wait(c: &Client, username: &str) -> Vec<Attempt> {
    let mut out = Vec::new();
    for i in 0..LOCK_SEQUENCE.len() {
        out.push(login(c, username, &format!("wrong-{i}-{}", tag())).await);
    }
    out
}

fn assert_lock_answer(last: &Attempt) {
    assert_eq!(last.status, StatusCode::TOO_MANY_REQUESTS, "the sixth attempt waits: {}", last.message);
    assert_eq!(last.code, "too_many_requests", "{}", last.message);
    let secs = last.retry_after.expect("the wait has a Retry-After header");
    assert!((1..=30).contains(&secs), "Retry-After is within the 30 second wait: {secs}");
    assert!(last.message.contains("Try again in"), "the message says when to try again: {}", last.message);
}

#[tokio::test]
#[ignore]
async fn wrong_passwords_wait_after_five_failures() {
    if !enabled() {
        return;
    }
    let c = client();
    let (_id, email, password) = create_user(&c, &tag(), "editor").await;
    let attempts = fail_until_wait(&c, &email).await;
    let codes: Vec<u16> = attempts.iter().map(|a| a.status.as_u16()).collect();
    assert_eq!(codes, LOCK_SEQUENCE, "five failures, then a wait");
    for a in &attempts[..5] {
        assert_eq!(a.code, "bad_credentials", "a wrong password: {}", a.message);
    }
    assert_lock_answer(&attempts[5]);

    // The wait holds even for the right password.
    let right = login(&c, &email, &password).await;
    assert_eq!(right.status, StatusCode::TOO_MANY_REQUESTS, "the right password waits too: {}", right.message);
}

#[tokio::test]
#[ignore]
async fn an_unknown_account_gets_the_same_answers() {
    if !enabled() {
        return;
    }
    let c = client();
    let unknown = format!("nobody-{}@example.test", tag());
    let attempts = fail_until_wait(&c, &unknown).await;
    let codes: Vec<u16> = attempts.iter().map(|a| a.status.as_u16()).collect();
    assert_eq!(codes, LOCK_SEQUENCE, "an unknown account has the same sequence as a real one");
    for a in &attempts[..5] {
        assert_eq!(a.code, "bad_credentials", "the same code as a wrong password: {}", a.message);
    }
    assert_lock_answer(&attempts[5]);
}

#[tokio::test]
#[ignore]
async fn an_admin_clears_a_lock() {
    if !enabled() {
        return;
    }
    let c = client();
    let (id, email, password) = create_user(&c, &tag(), "editor").await;
    let attempts = fail_until_wait(&c, &email).await;
    assert_lock_answer(&attempts[5]);

    let clear = format!("/users/{id}/sign-in-lock");
    let (s, v) = send(&c, Method::DELETE, &clear, Some(&admin_token()), None).await;
    assert_eq!(s, StatusCode::OK, "clear the lock: {v}");
    assert_eq!(v["cleared"], true, "the first clear removes the lock: {v}");

    let (s, v) = send(&c, Method::DELETE, &clear, Some(&admin_token()), None).await;
    assert_eq!(s, StatusCode::OK, "clear again: {v}");
    assert_eq!(v["cleared"], false, "a second clear finds nothing: {v}");

    let ok = login(&c, &email, &password).await;
    assert_eq!(ok.status, StatusCode::OK, "the right password signs in after the clear: {}", ok.message);
    assert!(ok.token.is_some(), "the sign-in answers a token");
}

#[tokio::test]
#[ignore]
async fn an_editor_cannot_clear_a_lock_and_an_unknown_user_is_not_found() {
    if !enabled() {
        return;
    }
    let c = client();
    let tag = tag();
    let (_ed_id, ed_email, ed_password) = create_user(&c, &format!("ed-{tag}"), "editor").await;
    let ed = login(&c, &ed_email, &ed_password).await;
    assert_eq!(ed.status, StatusCode::OK, "the editor signs in: {}", ed.message);
    let ed_token = ed.token.expect("token");
    let (target_id, _email, _pw) = create_user(&c, &tag, "viewer").await;

    let (s, v) = send(
        &c,
        Method::DELETE,
        &format!("/users/{target_id}/sign-in-lock"),
        Some(&ed_token),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "an editor cannot clear a lock: {v}");
    assert_eq!(v["error"]["code"], "forbidden", "{v}");

    let unknown = uuid::Uuid::new_v4();
    let (s, v) = send(&c, Method::DELETE, &format!("/users/{unknown}/sign-in-lock"), Some(&admin_token()), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "an unknown user id: {v}");
    assert_eq!(v["error"]["code"], "not_found", "{v}");
}

#[tokio::test]
#[ignore]
async fn a_long_username_or_password_is_401_and_holds_nothing() {
    if !enabled() {
        return;
    }
    let c = client();
    let long_name = "u".repeat(5000);
    let a = login(&c, &long_name, "any-password").await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED, "a 5000-byte username: {}", a.message);
    assert_eq!(a.code, "bad_credentials", "{}", a.message);

    let (_id, email, password) = create_user(&c, &tag(), "viewer").await;
    let long_password = "p".repeat(100_000);
    let b = login(&c, &email, &long_password).await;
    assert_eq!(b.status, StatusCode::UNAUTHORIZED, "a 100000-character password: {}", b.message);
    assert_eq!(b.code, "bad_credentials", "{}", b.message);

    // One failure does not hold the account.
    let ok = login(&c, &email, &password).await;
    assert_eq!(ok.status, StatusCode::OK, "the account is not held: {}", ok.message);
}

#[tokio::test]
#[ignore]
async fn a_good_sign_in_resets_the_count() {
    if !enabled() {
        return;
    }
    let c = client();
    let (_id, email, password) = create_user(&c, &tag(), "viewer").await;

    for i in 0..2 {
        let a = login(&c, &email, &format!("early-{i}-{}", tag())).await;
        assert_eq!(a.status, StatusCode::UNAUTHORIZED, "early failure {i}: {}", a.message);
    }
    let ok = login(&c, &email, &password).await;
    assert_eq!(ok.status, StatusCode::OK, "the right password signs in: {}", ok.message);

    // Five more failures count from one again. The first four get no wait.
    for i in 0..4 {
        let a = login(&c, &email, &format!("after-{i}-{}", tag())).await;
        assert_eq!(a.status, StatusCode::UNAUTHORIZED, "after the sign-in, failure {i} is not a wait: {}", a.message);
    }
    let fifth = login(&c, &email, &format!("after-4-{}", tag())).await;
    assert_eq!(fifth.status, StatusCode::UNAUTHORIZED, "the fifth failure after the sign-in: {}", fifth.message);
    let sixth = login(&c, &email, &format!("after-5-{}", tag())).await;
    assert_lock_answer(&sixth);
}
