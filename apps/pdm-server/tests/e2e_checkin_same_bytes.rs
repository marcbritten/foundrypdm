//! End-to-end check of a check-in of the same bytes as the head version.
//!
//! The server does not compare the bytes with the head version. Each check-in makes a new version
//! row, even when its sha256 is the sha256 of the head. The test records that behavior:
//!   - A plain save of the same bytes makes a new row with `revision` one higher and the same
//!     `version`.
//!   - A save of the same bytes as a new version makes a new row with `version` one higher and
//!     `revision` 1.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE           (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN    an admin token (it makes the project and the item)
//!
//! Run:
//!   PDM_E2E=1 PDM_E2E_BASE=<server> PDM_E2E_ADMIN_TOKEN=<token> \
//!     cargo test --locked --release -p pdm-server --test e2e_checkin_same_bytes -- --ignored
//!
//! Checks:
//!   1. An item with one version. Its sha256, blob_id, version, revision and seq are noted.
//!   2. A check-out, then a plain save of the same sha256 with `keep_lease`. The new row has the
//!      same sha256 and blob_id, the same `version`, and `revision` one higher.
//!   3. The same sha256 saved again with `new_version: true`, on the kept lease. The new row has
//!      the same sha256 and blob_id, `version` one higher and `revision` 1.
//!   4. `GET /items/{id}/versions` lists three rows, all with that sha256 and blob_id.

mod common;

use common::*;
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};

/// The version rows of an item, newest first, as `GET /items/{id}/versions` gives them.
async fn versions_of(c: &Client, token: &str, item: &str) -> Vec<Value> {
    let (s, v) = send(c, Method::GET, &format!("/items/{item}/versions"), token, None).await;
    assert_eq!(s, StatusCode::OK, "list versions: {v}");
    v["versions"].as_array().cloned().unwrap_or_default()
}

#[tokio::test]
#[ignore]
async fn e2e_checkin_of_the_same_bytes_makes_a_new_version() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let u = random_id().replace('-', "");

    // 1. A project and an item with one version.
    let (s, v) = send(
        &c,
        Method::POST,
        "/projects",
        &admin,
        Some(json!({ "name": format!("SameBytes-{u}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s} {v}");
    let project = v["project"]["id"].as_str().expect("project id").to_string();
    let (item, first_id) = item_with_version(&c, &admin, &project, "same bytes").await;

    let rows = versions_of(&c, &admin, &item).await;
    assert_eq!(rows.len(), 1, "one version before the save: {rows:?}");
    let first = &rows[0];
    assert_eq!(first["id"], json!(first_id), "the one row is the first version: {first}");
    assert_eq!(first["version"], json!(1), "{first}");
    assert_eq!(first["revision"], json!(1), "{first}");
    let sha = first["sha256"].as_str().expect("sha256").to_string();
    let blob_id = first["blob_id"].clone();
    let seq1 = first["seq"].as_i64().expect("seq");

    // 2. A check-out, then a plain save of the same bytes. No `new_version`.
    let (s, b) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        &admin,
        Some(json!({ "workstation": "e2e-same", "session": "" })),
    )
    .await;
    assert!(s.is_success(), "checkout: {s} {b}");
    let (s, b) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/checkin"),
        &admin,
        Some(json!({
            "sha256": sha,
            "base_version": seq1,
            "workstation": "e2e-same",
            "keep_lease": true,
            "commit_message": "same bytes, plain save"
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "plain save of the same bytes: {b}");
    let saved = &b["version"];
    assert_eq!(saved["version"], json!(1), "a plain save keeps the version: {saved}");
    assert_eq!(saved["revision"], json!(2), "a plain save adds one revision: {saved}");
    let seq2 = saved["seq"].as_i64().expect("seq");
    assert_eq!(seq2, seq1 + 1, "a plain save takes the next seq: {saved}");

    let rows = versions_of(&c, &admin, &item).await;
    assert_eq!(rows.len(), 2, "two rows after the plain save: {rows:?}");
    let second = rows
        .iter()
        .find(|r| r["id"] == saved["id"])
        .expect("the saved row is listed");
    assert_eq!(second["sha256"], json!(sha), "{second}");
    assert_eq!(second["blob_id"], blob_id, "{second}");

    // 3. The same bytes as a new version. The kept lease from step 2 is used, so no check-out.
    let (s, b) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/checkin"),
        &admin,
        Some(json!({
            "sha256": sha,
            "base_version": seq2,
            "workstation": "e2e-same",
            "new_version": true,
            "commit_message": "same bytes, new version"
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "new version of the same bytes: {b}");
    let major = &b["version"];
    assert_eq!(major["version"], json!(2), "a new version adds one to version: {major}");
    assert_eq!(major["revision"], json!(1), "a new version starts at revision 1: {major}");
    assert_eq!(major["seq"].as_i64(), Some(seq2 + 1), "{major}");

    // 4. Three rows, all with the same sha256 and blob, newest first.
    let rows = versions_of(&c, &admin, &item).await;
    assert_eq!(rows.len(), 3, "three rows after the three saves: {rows:?}");
    for r in &rows {
        assert_eq!(r["sha256"], json!(sha), "every row has the same sha256: {r}");
        assert_eq!(r["blob_id"], blob_id, "every row has the same blob: {r}");
    }
    assert_eq!(rows[0]["id"], major["id"], "the newest row is the new version: {rows:?}");
    assert_eq!((rows[0]["version"].clone(), rows[0]["revision"].clone()), (json!(2), json!(1)), "{rows:?}");
    assert_eq!((rows[1]["version"].clone(), rows[1]["revision"].clone()), (json!(1), json!(2)), "{rows:?}");
    assert_eq!((rows[2]["version"].clone(), rows[2]["revision"].clone()), (json!(1), json!(1)), "{rows:?}");
}
