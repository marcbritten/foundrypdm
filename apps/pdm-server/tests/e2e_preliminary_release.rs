//! End-to-end check of preliminary releases: a preliminary release (P1, P2 and so on) marks a
//! version as tested and does not release the item. Production labels (A, B and so on) follow
//! production labels only. A production release may promote an older version that has a
//! preliminary release. Release approval gates both kinds.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE   (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!   PDM_E2E_DATABASE_URL  (optional) the server's database, for the outbox step
//!
//! Run against a disposable server, never one people use: it turns the organization's release
//! approval on and off and creates users, a project, items, versions and releases.

mod common;

use common::{
    admin_token, client, enabled, item_with_version, raw, send, upload, user_with_role,
};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};

async fn project(c: &Client, token: &str, key: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/projects",
        token,
        Some(json!({ "name": format!("preliminary-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s} {v}");
    v["project"]["id"].as_str().expect("project id").to_string()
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

/// The item detail, as `GET /items/{item}` answers it.
async fn detail(c: &Client, token: &str, item: &str) -> Result<Value, String> {
    let (s, v) = send(c, Method::GET, &format!("/items/{item}"), token, None).await;
    want(s.is_success(), format!("read the item: {s} {v}"))?;
    Ok(v)
}

/// The lifecycle state of an item: "wip", "in_review" or "released".
async fn state_of(c: &Client, token: &str, item: &str) -> Result<String, String> {
    let d = detail(c, token, item).await?;
    d["item"]["lifecycle_state"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| format!("no lifecycle_state: {d}"))
}

async fn expect_state(c: &Client, token: &str, item: &str, expected: &str) -> Result<(), String> {
    let got = state_of(c, token, item).await?;
    want(got == expected, format!("the item is {got}, not {expected}"))
}

/// Check in a new version of `item` the way `item_with_version` does: checkout, upload other
/// bytes, checkin, delete the checkout. Returns the new version id. `versions` of
/// `GET /items/{item}` lists the newest version first, so the new version is `versions[0]`.
async fn new_version(c: &Client, token: &str, item: &str) -> Result<String, String> {
    // A check-in on top of an existing version names that version's seq.
    let base = detail(c, token, item).await?["versions"][0]["seq"].clone();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        token,
        Some(json!({ "workstation": "e2e" })),
    )
    .await;
    want(s.is_success(), format!("checkout: {s} {v}"))?;
    let bytes = format!("preliminary test {item} {}", uuid::Uuid::new_v4());
    let (s, blob) = upload(c, token, bytes.into_bytes()).await;
    want(s.is_success(), format!("upload: {s} {blob}"))?;
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkin"),
        token,
        Some(json!({
            "sha256": blob["blob"]["sha256"],
            "filename": format!("part-{item}.step"),
            "base_version": base,
        })),
    )
    .await;
    want(s.is_success(), format!("checkin: {s} {v}"))?;
    let _ = send(c, Method::DELETE, &format!("/items/{item}/checkout"), token, None).await;
    let d = detail(c, token, item).await?;
    d["versions"][0]["id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| format!("no version id: {d}"))
}

/// A release request. `body` is the JSON the route takes.
async fn release(c: &Client, token: &str, item: &str, body: Value) -> (StatusCode, Value) {
    send(
        c,
        Method::POST,
        &format!("/items/{item}/release"),
        token,
        Some(body),
    )
    .await
}

/// The approval request id that a `pending_approval` answer names.
fn request_of(body: &Value) -> Result<String, String> {
    body["approval_request"]["id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| format!("no approval request id: {body}"))
}

/// Approve or reject a pending request, as the admin.
async fn decide(c: &Client, request: &str, decision: &str) -> (StatusCode, Value) {
    send(
        c,
        Method::POST,
        &format!("/approvals/{request}/decide"),
        &admin_token(),
        Some(json!({ "decision": decision })),
    )
    .await
}

/// The pending approval row with this id.
async fn pending_row(c: &Client, request: &str) -> Result<Value, String> {
    pending(c)
        .await
        .into_iter()
        .find(|a| a["id"] == json!(request))
        .ok_or_else(|| format!("request {request} is not pending"))
}

/// The row of `item` in the project's item list.
async fn list_row(c: &Client, token: &str, project: &str, item: &str) -> Result<Value, String> {
    let (s, v) = send(
        c,
        Method::GET,
        &format!("/projects/{project}/items"),
        token,
        None,
    )
    .await;
    want(s.is_success(), format!("list the items: {s} {v}"))?;
    v["items"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["id"] == json!(item)).cloned())
        .ok_or_else(|| format!("item {item} is not in the project list: {v}"))
}

#[tokio::test]
#[ignore]
async fn e2e_capabilities_list_preliminary_release() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let r = c
        .get(format!("{}/capabilities", common::base()))
        .send()
        .await
        .expect("request");
    assert_eq!(r.status().as_u16(), 200, "GET /capabilities without a token");
    let v: Value = r.json().await.expect("json body");
    let features: Vec<&str> = v["features"]
        .as_array()
        .expect("features is an array")
        .iter()
        .filter_map(|f| f.as_str())
        .collect();
    assert!(
        features.contains(&"preliminary_release"),
        "features: {features:?}"
    );
}

#[tokio::test]
#[ignore]
async fn e2e_preliminary_then_production_without_approval() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = uuid::Uuid::new_v4().to_string();
    gate(&c, false).await;
    let proj = project(&c, &admin, &key).await;
    let (item, v1) = item_with_version(&c, &admin, &proj, "Preliminary panel").await;
    let (_, ed) = user_with_role(&c, &key, "editor").await;

    // a. A new item is a work in progress.
    let state = state_of(&c, &ed, &item).await.expect("read the state");
    assert_eq!(state, "wip", "a new item");

    // b. The next preliminary label is P1.
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/items/{item}/revisions/next?kind=preliminary"),
        &ed,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "next label: {s} {v}");
    assert_eq!(v["label"], json!("P1"), "{v}");
    assert_eq!(v["kind"], json!("preliminary"), "{v}");

    // c. A preliminary release gives P1 and leaves the item in its state.
    let (s, v) = release(&c, &ed, &item, json!({ "kind": "preliminary" })).await;
    assert_eq!(s, StatusCode::OK, "preliminary release: {s} {v}");
    assert_eq!(v["revision"]["label"], json!("P1"), "{v}");
    assert_eq!(v["revision"]["kind"], json!("preliminary"), "{v}");
    let state = state_of(&c, &ed, &item).await.expect("read the state");
    assert_eq!(state, "wip", "a preliminary release keeps the state");

    // d. A second preliminary release of v1 is refused.
    let (s, v) = release(&c, &ed, &item, json!({ "kind": "preliminary" })).await;
    assert_eq!(s, StatusCode::CONFLICT, "second preliminary of v1: {s} {v}");

    // e. The readers do not count a preliminary release.
    let row = list_row(&c, &ed, &proj, &item).await.expect("the item row");
    assert!(row["latest_revision"].is_null(), "latest_revision: {row}");
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/projects/{proj}/releases"),
        &ed,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "releases: {s} {v}");
    let releases = v["releases"].as_array().cloned().unwrap_or_default();
    assert!(
        !releases.iter().any(|r| r["item"]["id"] == json!(item)),
        "the releases list has no row for a preliminary release: {v}"
    );

    // f. Typed labels must match their kind, and a kind must be known.
    let (s, v) = release(
        &c,
        &ed,
        &item,
        json!({ "kind": "production", "label": "P7" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "production label P7: {s} {v}");
    assert_eq!(v["error"]["reason"], json!("label_kind"), "{v}");
    let (s, v) = release(
        &c,
        &ed,
        &item,
        json!({ "kind": "preliminary", "label": "A" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "preliminary label A: {s} {v}");
    assert_eq!(v["error"]["reason"], json!("label_kind"), "{v}");
    let (s, v) = release(&c, &ed, &item, json!({ "kind": "draft" })).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "kind draft: {s} {v}");

    // g. Check in v2 and release it as P2.
    let v2 = new_version(&c, &admin, &item).await.expect("check in v2");
    let (s, v) = release(&c, &ed, &item, json!({ "kind": "preliminary" })).await;
    assert_eq!(s, StatusCode::OK, "preliminary of v2: {s} {v}");
    assert_eq!(v["revision"]["label"], json!("P2"), "{v}");
    assert_eq!(v["revision"]["version_id"], json!(v2), "{v}");

    // h. Check in v3. A production release of the older v1 promotes it to A.
    let v3 = new_version(&c, &admin, &item).await.expect("check in v3");
    let (s, v) = release(
        &c,
        &ed,
        &item,
        json!({ "kind": "production", "version_id": v1 }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "promote v1: {s} {v}");
    assert_eq!(v["revision"]["label"], json!("A"), "{v}");
    assert_eq!(v["revision"]["version_id"], json!(v1), "{v}");
    assert_eq!(v["revision"]["kind"], json!("production"), "{v}");
    let state = state_of(&c, &ed, &item).await.expect("read the state");
    assert_eq!(state, "released", "after the production release");

    // i. v1 has its production release now, so it is refused again.
    let (s, v) = release(
        &c,
        &ed,
        &item,
        json!({ "kind": "production", "version_id": v1 }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "promote v1 again: {s} {v}");

    // j. A preliminary release of the head v3 gives P3, and the item stays released.
    let (s, v) = release(&c, &ed, &item, json!({ "kind": "preliminary" })).await;
    assert_eq!(s, StatusCode::OK, "preliminary of v3: {s} {v}");
    assert_eq!(v["revision"]["label"], json!("P3"), "{v}");
    assert_eq!(v["revision"]["version_id"], json!(v3), "{v}");
    let state = state_of(&c, &ed, &item).await.expect("read the state");
    assert_eq!(state, "released", "a preliminary release keeps released");

    // k. A production release of the head v3 gives B.
    let (s, v) = release(&c, &ed, &item, json!({ "kind": "production" })).await;
    assert_eq!(s, StatusCode::OK, "production of v3: {s} {v}");
    assert_eq!(v["revision"]["label"], json!("B"), "{v}");
    assert_eq!(v["revision"]["version_id"], json!(v3), "{v}");

    // l. v2 has P2, but the newer v3 has a production release, so v2 is not promoted.
    let (s, v) = release(
        &c,
        &ed,
        &item,
        json!({ "kind": "production", "version_id": v2 }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "promote v2 after v3: {s} {v}");

    // m. A preliminary release of v2 is refused, because v2 is not the newest version.
    let (s, v) = release(
        &c,
        &ed,
        &item,
        json!({ "kind": "preliminary", "version_id": v2 }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "preliminary of v2: {s} {v}");

    // n. The readers count only the production release B.
    let row = list_row(&c, &ed, &proj, &item).await.expect("the item row");
    assert_eq!(row["latest_revision"], json!("B"), "{row}");
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/projects/{proj}/releases"),
        &ed,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "releases: {s} {v}");
    let releases = v["releases"].as_array().cloned().unwrap_or_default();
    let mine: Vec<&Value> = releases
        .iter()
        .filter(|r| r["item"]["id"] == json!(item))
        .collect();
    assert_eq!(mine.len(), 1, "one release row for the item: {v}");
    assert_eq!(mine[0]["revision"]["label"], json!("B"), "{v}");

    // o. The revisions list the releases in the order they were made.
    let revs = revisions(&c, &ed, &item).await;
    let labels: Vec<&str> = revs.iter().map(|r| r["label"].as_str().unwrap_or("")).collect();
    assert_eq!(labels, ["P1", "P2", "A", "P3", "B"], "{revs:?}");
    let kinds: Vec<&str> = revs.iter().map(|r| r["kind"].as_str().unwrap_or("")).collect();
    assert_eq!(
        kinds,
        ["preliminary", "preliminary", "production", "preliminary", "production"],
        "{revs:?}"
    );

    // p. The P1 design bytes are still there for the editor.
    let (s, text) = raw(
        &c,
        Method::GET,
        &format!("/items/{item}/revisions/P1/blob"),
        &ed,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "the P1 blob: {s} {text}");

    // q. The outbox holds both kinds of release.
    if let Ok(url) = std::env::var("PDM_E2E_DATABASE_URL") {
        let rows = released_outbox(&url, &item).await.expect("read the outbox");
        assert!(
            rows.iter().any(|p| p["kind"] == json!("preliminary")),
            "an outbox row of a preliminary release: {rows:?}"
        );
        assert!(
            rows.iter().any(|p| p["kind"] == json!("production")),
            "an outbox row of a production release: {rows:?}"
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
    let (item, _v1) = item_with_version(&c, &admin, &proj, "Preliminary panel").await;
    let (_, ed) = user_with_role(&c, &key, "editor").await;
    expect_state(&c, &ed, &item, "wip").await?;

    // A preliminary request waits for approval and puts the item in review.
    let (s, v) = release(&c, &ed, &item, json!({ "kind": "preliminary" })).await;
    want(
        s == StatusCode::OK && v["status"] == json!("pending_approval"),
        format!("preliminary release: {s} {v}"),
    )?;
    let request = request_of(&v)?;
    let row = pending_row(&c, &request).await?;
    want(
        row["release_kind"] == json!("preliminary"),
        format!("the pending row is a preliminary request: {row}"),
    )?;
    expect_state(&c, &ed, &item, "in_review").await?;

    // A rejected request makes no revision and gives the item its state back.
    let (s, v) = decide(&c, &request, "reject").await;
    want(s == StatusCode::OK, format!("reject: {s} {v}"))?;
    expect_state(&c, &ed, &item, "wip").await?;
    want(
        revisions(&c, &ed, &item).await.is_empty(),
        "a rejected request makes no revision".into(),
    )?;

    // The next preliminary request, approved, gives P1 and the item stays a work in progress.
    let (s, v) = release(&c, &ed, &item, json!({ "kind": "preliminary" })).await;
    want(
        s == StatusCode::OK && v["status"] == json!("pending_approval"),
        format!("second preliminary release: {s} {v}"),
    )?;
    let request = request_of(&v)?;
    let (s, v) = decide(&c, &request, "approve").await;
    want(s == StatusCode::OK, format!("approve P1: {s} {v}"))?;
    want(
        v["revision"]["label"] == json!("P1") && v["revision"]["kind"] == json!("preliminary"),
        format!("approved preliminary release: {v}"),
    )?;
    expect_state(&c, &ed, &item, "wip").await?;

    // A production request for head v1 is approved as A, and the item is released.
    let (s, v) = release(&c, &ed, &item, json!({})).await;
    want(
        s == StatusCode::OK && v["status"] == json!("pending_approval"),
        format!("production release: {s} {v}"),
    )?;
    let request = request_of(&v)?;
    let row = pending_row(&c, &request).await?;
    want(
        row["release_kind"] == json!("production"),
        format!("the pending row is a production request: {row}"),
    )?;
    let (s, v) = decide(&c, &request, "approve").await;
    want(s == StatusCode::OK, format!("approve A: {s} {v}"))?;
    want(
        v["revision"]["label"] == json!("A"),
        format!("approved production release: {v}"),
    )?;
    expect_state(&c, &ed, &item, "released").await?;

    // Check in v2. A preliminary request puts the item in review, and approval gives P2.
    let v2 = new_version(&c, &admin, &item).await?;
    let (s, v) = release(&c, &ed, &item, json!({ "kind": "preliminary" })).await;
    want(
        s == StatusCode::OK && v["status"] == json!("pending_approval"),
        format!("preliminary of v2: {s} {v}"),
    )?;
    let request = request_of(&v)?;
    expect_state(&c, &ed, &item, "in_review").await?;
    let (s, v) = decide(&c, &request, "approve").await;
    want(s == StatusCode::OK, format!("approve P2: {s} {v}"))?;
    want(
        v["revision"]["label"] == json!("P2") && v["revision"]["version_id"] == json!(v2),
        format!("approved P2 on v2: {v}"),
    )?;
    expect_state(&c, &ed, &item, "released").await?;

    // Check in v3. A production request promotes v2, and approval gives B on v2.
    let _v3 = new_version(&c, &admin, &item).await?;
    let (s, v) = release(
        &c,
        &ed,
        &item,
        json!({ "kind": "production", "version_id": v2 }),
    )
    .await;
    want(
        s == StatusCode::OK && v["status"] == json!("pending_approval"),
        format!("promote v2: {s} {v}"),
    )?;
    let request = request_of(&v)?;
    let (s, v) = decide(&c, &request, "approve").await;
    want(s == StatusCode::OK, format!("approve B: {s} {v}"))?;
    want(
        v["revision"]["label"] == json!("B") && v["revision"]["version_id"] == json!(v2),
        format!("approved B on v2: {v}"),
    )?;

    // The approved releases are the item.released rows that the approval wrote.
    if let Ok(url) = std::env::var("PDM_E2E_DATABASE_URL") {
        let rows = released_outbox(&url, &item).await?;
        want(
            rows.iter().any(|p| {
                !p["approval_request"].is_null() && p["kind"] == json!("preliminary")
            }),
            format!("an approved preliminary outbox row: {rows:?}"),
        )?;
        want(
            rows.iter().any(|p| {
                !p["approval_request"].is_null() && p["kind"] == json!("production")
            }),
            format!("an approved production outbox row: {rows:?}"),
        )?;
    } else {
        eprintln!("PDM_E2E_DATABASE_URL not set: the outbox step is skipped");
    }
    expect_state(&c, &ed, &item, "released").await
}

#[tokio::test]
#[ignore]
async fn e2e_preliminary_release_with_approval() {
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
