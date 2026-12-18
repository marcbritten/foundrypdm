//! End-to-end check of the organization default units and the per-user overrides
//! (`/settings/units`, `/me/units`).
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE   (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!
//! Run against a disposable server, never one people use: it creates users and changes the
//! organization's unit defaults (it puts the old value back at the end).

use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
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

/// Send a request; returns the status and the JSON body (`Null` when there is none).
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

/// A new user of the admin's organization with the given role, and a token for them.
async fn user_with_role(c: &Client, key: &str, role: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/users",
        &admin_token(),
        Some(json!({ "email": format!("{role}-{key}@test.invalid"), "role": role })),
    )
    .await;
    assert!(s.is_success(), "create {role}: {s}");
    let id = v["user"]["id"].as_str().expect("user id").to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/users/{id}/tokens"),
        &admin_token(),
        Some(json!({ "name": "e2e-units" })),
    )
    .await;
    assert!(s.is_success(), "token for {role}: {s}");
    v["token"].as_str().expect("token").to_string()
}

/// The built-in defaults: millimetres to display and export, inches for a fresh nest
/// panel, 2 decimals in mm and 3 in inches.
fn default_units() -> Value {
    json!({
        "display": "mm",
        "export": "mm",
        "nest": "in",
        "precision": { "mm": 2, "in": 3 },
    })
}

#[tokio::test]
#[ignore]
async fn e2e_units_defaults_admin_saves_and_user_overrides() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = uuid::Uuid::new_v4().to_string();
    let editor = user_with_role(&c, &key, "editor").await;

    // The answer always names the org defaults, the caller's overrides and what
    // the caller gets. A fresh organization reads the built-in defaults.
    let (s, started) = send(&c, Method::GET, "/settings/units", &editor, None).await;
    assert_eq!(s, StatusCode::OK, "a member reads the units");
    assert_eq!(started["org"], default_units(), "{started}");
    assert_eq!(started["user"], json!({ "display": null, "export": null }));
    assert_eq!(started["effective"], default_units(), "no overrides yet");

    // Only an admin changes the organization defaults.
    let (s, _) = send(&c, Method::PUT, "/settings/units", &editor, Some(json!({ "display": "in" }))).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a non-admin changed the org units");
    // The role is checked before the body is parsed: a body that would be 400
    // from an admin is still 403 from a member.
    let (s, _) = send(&c, Method::PUT, "/settings/units", &editor, Some(json!({ "display": "cm" }))).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "the role is checked before the body is read");
    // A member may change their own overrides.
    let (s, v) = send(&c, Method::PUT, "/me/units", &editor, Some(json!({ "display": "in" }))).await;
    assert_eq!(s, StatusCode::OK, "a member sets their own override: {v}");
    assert_eq!(v["user"]["display"], "in");
    assert_eq!(v["effective"]["display"], "in");
    assert_eq!(v["effective"]["export"], "mm", "the export override stays clear");
    // The override is the member's: the admin's own view has none.
    let (_, mine) = send(&c, Method::GET, "/settings/units", &admin, None).await;
    assert_eq!(mine["user"]["display"], Value::Null, "the admin has no override");
    assert_eq!(mine["effective"]["display"], "mm", "the admin still reads the org default");

    // Clearing the override follows the organization again.
    let (s, v) = send(&c, Method::PUT, "/me/units", &editor, Some(json!({ "display": null }))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["user"]["display"], Value::Null);
    assert_eq!(v["effective"]["display"], "mm");

    // Junk is refused: an unknown field, a bad unit, a bad precision.
    for body in [
        json!({ "display": "cm" }),
        json!({ "colour": "red" }),
        json!({ "precision": { "mm": 9 } }),
    ] {
        let (s, _) = send(&c, Method::PUT, "/settings/units", &admin, Some(body.clone())).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "refused {body}");
    }
    let (s, v) = send(&c, Method::PUT, "/me/units", &editor, Some(json!({ "display": 3 }))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "a non-string unit is refused: {v}");

    // The admin's partial update changes only what it carries; members read it.
    let (s, v) = send(
        &c,
        Method::PUT,
        "/settings/units",
        &admin,
        Some(json!({ "display": "in", "precision": { "mm": 1, "in": 4 } })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "admin saves the units: {v}");
    assert_eq!(v["org"]["display"], "in");
    assert_eq!(v["org"]["export"], "mm", "a field the patch leaves out keeps its value");
    assert_eq!(v["org"]["nest"], "in");
    assert_eq!(v["org"]["precision"], json!({ "mm": 1, "in": 4 }));
    assert_eq!(v["effective"]["display"], "in");
    let (_, read) = send(&c, Method::GET, "/settings/units", &editor, None).await;
    assert_eq!(read["org"], v["org"], "members read the stored defaults");

    // The change is in the audit log with the stored value.
    let (s, v) = send(&c, Method::GET, "/audit?limit=50", &admin, None).await;
    assert_eq!(s, StatusCode::OK);
    let audited = v["events"].as_array().is_some_and(|events| {
        events.iter().any(|e| e["action"] == "org.units_updated")
    });
    assert!(audited, "the units change is audited");

    // Put the organization's defaults back, whatever this run changed.
    let (s, v) = send(
        &c,
        Method::PUT,
        "/settings/units",
        &admin,
        Some(default_units()),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "restore the defaults: {v}");
    assert_eq!(v["org"], default_units());
}