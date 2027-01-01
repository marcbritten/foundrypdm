//! Mounting-hole values in the nest defaults: a complete table saves, an
//! explicit `null` clears it, and a save that omits the field keeps it.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE   (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!
//! Run against a disposable server, never one people use: it creates a user
//! in the admin's organization and restores the org's nest defaults at the
//! end. The mounting-hole values here are test values for the shape check,
//! not shop values.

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

async fn user_with_role(c: &Client, key: &str, role: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/users",
        &admin_token(),
        Some(json!({ "email": format!("nest-defaults-{role}-{key}@test.invalid"), "role": role })),
    )
    .await;
    assert!(s.is_success(), "create {role}: {s}");
    let id = v["user"]["id"].as_str().expect("user id").to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/users/{id}/tokens"),
        &admin_token(),
        Some(json!({ "name": "e2e-nest-defaults" })),
    )
    .await;
    assert!(s.is_success(), "token for {role}: {s}");
    v["token"].as_str().expect("token").to_string()
}

fn mount_hole_table() -> Value {
    json!({
        "holeDiameter": 5.0,
        "screwHeadDiameter": 10.0,
        "outsideToolDiameter": 10.0,
        "safetyMargin": 5.0,
        "edgeMargin": 15.0,
        "targetSpacing": 200.0,
        "minHoles": 1,
        "maxHoles": 10,
    })
}

#[tokio::test]
#[ignore]
async fn e2e_nest_defaults_mount_holes_set_clear_and_preserve() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let key = uuid::Uuid::new_v4().to_string();
    let admin = user_with_role(&c, &key, "admin").await;

    // A complete table saves and reads back.
    let (s, v) = send(
        &c,
        Method::PUT,
        "/settings/nest-defaults",
        &admin,
        Some(json!({ "mountHoles": mount_hole_table() })),
    )
    .await;
    assert!(s.is_success(), "set mountHoles: {s} {v}");
    assert_eq!(v["defaults"]["mountHoles"]["holeDiameter"], json!(5.0));
    let (s, v) = send(&c, Method::GET, "/settings/nest-defaults", &admin, None).await;
    assert!(s.is_success(), "read nest defaults: {s}");
    assert_eq!(v["defaults"]["mountHoles"]["holeDiameter"], json!(5.0));

    // An incomplete table is refused.
    let (s, _) = send(
        &c,
        Method::PUT,
        "/settings/nest-defaults",
        &admin,
        Some(json!({ "mountHoles": { "holeDiameter": 5.0 } })),
    )
    .await;
    assert!(s.is_client_error(), "incomplete table refused: {s}");

    // An explicit null clears the saved values.
    let (s, v) = send(
        &c,
        Method::PUT,
        "/settings/nest-defaults",
        &admin,
        Some(json!({ "mountHoles": null })),
    )
    .await;
    assert!(s.is_success(), "clear mountHoles: {s} {v}");
    assert!(v["defaults"]["mountHoles"].is_null(), "clear returns null: {v}");
    let (s, v) = send(&c, Method::GET, "/settings/nest-defaults", &admin, None).await;
    assert!(s.is_success(), "read after clear: {s}");
    assert!(v["defaults"]["mountHoles"].is_null(), "clear persists: {v}");

    // Set again, then a save that omits the field keeps the saved values.
    let (s, _) = send(
        &c,
        Method::PUT,
        "/settings/nest-defaults",
        &admin,
        Some(json!({ "mountHoles": mount_hole_table() })),
    )
    .await;
    assert!(s.is_success(), "set mountHoles again: {s}");
    let (s, v) = send(
        &c,
        Method::PUT,
        "/settings/nest-defaults",
        &admin,
        Some(json!({ "units": "mm" })),
    )
    .await;
    assert!(s.is_success(), "units-only save: {s} {v}");
    assert_eq!(
        v["defaults"]["mountHoles"]["holeDiameter"],
        json!(5.0),
        "omission preserves the saved table: {v}"
    );

    // Leave the org as found.
    let (s, _) = send(
        &c,
        Method::PUT,
        "/settings/nest-defaults",
        &admin,
        Some(json!({ "mountHoles": null })),
    )
    .await;
    assert!(s.is_success(), "final clear: {s}");
}

#[tokio::test]
#[ignore]
async fn e2e_cam_runner_reports_reach_the_pool_list() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let key = uuid::Uuid::new_v4().to_string();
    let editor = user_with_role(&c, &key, "editor").await;
    let pool = format!("cam-{}", &key[..8]);
    let report = |tools: Value| json!({ "pool": pool, "runner_id": "runner-1", "tools": tools });

    let good = report(json!([{ "name": "1/4 Compression", "diameter": 6.35 }]));
    let (s, v) = send(&c, Method::POST, "/runners/report", &editor, Some(good)).await;
    assert!(s.is_success(), "report: {s} {v}");
    let bad = report(json!([{ "name": "No size" }]));
    let (s, _) = send(&c, Method::POST, "/runners/report", &editor, Some(bad)).await;
    assert!(s.is_client_error(), "a tool with no diameter is refused: {s}");

    let (s, v) = send(&c, Method::GET, "/runners", &editor, None).await;
    assert!(s.is_success(), "list: {s}");
    let row = v["runners"]
        .as_array()
        .expect("runners")
        .iter()
        .find(|r| r["pool"] == json!(pool))
        .expect("the reported pool");
    assert_eq!(row["online"], json!(true));
    assert_eq!(row["tools"], json!([{ "name": "1/4 Compression", "diameter": 6.35 }]));
}
