//! End-to-end check of release snapshots: a release keeps the part number, description and
//! properties it released, and an approved release keeps the values the approver saw.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE   (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!   PDM_E2E_DATABASE_URL  (optional) the server's database, for the outbox step
//!
//! Run against a disposable server, never one people use: it turns the organization's release
//! approval on and off and creates users, a project, items and revisions.

mod common;

use common::{
    admin_token, client, enabled, error_message, item_with_version, send, user_with_role,
};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};

async fn project(c: &Client, token: &str, key: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/projects",
        token,
        Some(json!({ "name": format!("snapshot-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s} {v}");
    v["project"]["id"].as_str().expect("project id").to_string()
}

async fn set_property(
    c: &Client,
    token: &str,
    item: &str,
    key: &str,
    value_type: &str,
    value: Value,
) {
    let (s, v) = send(
        c,
        Method::PUT,
        &format!("/items/{item}/properties/{key}"),
        token,
        Some(json!({ "value": value, "value_type": value_type })),
    )
    .await;
    assert!(s.is_success(), "set {key}: {s} {v}");
}

async fn gate(c: &Client, on: bool) {
    let (s, _) = send(
        c,
        Method::PUT,
        "/settings/release-approval",
        &admin_token(),
        Some(json!({ "require_approval_on_release": on })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "set release approval to {on}");
}

async fn revisions(c: &Client, token: &str, item: &str) -> Vec<Value> {
    let (_, v) = send(
        c,
        Method::GET,
        &format!("/items/{item}/revisions"),
        token,
        None,
    )
    .await;
    v["revisions"].as_array().cloned().unwrap_or_default()
}

/// The pending approval requests, as the admin lists them.
async fn pending(c: &Client) -> Vec<Value> {
    let (_, v) = send(
        c,
        Method::GET,
        "/approvals?status=pending&limit=100",
        &admin_token(),
        None,
    )
    .await;
    v["approvals"].as_array().cloned().unwrap_or_default()
}

/// The `item.released` outbox payloads of one item, read from the server's database.
async fn released_outbox(url: &str, item: &str) -> Result<Vec<Value>, String> {
    let pool = sqlx::PgPool::connect(url)
        .await
        .map_err(|e| format!("PDM_E2E_DATABASE_URL: {e}"))?;
    let rows: Vec<(Value,)> = sqlx::query_as(
        "SELECT payload FROM integration_outbox
          WHERE kind = 'item.released' AND payload->>'item_id' = $1",
    )
    .bind(item)
    .fetch_all(&pool)
    .await
    .map_err(|e| format!("read the outbox: {e}"))?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

fn want(ok: bool, what: String) -> Result<(), String> {
    if ok { Ok(()) } else { Err(what) }
}

#[tokio::test]
#[ignore]
async fn e2e_direct_release_keeps_the_values() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = uuid::Uuid::new_v4().to_string();
    gate(&c, false).await;
    let proj = project(&c, &admin, &key).await;
    let (item, _) = item_with_version(&c, &admin, &proj, "Snapshot panel").await;
    let (_, ed) = user_with_role(&c, &key, "editor").await;
    set_property(&c, &ed, &item, "material", "text", json!("oak")).await;
    set_property(&c, &ed, &item, "thickness", "number", json!(18)).await;

    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/release"),
        &ed,
        Some(json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "release: {s} {v}");
    let (_, detail) = send(&c, Method::GET, &format!("/items/{item}"), &ed, None).await;
    let part_number = detail["item"]["part_number"].clone();
    let snap = v["revision"]["snapshot"].clone();
    assert_eq!(snap["part_number"], part_number, "{snap}");
    assert_eq!(snap["description"], json!("Snapshot panel"), "{snap}");
    assert_eq!(
        snap["properties"],
        json!([
            { "key": "material", "value_type": "text", "value": "oak" },
            { "key": "thickness", "value_type": "number", "value": 18 },
        ]),
        "{snap}"
    );

    set_property(&c, &ed, &item, "material", "text", json!("ash")).await;
    let kept = revisions(&c, &ed, &item).await;
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(
        kept[0]["snapshot"], snap,
        "the release keeps the values it released"
    );

    let revision_id = v["revision"]["id"].clone();
    if let Ok(url) = std::env::var("PDM_E2E_DATABASE_URL") {
        let rows = released_outbox(&url, &item).await.expect("read the outbox");
        assert!(
            rows.iter().any(|p| p["revision_id"] == revision_id),
            "one outbox row names the revision: {rows:?}"
        );
    } else {
        eprintln!("PDM_E2E_DATABASE_URL not set: the outbox step is skipped");
    }
}

/// The approval steps. Returns the first failed check as an error, so the caller can turn
/// release approval off before it reports.
async fn approval_flow(c: Client, key: String) -> Result<(), String> {
    let admin = admin_token();
    let proj = project(&c, &admin, &key).await;
    let (item, _) = item_with_version(&c, &admin, &proj, "Snapshot panel").await;
    let (_, ed) = user_with_role(&c, &key, "editor").await;
    set_property(&c, &ed, &item, "material", "text", json!("oak")).await;

    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/release"),
        &ed,
        Some(json!({})),
    )
    .await;
    want(
        s == StatusCode::OK && v["status"] == json!("pending_approval"),
        format!("gated release: {s} {v}"),
    )?;
    let request = v["approval_request"]["id"]
        .as_str()
        .ok_or("no approval request id")?
        .to_string();

    let row = pending(&c)
        .await
        .into_iter()
        .find(|a| a["id"] == json!(request));
    let row = row.ok_or("the request is not pending")?;
    let stored = row["release_snapshot"]["properties"].clone();
    want(
        stored.get(0).map(|p| p["value"].clone()) == Some(json!("oak")),
        format!("the request keeps the values the approver sees: {row}"),
    )?;

    set_property(&c, &ed, &item, "material", "text", json!("ash")).await;
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/approvals/{request}/decide"),
        &admin,
        Some(json!({ "decision": "approve" })),
    )
    .await;
    want(
        s == StatusCode::CONFLICT,
        format!("approve after a change: {s} {v}"),
    )?;
    want(
        v["error"]["reason"] == json!("release_values_changed"),
        format!("reason: {v}"),
    )?;
    want(
        error_message(&v).contains("property material"),
        format!("the refusal names the property: {v}"),
    )?;
    want(
        pending(&c).await.iter().any(|a| a["id"] == json!(request)),
        "the request is still pending after the refusal".into(),
    )?;

    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/approvals/{request}/decide"),
        &admin,
        Some(json!({ "decision": "reject" })),
    )
    .await;
    want(s == StatusCode::OK, format!("reject: {s} {v}"))?;

    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/release"),
        &ed,
        Some(json!({})),
    )
    .await;
    want(
        s == StatusCode::OK && v["status"] == json!("pending_approval"),
        format!("second release: {s} {v}"),
    )?;
    let again = v["approval_request"]["id"]
        .as_str()
        .ok_or("no second request id")?
        .to_string();
    want(
        again != request,
        "the second release makes a new request".into(),
    )?;
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/approvals/{again}/decide"),
        &admin,
        Some(json!({ "decision": "approve" })),
    )
    .await;
    want(s == StatusCode::OK, format!("approve again: {s} {v}"))?;
    let released = v["revision"]["snapshot"]["properties"]
        .get(0)
        .map(|p| p["value"].clone());
    let revision_id = v["revision"]["id"].clone();
    if let Ok(url) = std::env::var("PDM_E2E_DATABASE_URL") {
        let rows = released_outbox(&url, &item).await?;
        want(
            rows.iter().any(|p| p["revision_id"] == revision_id),
            format!("one outbox row names the revision: {rows:?}"),
        )?;
    } else {
        eprintln!("PDM_E2E_DATABASE_URL not set: the outbox step is skipped");
    }
    want(
        released == Some(json!("ash")),
        format!("the release keeps the values at approval: {v}"),
    )
}

#[tokio::test]
#[ignore]
async fn e2e_approved_release_keeps_the_values_the_approver_saw() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let key = uuid::Uuid::new_v4().to_string();
    gate(&c, true).await;
    // A panic in the steps still reaches the code below, so approval goes off first.
    let outcome = tokio::spawn(approval_flow(c.clone(), key)).await;
    gate(&c, false).await;
    match outcome {
        Ok(result) => {
            if let Err(what) = result {
                panic!("{what}");
            }
        }
        Err(e) => std::panic::resume_unwind(e.into_panic()),
    }
}
