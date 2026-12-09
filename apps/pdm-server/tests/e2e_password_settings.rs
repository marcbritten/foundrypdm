//! End-to-end checks of the password settings: `PDM_PASSWORD_MIN_LENGTH`,
//! `PDM_PASSWORD_REFUSE_COMMON` and `PDM_PASSWORD_ENDS_SESSIONS`.
//!
//! The test reads the minimum length from `GET /me`. It reads the other two settings from the
//! environment of the test run, so set the same values as the server:
//!   PDM_E2E_EXPECT_REFUSE_COMMON=1   the server refuses common passwords
//!   PDM_E2E_EXPECT_ENDS_SESSIONS=1   the server ends other web sessions on a password change
//! Unset means off.
//!
//! Requires a live server:
//!   PDM_E2E=1
//!   PDM_E2E_BASE              (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!
//!   cargo test -p pdm-server --test e2e_password_settings -- --ignored

use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;

fn base() -> String {
    std::env::var("PDM_E2E_BASE").unwrap_or_else(|_| "http://127.0.0.1:8080".into())
}

fn admin_token() -> String {
    std::env::var("PDM_E2E_ADMIN_TOKEN").expect("PDM_E2E_ADMIN_TOKEN must be set")
}

fn env_flag(name: &str) -> bool {
    std::env::var(name).ok().as_deref() == Some("1")
}

fn client() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client")
}

/// Send a request with a bearer token; returns the status and the JSON body (`Null` if none).
async fn send(
    c: &Client,
    method: Method,
    path: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = c
        .request(method, format!("{}{path}", base()))
        .bearer_auth(token);
    if let Some(b) = body {
        req = req.json(&b);
    }
    let r = req.send().await.expect("request");
    let status = r.status();
    let body = r.json().await.unwrap_or(Value::Null);
    (status, body)
}

/// `n` random letters and digits (hex characters from v4 UUIDs).
fn random_chars(n: usize) -> String {
    let mut s = String::new();
    while s.len() < n {
        s.push_str(&uuid::Uuid::new_v4().simple().to_string());
    }
    s[..n].to_string()
}

/// Read the server's least password length from `GET /me`.
async fn min_length(c: &Client) -> usize {
    let (s, v) = send(c, Method::GET, "/me", &admin_token(), None).await;
    assert!(s.is_success(), "GET /me: {s}");
    let min = v["password_min_length"]
        .as_u64()
        .expect("GET /me has password_min_length") as usize;
    assert!(min >= 4, "password_min_length is at least 4: {min}");
    min
}

/// A new viewer of the admin's organization, with no password yet. Returns (user id, email).
async fn new_user(c: &Client, tag: &str) -> (String, String) {
    let email = format!("pw-{tag}-{}@test.invalid", uuid::Uuid::new_v4());
    let (s, v) = send(
        c,
        Method::POST,
        "/users",
        &admin_token(),
        Some(json!({ "email": email, "role": "viewer" })),
    )
    .await;
    assert!(s.is_success(), "create user: {s} {v}");
    let id = v["user"]["id"].as_str().expect("user id").to_string();
    (id, email)
}

/// Set a user's password as the admin. Returns the status.
async fn admin_set_password(c: &Client, user_id: &str, password: &str) -> StatusCode {
    let (s, _) = send(
        c,
        Method::POST,
        &format!("/users/{user_id}/password"),
        &admin_token(),
        Some(json!({ "password": password })),
    )
    .await;
    s
}

/// Sign in with a password. Returns the web session token.
async fn login(c: &Client, email: &str, password: &str) -> (String, Value) {
    let r = c
        .post(format!("{}/auth/login", base()))
        .json(&json!({ "username": email, "password": password }))
        .send()
        .await
        .expect("POST /auth/login");
    let status = r.status();
    let v: Value = r.json().await.unwrap_or(Value::Null);
    assert!(status.is_success(), "login {email}: {status} {v}");
    (v["token"].as_str().expect("token").to_string(), v)
}

#[tokio::test]
#[ignore]
async fn e2e_password_settings_rules_and_sessions() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let refuse_common = env_flag("PDM_E2E_EXPECT_REFUSE_COMMON");
    let ends_sessions = env_flag("PDM_E2E_EXPECT_ENDS_SESSIONS");
    let min = min_length(&c).await;

    // A new user, with a password of the minimum length to start from.
    let (user_id, email) = new_user(&c, "rules").await;
    let start = random_chars(min.max(12));
    assert!(
        admin_set_password(&c, &user_id, &start).await.is_success(),
        "start password of {} characters",
        start.len()
    );

    // 2. The least length: one short is refused, the least is accepted.
    let short = random_chars(min - 1);
    assert_eq!(
        admin_set_password(&c, &user_id, &short).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{} characters (min {min}) is refused",
        min - 1
    );
    let exact = random_chars(min);
    assert!(
        admin_set_password(&c, &user_id, &exact).await.is_success(),
        "{min} characters is accepted"
    );

    // 3. Four multi-byte characters: 4 characters, so refused only when the least is above 4.
    let umlauts = "ÄÖÜä";
    let got = admin_set_password(&c, &user_id, umlauts).await;
    if min > 4 {
        assert_eq!(got, StatusCode::UNPROCESSABLE_ENTITY, "ÄÖÜä refused at min {min}");
    } else {
        assert!(got.is_success(), "ÄÖÜä accepted at min 4: {got}");
    }

    // 4. Common passwords and the account's email: refused only with REFUSE_COMMON on.
    if min <= 11 {
        let got = admin_set_password(&c, &user_id, "password123").await;
        if refuse_common {
            assert_eq!(got, StatusCode::UNPROCESSABLE_ENTITY, "password123 refused");
        } else {
            assert!(got.is_success(), "password123 accepted: {got}");
        }
    } else {
        eprintln!("min {min} is above 11; password123 step skipped");
    }
    let name_part = email.split('@').next().expect("local part").to_string();
    for (label, candidate) in [("email", email.clone()), ("name part", name_part)] {
        if candidate.chars().count() < min {
            eprintln!("{label} is shorter than min {min}; step skipped");
            continue;
        }
        let got = admin_set_password(&c, &user_id, &candidate).await;
        if refuse_common {
            assert_eq!(got, StatusCode::UNPROCESSABLE_ENTITY, "{label} refused");
        } else {
            assert!(got.is_success(), "{label} accepted: {got}");
        }
    }

    // 5. Sessions. Set a known password, then sign in twice and keep an API token.
    let known = random_chars(min.max(12));
    assert!(
        admin_set_password(&c, &user_id, &known).await.is_success(),
        "known password set"
    );
    let (token_a, login_a) = login(&c, &email, &known).await;
    let (token_b, _) = login(&c, &email, &known).await;
    assert_eq!(
        login_a["password_min_length"].as_u64(),
        Some(min as u64),
        "login answer has password_min_length"
    );
    let (s, api) = send(
        &c,
        Method::POST,
        &format!("/users/{user_id}/tokens"),
        &admin_token(),
        Some(json!({ "name": "e2e-password-settings" })),
    )
    .await;
    assert!(s.is_success(), "API token for the user: {s} {api}");
    let api_token = api["token"].as_str().expect("api token").to_string();

    let new_password = random_chars(min.max(12));
    let (s, reply) = send(
        &c,
        Method::POST,
        "/me/password",
        &token_a,
        Some(json!({ "current": known, "new": new_password })),
    )
    .await;
    assert!(s.is_success(), "own password change with token A: {s} {reply}");

    let (s, _) = send(&c, Method::GET, "/me", &token_b, None).await;
    if ends_sessions {
        assert_eq!(s, StatusCode::UNAUTHORIZED, "token B ends with ENDS_SESSIONS on");
        let (s, me) = send(&c, Method::GET, "/me", &token_a, None).await;
        assert!(s.is_success(), "token A still works: {s}");
        assert!(me.is_object(), "GET /me with token A");
        let ended = reply["web_sessions_ended"].as_u64().unwrap_or(0);
        assert!(ended >= 1, "web_sessions_ended >= 1: {reply}");
    } else {
        assert!(s.is_success(), "token B still works with ENDS_SESSIONS off: {s}");
        assert!(
            reply.get("web_sessions_ended").is_none(),
            "no web_sessions_ended with the setting off: {reply}"
        );
    }

    // The API token works in both cases.
    let (s, _) = send(&c, Method::GET, "/me", &api_token, None).await;
    assert!(s.is_success(), "API token still works: {s}");
}
