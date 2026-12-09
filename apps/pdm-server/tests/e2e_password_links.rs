//! End-to-end checks of the admin password link: an administrator makes a one-time link for a user,
//! the user checks it and chooses a password with it, and the link stops working after that.
//!
//! What it checks (numbered as the tests run):
//!   1. An admin makes a link with `send: false`. With no portal address the answer is a 400 that
//!      names the portal address. With the portal address set it is 200, with purpose, `emailed`
//!      false and the link.
//!   2. The link check says the email and the purpose. (The check has no `password_min_length`:
//!      the server does not send one.)
//!   3. A too-short password (3 bytes) is refused with 422, and the link still works after that.
//!   4. A good password sets the password with the link (200). The new password signs in, the old
//!      one does not, and a second use or check of the link is `link_unusable`.
//!   5. A replaced link (a second link for the same user) makes the first one unusable. An unknown
//!      or malformed token is `link_unusable` too.
//!   6. Five uses of one link at the same time: exactly one 200, the rest `link_unusable`.
//!   7. A disabled user gets no new link (400, "disabled"), and an existing link is `link_unusable`.
//!   8. An editor cannot make a link (403).
//!   9. The link token is not in the audit trail (`GET /audit`).
//!  10. With PDM_E2E_DATABASE_URL: an expired link is `link_unusable`. Without it the test says
//!      "skipped".
//!
//! The portal address is the `login_url` in the organization's mail settings (PUT /settings/mail).
//! `PDM_PUBLIC_URL` does not set it. So the run needs no server setting. The tests set the address
//! and clear it again, so they take one lock and run one at a time.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE           (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN    an admin's API token (the links and the settings are the admin's)
//!   PDM_E2E_DATABASE_URL   optional, for test 10 only
//!
//! Run against a disposable server. It changes the mail portal address of the admin's organization.

use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::OnceLock;
use std::time::Duration;

/// The portal address the tests set. The server only puts it in the link text.
const PORTAL: &str = "http://127.0.0.1/";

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

/// The portal address lock. The tests of this file take turns, because they share one setting.
async fn portal_guard() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(())).lock().await
}

/// Sets the organization's portal address (`""` clears it).
async fn set_portal(c: &Client, login_url: &str) {
    let (s, v) = send(c, Method::PUT, "/settings/mail", Some(&admin_token()), Some(json!({ "login_url": login_url }))).await;
    assert_eq!(s, StatusCode::OK, "set the portal address: {v}");
    assert_eq!(v["login_url"], login_url, "the portal address is saved");
}

/// A new user, with a password when one is given. Returns (user id, email).
async fn create_user(c: &Client, tag: &str, password: Option<&str>, role: &str) -> (String, String) {
    let email = format!("pwlink-{tag}-{}@example.test", uuid::Uuid::new_v4());
    let mut body = json!({ "email": email, "display_name": tag, "role": role });
    if let Some(pw) = password {
        body["password"] = json!(pw);
    }
    let (s, v) = send(c, Method::POST, "/users", Some(&admin_token()), Some(body)).await;
    assert_eq!(s, StatusCode::OK, "create user: {v}");
    (v["user"]["id"].as_str().expect("user id").to_string(), email)
}

/// Signs in with a password. Returns the answer.
async fn sign_in(c: &Client, email: &str, password: &str) -> (StatusCode, Value) {
    send(c, Method::POST, "/auth/login", None, Some(json!({ "username": email, "password": password }))).await
}

/// Makes a link with `send: false` for the user. Returns the answer.
async fn make_link(c: &Client, user_id: &str) -> (StatusCode, Value) {
    send(
        c,
        Method::POST,
        &format!("/users/{user_id}/password-link"),
        Some(&admin_token()),
        Some(json!({ "send": false })),
    )
    .await
}

/// Makes a link with the portal address set. Returns (the link, the token).
async fn fresh_link(c: &Client, user_id: &str) -> (String, String) {
    let (s, v) = make_link(c, user_id).await;
    assert_eq!(s, StatusCode::OK, "make a link: {v}");
    let link = v["link"].as_str().expect("link").to_string();
    let token = token_in(&link);
    (link, token)
}

/// The token after `pw=` in a link.
fn token_in(link: &str) -> String {
    link.rsplit_once("pw=").expect("the link holds pw=").1.to_string()
}

/// The link check for a token.
async fn check(c: &Client, token: &str) -> (StatusCode, Value) {
    send(c, Method::POST, "/auth/password-link/check", None, Some(json!({ "token": token }))).await
}

/// Chooses a password with a link.
async fn use_link(c: &Client, token: &str, password: &str) -> (StatusCode, Value) {
    send(c, Method::POST, "/auth/password-link", None, Some(json!({ "token": token, "password": password }))).await
}

fn code_of(v: &Value) -> &str {
    v["error"]["code"].as_str().unwrap_or("")
}

#[tokio::test]
#[ignore]
async fn admin_makes_a_link_with_and_without_a_portal_address() {
    if !enabled() {
        return;
    }
    let c = client();
    let _portal = portal_guard().await;
    let (user_id, _email) = create_user(&c, &tag(), None, "viewer").await;

    // No portal address: the link has no address to point to, so the answer is refused.
    set_portal(&c, "").await;
    let (s, v) = make_link(&c, &user_id).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "no portal address: {v}");
    assert_eq!(code_of(&v), "bad_request", "{v}");
    let message = v["error"]["message"].as_str().unwrap_or("");
    assert!(message.contains("portal address"), "the message names the portal address: {message}");

    // With the portal address set, the link is made and returned, not mailed.
    set_portal(&c, PORTAL).await;
    let (s, v) = make_link(&c, &user_id).await;
    assert_eq!(s, StatusCode::OK, "link made: {v}");
    assert_eq!(v["purpose"], "invite", "a user with no password gets an invitation: {v}");
    assert_eq!(v["emailed"], false, "send false mails nothing: {v}");
    assert!(v["expires_at"].is_string(), "the answer says when the link stops working: {v}");
    let link = v["link"].as_str().expect("the link is in the answer");
    assert!(link.starts_with("http://127.0.0.1/#pw="), "the link points to the portal: {link}");
    let token = token_in(link);
    assert_eq!(token.len(), 64, "the token is 64 hex characters");
    assert!(token.bytes().all(|b| b.is_ascii_hexdigit()), "the token is hex: {token}");
}

#[tokio::test]
#[ignore]
async fn link_check_says_the_email_and_the_purpose() {
    if !enabled() {
        return;
    }
    let c = client();
    let _portal = portal_guard().await;
    set_portal(&c, PORTAL).await;
    let (user_id, email) = create_user(&c, &tag(), Some("first-pass-0"), "viewer").await;
    // The user has a password already, so the link is a new-password link.
    let (_link, token) = fresh_link(&c, &user_id).await;
    let (s, v) = check(&c, &token).await;
    assert_eq!(s, StatusCode::OK, "check: {v}");
    assert_eq!(v["email"], email, "the check names the user: {v}");
    assert_eq!(v["purpose"], "reset", "a user with a password gets a new-password link: {v}");
}

#[tokio::test]
#[ignore]
async fn a_short_password_is_refused_and_the_link_still_works() {
    if !enabled() {
        return;
    }
    let c = client();
    let _portal = portal_guard().await;
    set_portal(&c, PORTAL).await;
    let (user_id, _email) = create_user(&c, &tag(), None, "viewer").await;
    let (_link, token) = fresh_link(&c, &user_id).await;

    // The server checks a password of 4 bytes or more (not 8).
    let (s, v) = use_link(&c, &token, "abc").await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "3 bytes is too short: {v}");
    assert_eq!(code_of(&v), "validation", "{v}");

    // The refusal does not use the link.
    let (s, v) = check(&c, &token).await;
    assert_eq!(s, StatusCode::OK, "the link still works after a refused password: {v}");
    let (s, v) = use_link(&c, &token, "good-pass-1").await;
    assert_eq!(s, StatusCode::OK, "the link works with a good password: {v}");
}

#[tokio::test]
#[ignore]
async fn a_good_password_sets_the_password_once() {
    if !enabled() {
        return;
    }
    let c = client();
    let _portal = portal_guard().await;
    set_portal(&c, PORTAL).await;
    let tag = tag();
    let old = format!("old-{tag}");
    let new = format!("new-{tag}");
    let (user_id, email) = create_user(&c, &tag, Some(&old), "viewer").await;
    let (_link, token) = fresh_link(&c, &user_id).await;

    let (s, v) = use_link(&c, &token, &new).await;
    assert_eq!(s, StatusCode::OK, "the good password sets: {v}");
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["email"], email, "{v}");

    let (s, v) = sign_in(&c, &email, &new).await;
    assert_eq!(s, StatusCode::OK, "the new password signs in: {v}");
    assert!(v["token"].is_string(), "a sign-in answers a token");
    let (s, v) = sign_in(&c, &email, &old).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "the old password does not sign in: {v}");
    assert_eq!(code_of(&v), "bad_credentials", "{v}");

    let (s, v) = use_link(&c, &token, &format!("again-{tag}")).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "a second use is refused: {v}");
    assert_eq!(code_of(&v), "link_unusable", "{v}");
    let (s, v) = check(&c, &token).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "a used link does not check: {v}");
    assert_eq!(code_of(&v), "link_unusable", "{v}");
}

#[tokio::test]
#[ignore]
async fn a_replaced_or_unknown_link_is_unusable() {
    if !enabled() {
        return;
    }
    let c = client();
    let _portal = portal_guard().await;
    set_portal(&c, PORTAL).await;
    let (user_id, _email) = create_user(&c, &tag(), Some("first-pass-0"), "viewer").await;
    let (_first, first_token) = fresh_link(&c, &user_id).await;
    let (_second, second_token) = fresh_link(&c, &user_id).await;

    // The second link replaces the first one.
    let (s, v) = check(&c, &first_token).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "the replaced link does not check: {v}");
    assert_eq!(code_of(&v), "link_unusable", "{v}");
    let (s, v) = use_link(&c, &first_token, "replaced-pass").await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "the replaced link is not used: {v}");
    assert_eq!(code_of(&v), "link_unusable", "{v}");
    let (s, v) = check(&c, &second_token).await;
    assert_eq!(s, StatusCode::OK, "the new link still checks: {v}");

    // A token that was never made, and a malformed one, are unusable too.
    let unknown = uuid::Uuid::new_v4().simple().to_string() + &uuid::Uuid::new_v4().simple().to_string();
    let (s, v) = check(&c, &unknown).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "an unknown token: {v}");
    assert_eq!(code_of(&v), "link_unusable", "{v}");
    let (s, v) = check(&c, "not-a-token").await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "a malformed token: {v}");
    assert_eq!(code_of(&v), "link_unusable", "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn five_uses_at_once_set_one_password() {
    if !enabled() {
        return;
    }
    let c = client();
    let _portal = portal_guard().await;
    set_portal(&c, PORTAL).await;
    let tag = tag();
    let (user_id, _email) = create_user(&c, &tag, None, "viewer").await;
    let (_link, token) = fresh_link(&c, &user_id).await;

    let mut tasks = Vec::new();
    for i in 0..5 {
        let (c, token, pw) = (c.clone(), token.clone(), format!("race-{i}-{tag}"));
        tasks.push(tokio::spawn(async move { use_link(&c, &token, &pw).await }));
    }
    let mut ok = 0;
    let mut unusable = 0;
    for t in tasks {
        let (s, v) = t.await.expect("task");
        match s {
            StatusCode::OK => ok += 1,
            StatusCode::BAD_REQUEST if code_of(&v) == "link_unusable" => unusable += 1,
            other => panic!("unexpected answer {other}: {v}"),
        }
    }
    assert_eq!(ok, 1, "exactly one use sets the password");
    assert_eq!(unusable, 4, "the other four are link_unusable");
}

#[tokio::test]
#[ignore]
async fn a_disabled_user_gets_no_link_and_an_old_link_stops() {
    if !enabled() {
        return;
    }
    let c = client();
    let _portal = portal_guard().await;
    set_portal(&c, PORTAL).await;
    let (user_id, _email) = create_user(&c, &tag(), Some("first-pass-0"), "viewer").await;
    let (_link, token) = fresh_link(&c, &user_id).await;

    let (s, v) = send(&c, Method::PUT, &format!("/users/{user_id}"), Some(&admin_token()), Some(json!({ "active": false }))).await;
    assert_eq!(s, StatusCode::OK, "disable the user: {v}");

    let (s, v) = make_link(&c, &user_id).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "no new link for a disabled user: {v}");
    let message = v["error"]["message"].as_str().unwrap_or("");
    assert!(message.contains("disabled"), "the message says the account is disabled: {message}");

    let (s, v) = check(&c, &token).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "the old link does not check: {v}");
    assert_eq!(code_of(&v), "link_unusable", "{v}");
}

#[tokio::test]
#[ignore]
async fn an_editor_cannot_make_a_link() {
    if !enabled() {
        return;
    }
    let c = client();
    let _portal = portal_guard().await;
    set_portal(&c, PORTAL).await;
    let tag = tag();
    let editor_pw = format!("editor-{tag}");
    let (_editor_id, editor_email) = create_user(&c, &format!("ed-{tag}"), Some(&editor_pw), "editor").await;
    let (s, v) = sign_in(&c, &editor_email, &editor_pw).await;
    assert_eq!(s, StatusCode::OK, "the editor signs in: {v}");
    let editor_token = v["token"].as_str().expect("token").to_string();
    let (target_id, _email) = create_user(&c, &tag, None, "viewer").await;

    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/users/{target_id}/password-link"),
        Some(&editor_token),
        Some(json!({ "send": false })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "an editor cannot make a link: {v}");
    assert_eq!(code_of(&v), "forbidden", "{v}");
}

#[tokio::test]
#[ignore]
async fn the_link_token_is_not_in_the_audit_trail() {
    if !enabled() {
        return;
    }
    let c = client();
    let _portal = portal_guard().await;
    set_portal(&c, PORTAL).await;
    let (user_id, _email) = create_user(&c, &tag(), Some("first-pass-0"), "viewer").await;
    let (_link, token) = fresh_link(&c, &user_id).await;

    let (s, v) = send(&c, Method::GET, "/audit?limit=200", Some(&admin_token()), None).await;
    assert_eq!(s, StatusCode::OK, "read the audit trail: {v}");
    let text = v.to_string();
    assert!(text.contains(&user_id), "the trail shows this user's link (the link was made)");
    assert!(text.contains("user.password_link_made"), "the trail shows the link being made");
    assert!(!text.contains(&token), "the link token is not in the audit trail");
    assert!(!text.contains("pw="), "no link text is in the audit trail");
}

#[tokio::test]
#[ignore]
async fn an_expired_link_is_unusable() {
    if !enabled() {
        return;
    }
    let Ok(url) = std::env::var("PDM_E2E_DATABASE_URL") else {
        eprintln!("PDM_E2E_DATABASE_URL not set; the expired-link check is skipped");
        return;
    };
    let c = client();
    let _portal = portal_guard().await;
    set_portal(&c, PORTAL).await;
    let (user_id, _email) = create_user(&c, &tag(), None, "viewer").await;
    let (_link, token) = fresh_link(&c, &user_id).await;

    // Only the hash of a token is stored, so the row is found by the hash.
    let hash = hex::encode(Sha256::digest(token.as_bytes()));
    let pool = sqlx::PgPool::connect(&url).await.expect("PDM_E2E_DATABASE_URL");
    let done = sqlx::query("UPDATE password_links SET expires_at = now() - interval '1 minute' WHERE token_hash = $1")
        .bind(&hash)
        .execute(&pool)
        .await
        .expect("expire the link");
    assert_eq!(done.rows_affected(), 1, "one link expired");

    let (s, v) = check(&c, &token).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "an expired link does not check: {v}");
    assert_eq!(code_of(&v), "link_unusable", "{v}");
    let (s, v) = use_link(&c, &token, "expired-pass").await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "an expired link is not used: {v}");
    assert_eq!(code_of(&v), "link_unusable", "{v}");
}
