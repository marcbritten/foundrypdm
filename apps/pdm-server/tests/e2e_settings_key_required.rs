//! End-to-end check of `PDM_SETTINGS_KEY_REQUIRED` on the org mail settings.
//!
//! With the setting on and no settings key, a save that types a new mail password is refused
//! with HTTP 409 and `error.reason` `settings_key_not_set`. A save that types no new password
//! still works. With the setting off, the save with a new password works.
//!
//! The test server has no settings key. Set this to match the server:
//!   PDM_E2E_EXPECT_KEY_REQUIRED=1   the server has PDM_SETTINGS_KEY_REQUIRED on (unset = off)
//!
//! Requires a live server:
//!   PDM_E2E=1
//!   PDM_E2E_BASE              (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!
//!   cargo test -p pdm-server --test e2e_settings_key_required -- --ignored
//!
//! The saved password cannot be read back, so the test cannot put the old password back. The
//! test restores the other mail fields. Run it on a disposable server.

use reqwest::{Client, Method, StatusCode};
use serde_json::{Map, Value, json};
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

/// Send a request as the admin; returns the status and the JSON body (`Null` if none).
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

/// The SMTP save body for the test: the given host and one new password (or none).
fn smtp_body(password: Option<&str>) -> Value {
    let mut b = json!({
        "mode": "smtp",
        "host": "smtp.e2e.invalid",
        "port": 587,
        "username": "e2e-key-required",
        "from": "e2e@test.invalid",
        "tls": "starttls",
    });
    if let Some(p) = password {
        b["password"] = json!(p);
    }
    b
}

#[tokio::test]
#[ignore]
async fn e2e_settings_key_required_refuses_a_new_secret_without_a_key() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let key_required = std::env::var("PDM_E2E_EXPECT_KEY_REQUIRED").ok().as_deref() == Some("1");
    let c = client();

    // The mail settings before the test, for the restore at the end.
    let (s, before) = send(&c, Method::GET, "/settings/mail", None).await;
    assert!(s.is_success(), "GET /settings/mail: {s} {before}");

    let new_password = format!("e2e-mail-{}", uuid::Uuid::new_v4());
    let (s, reply) = send(&c, Method::PUT, "/settings/mail", Some(smtp_body(Some(&new_password)))).await;
    if key_required {
        // A new password needs a settings key, so the save is refused.
        assert_eq!(s, StatusCode::CONFLICT, "new password refused with no key: {s} {reply}");
        assert_eq!(
            reply["error"]["reason"].as_str(),
            Some("settings_key_not_set"),
            "reason: {reply}"
        );

        // A save that types no new password keeps the stored values and works.
        let (s, reply) = send(&c, Method::PUT, "/settings/mail", Some(smtp_body(None))).await;
        assert!(s.is_success(), "save with no new password: {s} {reply}");
    } else {
        assert!(s.is_success(), "new password saved with the setting off: {s} {reply}");
    }

    // Put back the mail fields the test changed. The password cannot be restored, so it is
    // left out. A saved password stays until an admin changes it.
    let mut restore = Map::new();
    for key in [
        "mode", "host", "port", "username", "from", "tls", "login_url", "jmap_session_url",
        "jmap_auth", "oauth_issuer", "oauth_client_id", "oauth_scopes",
    ] {
        if let Some(v) = before.get(key).filter(|v| !v.is_null()) {
            restore.insert(key.into(), v.clone());
        }
    }
    let (s, reply) = send(&c, Method::PUT, "/settings/mail", Some(Value::Object(restore))).await;
    assert!(s.is_success(), "restore mail fields: {s} {reply}");
}
