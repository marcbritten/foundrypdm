//! End-to-end check of the settings key states on the org mail settings.
//!
//! A server reads its settings key only at start, so one test run cannot change the key. A runner
//! starts the server in one key state, runs this test for that state, and then starts the server
//! with the next key. The organization and the database stay the same across the runs.
//!
//! The states, in the runner's order:
//!   plain   no key file, and PDM_SETTINGS_KEY_REQUIRED off. A plain password is saved.
//!   sealed  a valid key file. The saved password is sealed, and it opens.
//!   other   a different valid key file. The saved password does not open. Sends and new users are
//!           refused. A new password is saved and sealed with this key.
//!   broken  PDM_SETTINGS_KEY_FILE names a file that does not exist. A new password is refused.
//!
//! Runner steps, in order, for one run:
//!   1. Start the server with PDM_SETTINGS_KEY_FILE unset and PDM_SETTINGS_KEY_REQUIRED off.
//!      Run this test with PDM_E2E_SETTINGS_KEY_STATE=plain.
//!   2. Stop the server. Write a valid key file (64 hex characters, mode 0600) as key A.
//!      Start the server with PDM_SETTINGS_KEY_FILE set to key A.
//!      Run this test with PDM_E2E_SETTINGS_KEY_STATE=sealed.
//!   3. Stop the server. Write a different valid key file as key B.
//!      Start the server with PDM_SETTINGS_KEY_FILE set to key B.
//!      Run this test with PDM_E2E_SETTINGS_KEY_STATE=other.
//!   4. Stop the server. Start it with PDM_SETTINGS_KEY_FILE set to a path that does not exist.
//!      Run this test with PDM_E2E_SETTINGS_KEY_STATE=broken.
//!
//! Requires a live server:
//!   PDM_E2E=1
//!   PDM_E2E_BASE                 (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!   PDM_E2E_SETTINGS_KEY_STATE   plain, sealed, other or broken. Unset means skip.
//!   PDM_E2E_SETTINGS_SECRET      a random password that the runner picks once for every state
//!   PDM_E2E_DATABASE_URL         (optional) the server's database. The sealed state reads the
//!                                stored row with it. Without it, that part is skipped.
//!
//!   cargo test -p pdm-server --test e2e_settings_key_states -- --ignored
//!
//! Run it on a disposable server. The test sends no mail. Each save uses the host
//! mail.test.invalid, which does not resolve.

use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use sqlx::Row;
use std::time::Duration;

fn base() -> String {
    std::env::var("PDM_E2E_BASE").unwrap_or_else(|_| "http://127.0.0.1:8080".into())
}

fn admin_token() -> String {
    std::env::var("PDM_E2E_ADMIN_TOKEN").expect("PDM_E2E_ADMIN_TOKEN must be set")
}

fn settings_secret() -> String {
    std::env::var("PDM_E2E_SETTINGS_SECRET").expect("PDM_E2E_SETTINGS_SECRET must be set")
}

fn client() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client")
}

/// Send a request as the admin. Returns the status and the JSON body (`Null` if none).
async fn send(c: &Client, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = c
        .request(method, format!("{}{path}", base()))
        .bearer_auth(admin_token());
    if let Some(b) = body {
        req = req.json(&b);
    }
    let r = req.send().await.expect("request");
    let status = r.status();
    let body = r.json().await.unwrap_or(Value::Null);
    (status, body)
}

/// The error reason of a refused request (`error.reason`), or "" when it has none.
fn reason(body: &Value) -> &str {
    body["error"]["reason"].as_str().unwrap_or("")
}

/// The SMTP save body. The host does not resolve, and the body types one password when `password`
/// is given. A save with no password keeps the stored password.
fn save_body(password: Option<&str>) -> Value {
    let mut b = json!({
        "mode": "smtp",
        "host": "mail.test.invalid",
        "port": 587,
        "username": "e2e-settings-states",
        "from": "e2e@test.invalid",
        "tls": "starttls",
        "login_url": "https://pdm.test.invalid",
    });
    if let Some(p) = password {
        b["password"] = json!(p);
    }
    b
}

/// `GET /settings/mail`. Asserts status 200 and returns the JSON.
async fn get_mail(c: &Client) -> Value {
    let (s, body) = send(c, Method::GET, "/settings/mail", None).await;
    assert_eq!(s, StatusCode::OK, "GET /settings/mail: {s} {body}");
    body
}

/// `PUT /settings/mail` with the given password, or none. Returns the status and the JSON.
async fn save_mail(c: &Client, password: Option<&str>) -> (StatusCode, Value) {
    send(c, Method::PUT, "/settings/mail", Some(save_body(password))).await
}

#[tokio::test]
#[ignore]
async fn e2e_settings_key_states() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let Ok(state) = std::env::var("PDM_E2E_SETTINGS_KEY_STATE") else {
        eprintln!("PDM_E2E_SETTINGS_KEY_STATE not set; skipping");
        return;
    };
    assert!(
        matches!(state.as_str(), "plain" | "sealed" | "other" | "broken"),
        "PDM_E2E_SETTINGS_KEY_STATE must be plain, sealed, other or broken"
    );
    let c = client();
    match state.as_str() {
        "plain" => state_plain(&c).await,
        "sealed" => state_sealed(&c).await,
        "other" => state_other(&c).await,
        "broken" => state_broken(&c).await,
        _ => {}
    }
}

/// No key file. The server stores the new password in plain text.
async fn state_plain(c: &Client) {
    let secret = settings_secret();
    let (s, reply) = save_mail(c, Some(&secret)).await;
    assert!(s.is_success(), "save with no key: {s} {reply}");

    let got = get_mail(c).await;
    assert_eq!(got["secrets_key"], "not_set", "{got}");
    assert_eq!(got["password_state"], "plain", "{got}");
    assert_eq!(got["password_set"], true, "{got}");
    assert!(!got.to_string().contains(&secret), "the GET holds the password");
    eprintln!("plain: the password is saved in plain text, and no mail is sent");
}

/// A valid key file. The plain password from the first state is sealed at start.
async fn state_sealed(c: &Client) {
    let secret = settings_secret();
    let got = get_mail(c).await;
    assert_eq!(got["secrets_key"], "ready", "{got}");
    assert_eq!(got["password_state"], "sealed", "{got}");
    assert!(!got.to_string().contains(&secret), "the GET holds the password");

    let Ok(url) = std::env::var("PDM_E2E_DATABASE_URL") else {
        eprintln!("PDM_E2E_DATABASE_URL not set: the stored form check is skipped");
        return;
    };
    let me = send(c, Method::GET, "/me", None).await.1;
    let org_id = uuid::Uuid::parse_str(me["org_id"].as_str().expect("org_id in /me")).expect("org_id is a UUID");
    let pool = sqlx::PgPool::connect(&url).await.expect("PDM_E2E_DATABASE_URL");
    let row = sqlx::query(
        "SELECT settings->'mail'->>'password_sealed' AS sealed, \
                settings->'mail'->>'password' AS plain, \
                o::text AS whole_row \
         FROM organizations o WHERE o.id = $1",
    )
    .bind(org_id)
    .fetch_one(&pool)
    .await
    .expect("read the organization row");
    let sealed: Option<String> = row.try_get("sealed").expect("sealed column");
    let sealed = sealed.unwrap_or_default();
    assert!(sealed.starts_with("sealed:v1:"), "the stored password is not sealed: {sealed}");
    let plain: Option<String> = row.try_get("plain").expect("plain column");
    assert!(plain.unwrap_or_default().is_empty(), "a plain password is still stored");
    let whole: String = row.try_get("whole_row").expect("row text");
    assert!(!whole.contains(&secret), "the password text is in the settings row");
}

/// A key file that does not open the stored password.
async fn state_other(c: &Client) {
    let secret = settings_secret();
    let got = get_mail(c).await;
    assert_eq!(got["secrets_key"], "ready", "{got}");
    assert_eq!(got["password_state"], "unreadable", "{got}");

    // A test send opens the password first, so it is refused before any network call.
    let (s, reply) = send(c, Method::POST, "/settings/mail/test", None).await;
    assert_eq!(s, StatusCode::CONFLICT, "test send: {s} {reply}");
    assert_eq!(reason(&reply), "settings_secret_unreadable", "{reply}");

    // An invite opens the password before the account exists. No user is made.
    let invited = format!("e2e-key-invite-{}@test.invalid", uuid::Uuid::new_v4());
    let (s, reply) = send(
        c,
        Method::POST,
        "/users/invite",
        Some(json!({ "email": invited, "display_name": "E2E invite", "role": "editor" })),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "invite: {s} {reply}");
    assert_eq!(reason(&reply), "settings_secret_unreadable", "{reply}");
    let (s, users) = send(c, Method::GET, "/users", None).await;
    assert!(s.is_success(), "GET /users: {s} {users}");
    let listed = users["users"].as_array().expect("users array");
    assert!(
        !listed.iter().any(|u| u["email"] == invited.as_str()),
        "the refused invite made a user"
    );

    // A password link for an existing user opens the password before the link row exists.
    let member = format!("e2e-key-member-{}@test.invalid", uuid::Uuid::new_v4());
    let (s, made) = send(
        c,
        Method::POST,
        "/users",
        Some(json!({ "email": member, "display_name": "E2E member", "role": "editor" })),
    )
    .await;
    assert!(s.is_success(), "create member: {s} {made}");
    let user_id = made["user"]["id"].as_str().expect("user id").to_string();
    let (s, reply) = send(
        c,
        Method::POST,
        &format!("/users/{user_id}/password-link"),
        Some(json!({ "send": true })),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "password link: {s} {reply}");
    assert_eq!(reason(&reply), "settings_secret_unreadable", "{reply}");

    // A new password works with this key. The GET then shows it sealed.
    let (s, reply) = save_mail(c, Some(&secret)).await;
    assert!(s.is_success(), "save with the other key: {s} {reply}");
    let got = get_mail(c).await;
    assert_eq!(got["secrets_key"], "ready", "{got}");
    assert_eq!(got["password_state"], "sealed", "{got}");
}

/// The key file is named but missing. The key is broken.
async fn state_broken(c: &Client) {
    let got = get_mail(c).await;
    assert_eq!(got["secrets_key"], "broken", "{got}");
    assert_eq!(got["password_state"], "unreadable", "{got}");

    // A new password is refused, because the operator meant to seal it.
    let fresh = format!("e2e-broken-{}", uuid::Uuid::new_v4());
    let (s, reply) = save_mail(c, Some(&fresh)).await;
    assert_eq!(s, StatusCode::CONFLICT, "save with a broken key: {s} {reply}");
    assert_eq!(reason(&reply), "settings_key_broken", "{reply}");

    // A save with no new password keeps the stored sealed value. The code accepts it.
    let (s, reply) = save_mail(c, None).await;
    assert!(s.is_success(), "save with no new password: {s} {reply}");
    let got = get_mail(c).await;
    assert_eq!(got["secrets_key"], "broken", "{got}");
    assert_eq!(got["password_state"], "unreadable", "the kept value is not shown: {got}");
}
