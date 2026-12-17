//! End-to-end checks of the history tools: restore a project as of a date, compare two
//! versions, and the retention policy with its pruning.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE              (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN       an admin of the organization
//!
//! Run against a disposable server: the pruning test removes versions across the whole
//! organization — on a fresh server that is only this file's own items. Every name carries
//! a unique suffix, so this file can run twice on one server.
//!
//! Checks:
//!   1. Restore as of a date: the dry run plans it, the run checks the version current at the
//!      date back in as a new version (with its references), items already at the date and
//!      items made after it are skipped, a second run is a no-op. A viewer is refused and a
//!      bad date is a 400.
//!   2. Compare two versions: size, hash, the versions each uses, and the item's properties
//!      at each version's check-in time. A version of another item is 404; the same version
//!      twice is a 400.
//!   3. Retention: the policy saves and validates, the vault's storage used shows, a dry run
//!      plans the pruning, the run removes the old versions and frees their blobs, and a
//!      released version stands. A viewer is refused.

mod common;

use chrono::{DateTime, Utc};
use common::{admin_token, client, enabled, random_id, send, upload, user_with_role};
use reqwest::{Client, Method, StatusCode};
use serde_json::{json, Value};

/// An item of `project` with `count` versions of distinct content, checked in one after the
/// other. Returns (item id, version ids oldest first).
async fn item_with_n_versions(
    c: &Client,
    token: &str,
    project: &str,
    key: &str,
    count: usize,
) -> (String, Vec<String>) {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/projects/{project}/items"),
        token,
        Some(json!({ "description": format!("History {key}") })),
    )
    .await;
    assert!(s.is_success(), "create item: {s} {v}");
    let item = v["item"]["id"].as_str().expect("item id").to_string();
    let mut versions = Vec::new();
    for i in 0..count {
        let (s, _) = send(
            c,
            Method::POST,
            &format!("/items/{item}/checkout"),
            token,
            Some(json!({ "workstation": "e2e" })),
        )
        .await;
        assert!(s.is_success(), "checkout: {s}");
        let (s, blob) = upload(c, token, format!("history {key} version {i}").into_bytes()).await;
        assert!(s.is_success(), "upload: {s}");
        // The check-in names the version it builds on: the head as it stands now.
        let (_, detail) = send(c, Method::GET, &format!("/items/{item}"), token, None).await;
        let base = detail["head_version"]["seq"].as_i64();
        let mut body = json!({
            "sha256": blob["blob"]["sha256"],
            "filename": format!("part-{item}.step"),
            "commit_message": format!("v{}", i + 1),
        });
        body["base_version"] = match base {
            Some(seq) => json!(seq),
            None => Value::Null,
        };
        let (s, v) = send(c, Method::POST, &format!("/items/{item}/checkin"), token, Some(body)).await;
        assert!(s.is_success(), "checkin: {s} {v}");
        let _ = send(c, Method::DELETE, &format!("/items/{item}/checkout"), token, None).await;
        let (_, detail) = send(c, Method::GET, &format!("/items/{item}"), token, None).await;
        versions.push(
            detail["versions"][0]["id"]
                .as_str()
                .expect("new version id")
                .to_string(),
        );
    }
    (item, versions)
}

/// One more version of `item` on top of the head, optionally using `references`.
async fn checkin_more(c: &Client, token: &str, item: &str, body: Value) -> String {
    let (s, _) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        token,
        Some(json!({ "workstation": "e2e" })),
    )
    .await;
    assert!(s.is_success(), "checkout: {s}");
    let blob_bytes = format!("more {item} {}", random_id());
    let (s, blob) = upload(c, token, blob_bytes.into_bytes()).await;
    assert!(s.is_success(), "upload: {s}");
    let (_, detail) = send(c, Method::GET, &format!("/items/{item}"), token, None).await;
    let mut payload = body;
    payload["sha256"] = blob["blob"]["sha256"].clone();
    payload["filename"] = json!(format!("part-{item}.step"));
    payload["base_version"] = detail["head_version"]["seq"].clone();
    let (s, v) = send(c, Method::POST, &format!("/items/{item}/checkin"), token, Some(payload)).await;
    assert!(s.is_success(), "checkin: {s} {v}");
    let _ = send(c, Method::DELETE, &format!("/items/{item}/checkout"), token, None).await;
    v["version"]["id"].as_str().expect("version id").to_string()
}

#[tokio::test]
#[ignore = "needs PDM_E2E=1 and a disposable server"]
async fn e2e_restore_as_of_date() {
    if !enabled() {
        return;
    }
    let c = client();
    let key = random_id();
    let (s, p) = send(
        &c,
        Method::POST,
        "/projects",
        &admin_token(),
        Some(json!({ "name": format!("restore-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s} {p}");
    let project = p["project"]["id"].as_str().expect("project id").to_string();

    // A: v1, v2 (which uses v1), v3. The date falls between v2 and v3, so the version current
    // at the date is v2 — with its reference to v1. B: one version, made after the date.
    let (item_a, _) = item_with_n_versions(&c, &admin_token(), &project, &format!("a-{key}"), 1).await;
    let (_, detail) = send(&c, Method::GET, &format!("/items/{item_a}"), &admin_token(), None).await;
    let v1 = detail["versions"][0]["id"].as_str().expect("v1 id").to_string();
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let v2 = checkin_more(
        &c,
        &admin_token(),
        &item_a,
        json!({ "references": [{ "version_id": v1, "kind": "model", "occurrences": 1 }] }),
    )
    .await;
    let (_, detail) = send(&c, Method::GET, &format!("/items/{item_a}"), &admin_token(), None).await;
    let v2_at: DateTime<Utc> =
        serde_json::from_value(detail["versions"][0]["committed_at"].clone()).expect("v2 time");
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let v3 = checkin_more(&c, &admin_token(), &item_a, json!({})).await;
    let (item_b, _) = item_with_n_versions(&c, &admin_token(), &project, &format!("b-{key}"), 1).await;
    let _ = v3;

    // The date: half a second after v2, before v3.
    let as_of = (v2_at + chrono::Duration::milliseconds(500)).to_rfc3339();
    // The dry run plans it: A restores to v2, B has no version at the date.
    let (s, plan) = send(
        &c,
        Method::POST,
        &format!("/projects/{project}/restore-as-of"),
        &admin_token(),
        Some(json!({ "as_of": as_of, "dry_run": true })),
    )
    .await;
    assert!(s.is_success(), "dry run: {s} {plan}");
    assert_eq!(plan["restored"], json!(1));
    assert_eq!(plan["skipped"], json!(1));
    let items = plan["items"].as_array().expect("items").clone();
    let a_out = items
        .iter()
        .find(|o| o["item_id"] == json!(item_a))
        .expect("A in the plan");
    assert_eq!(a_out["action"], json!("restored"));
    assert_eq!(a_out["from_version_id"], json!(v2));
    let b_out = items
        .iter()
        .find(|o| o["item_id"] == json!(item_b))
        .expect("B in the plan");
    assert_eq!(b_out["action"], json!("skipped"));
    assert_eq!(b_out["reason"], json!("no_version_at_date"));
    // The dry run wrote nothing: A still has its three versions.
    let (_, detail) = send(&c, Method::GET, &format!("/items/{item_a}"), &admin_token(), None).await;
    assert_eq!(detail["versions"].as_array().expect("versions").len(), 3);

    // The run checks v2 back in as a new version of A, with v2's reference to v1.
    let (s, done) = send(
        &c,
        Method::POST,
        &format!("/projects/{project}/restore-as-of"),
        &admin_token(),
        Some(json!({ "as_of": as_of })),
    )
    .await;
    assert!(s.is_success(), "restore: {s} {done}");
    assert_eq!(done["restored"], json!(1));
    let (_, detail) = send(&c, Method::GET, &format!("/items/{item_a}"), &admin_token(), None).await;
    let versions = detail["versions"].as_array().expect("versions").clone();
    assert_eq!(versions.len(), 4, "the restore added a version");
    let head = &versions[0];
    let old_v2 = versions.get(2).expect("the old v2");
    assert_eq!(head["sha256"], old_v2["sha256"], "the head holds v2's content");
    let head_id = head["id"].as_str().expect("head id").to_string();
    let (s, refs) = send(
        &c,
        Method::GET,
        &format!("/versions/{head_id}/references"),
        &admin_token(),
        None,
    )
    .await;
    assert!(s.is_success());
    assert_eq!(refs["total"], json!(1), "the restored version uses what v2 used");
    assert_eq!(refs["references"][0]["version_id"], json!(v1));
    // B stands still.
    let (_, b_detail) = send(&c, Method::GET, &format!("/items/{item_b}"), &admin_token(), None).await;
    assert_eq!(b_detail["versions"].as_array().expect("versions").len(), 1);

    // A second run at the same date is a no-op: the head already holds the content.
    let (s, again) = send(
        &c,
        Method::POST,
        &format!("/projects/{project}/restore-as-of"),
        &admin_token(),
        Some(json!({ "as_of": as_of })),
    )
    .await;
    assert!(s.is_success(), "second restore: {s} {again}");
    assert_eq!(again["restored"], json!(0));

    // A viewer is refused, and a bad date is a 400.
    let (_, viewer_token) = user_with_role(&c, &format!("viewer-{key}"), "viewer").await;
    let (s, _) = send(
        &c,
        Method::POST,
        &format!("/projects/{project}/restore-as-of"),
        &viewer_token,
        Some(json!({ "as_of": as_of })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a viewer restores nothing");
    let (s, _) = send(
        &c,
        Method::POST,
        &format!("/projects/{project}/restore-as-of"),
        &admin_token(),
        Some(json!({ "as_of": "not a date" })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
#[ignore = "needs PDM_E2E=1 and a disposable server"]
async fn e2e_compare_versions() {
    if !enabled() {
        return;
    }
    let c = client();
    let key = random_id();
    let (s, p) = send(
        &c,
        Method::POST,
        "/projects",
        &admin_token(),
        Some(json!({ "name": format!("compare-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s} {p}");
    let project = p["project"]["id"].as_str().expect("project id").to_string();

    // v1, then a property, then v2 (which uses v1).
    let (item, versions) = item_with_n_versions(&c, &admin_token(), &project, &format!("c-{key}"), 1).await;
    let v1 = versions[0].clone();
    let (s, _) = send(
        &c,
        Method::PUT,
        &format!("/items/{item}/properties/material"),
        &admin_token(),
        Some(json!({ "value": "Steel", "value_type": "text" })),
    )
    .await;
    assert!(s.is_success(), "set property: {s}");
    let v2 = checkin_more(&c, &admin_token(), &item, json!({
        "references": [{ "version_id": v1, "kind": "model", "occurrences": 2 }],
    }))
    .await;

    let (s, cmp) = send(
        &c,
        Method::GET,
        &format!("/items/{item}/versions/compare?a={v1}&b={v2}"),
        &admin_token(),
        None,
    )
    .await;
    assert!(s.is_success(), "compare: {s} {cmp}");
    assert_eq!(cmp["a"]["id"], json!(v1));
    assert_eq!(cmp["b"]["id"], json!(v2));
    assert_ne!(cmp["a"]["sha256"], cmp["b"]["sha256"], "the two versions differ");
    assert!(cmp["a"]["size_bytes"].is_number());
    // The property was set after v1: v1 had none, v2 has it.
    assert_eq!(cmp["a"]["properties"], json!([]), "v1 predates the property");
    assert_eq!(cmp["b"]["properties"], json!([["material", "Steel"]]), "v2 has it");
    assert!(cmp["properties_note"].as_str().expect("note").contains("audit log"));
    // v2 uses v1 twice; v1 uses nothing.
    assert_eq!(cmp["a"]["references_total"], json!(0));
    assert_eq!(cmp["b"]["references_total"], json!(1));
    assert_eq!(cmp["b"]["references"][0]["occurrences"], json!(2));
    assert_eq!(cmp["b"]["references"][0]["item_id"], json!(item), "v2 uses this item's v1");

    // A version of another item is 404; the same version twice is a 400.
    let (item2, versions2) = item_with_n_versions(&c, &admin_token(), &project, &format!("d-{key}"), 1).await;
    let (s, _) = send(
        &c,
        Method::GET,
        &format!("/items/{item}/versions/compare?a={v1}&b={}", versions2[0]),
        &admin_token(),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "another item's version");
    let (s, _) = send(
        &c,
        Method::GET,
        &format!("/items/{item}/versions/compare?a={v1}&b={v1}"),
        &admin_token(),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let _ = item2;
}

#[tokio::test]
#[ignore = "needs PDM_E2E=1 and a disposable server"]
async fn e2e_retention_and_pruning() {
    if !enabled() {
        return;
    }
    let c = client();
    let key = random_id();
    let (s, p) = send(
        &c,
        Method::POST,
        "/projects",
        &admin_token(),
        Some(json!({ "name": format!("retention-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s} {p}");
    let project = p["project"]["id"].as_str().expect("project id").to_string();

    // The policy and the storage used. A previous run on this server may have left a counting
    // mode, so the test sets "all" first and reads it back.
    let (s, _) = send(
        &c,
        Method::PUT,
        "/settings/retention",
        &admin_token(),
        Some(json!({ "mode": "all" })),
    )
    .await;
    assert!(s.is_success(), "set policy: {s}");
    let (s, st) = send(&c, Method::GET, "/settings/retention", &admin_token(), None).await;
    assert!(s.is_success(), "get retention: {s} {st}");
    assert_eq!(st["mode"], json!("all"));
    assert!(st["usage"]["blobs"].is_number(), "the vault's blobs");
    assert!(st["usage"]["bytes"].is_number(), "the vault's bytes");
    assert!(st["usage"]["versions"].is_number());

    // The policy saves; a bad mode or count is refused.
    let (s, _) = send(
        &c,
        Method::PUT,
        "/settings/retention",
        &admin_token(),
        Some(json!({ "mode": "nope" })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = send(
        &c,
        Method::PUT,
        "/settings/retention",
        &admin_token(),
        Some(json!({ "mode": "last_n", "keep": 0 })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, st) = send(
        &c,
        Method::PUT,
        "/settings/retention",
        &admin_token(),
        Some(json!({ "mode": "last_n", "keep": 2 })),
    )
    .await;
    assert!(s.is_success(), "save retention: {s} {st}");
    assert_eq!(st["mode"], json!("last_n"));
    assert_eq!(st["keep"], json!(2));

    // An item with four versions: the two oldest are the plan's.
    let (item, versions) = item_with_n_versions(&c, &admin_token(), &project, &format!("p-{key}"), 4).await;
    let (s, plan) = send(
        &c,
        Method::POST,
        "/settings/retention/prune",
        &admin_token(),
        Some(json!({ "dry_run": true })),
    )
    .await;
    assert!(s.is_success(), "prune plan: {s} {plan}");
    let planned: Vec<Value> = plan["versions"]
        .as_array()
        .expect("versions")
        .iter()
        .filter(|v| v["item_id"] == json!(item))
        .cloned()
        .collect();
    assert_eq!(planned.len(), 2, "the two oldest of the four");
    assert!(!plan["blobs"].as_array().expect("blobs").is_empty(), "their blobs are freed");
    // The dry run wrote nothing.
    let (_, detail) = send(&c, Method::GET, &format!("/items/{item}"), &admin_token(), None).await;
    assert_eq!(detail["versions"].as_array().expect("versions").len(), 4);

    // The run removes them; the two newest stand, and the vault lost their blobs.
    let (s, before) = send(&c, Method::GET, "/settings/retention", &admin_token(), None).await;
    assert!(s.is_success());
    let blobs_before = before["usage"]["blobs"].as_i64().expect("blobs");
    let (s, done) = send(
        &c,
        Method::POST,
        "/settings/retention/prune",
        &admin_token(),
        Some(json!({ "dry_run": false })),
    )
    .await;
    assert!(s.is_success(), "prune: {s} {done}");
    assert!(done["bytes_freed"].as_i64().expect("bytes") > 0);
    let (_, detail) = send(&c, Method::GET, &format!("/items/{item}"), &admin_token(), None).await;
    let left = detail["versions"].as_array().expect("versions").clone();
    assert_eq!(left.len(), 2, "the two newest stand");
    assert_eq!(left[0]["id"], json!(versions[3]));
    assert_eq!(left[1]["id"], json!(versions[2]));
    let (s, after) = send(&c, Method::GET, "/settings/retention", &admin_token(), None).await;
    assert!(s.is_success());
    let removed = done["blobs"].as_array().expect("blobs").len();
    assert!(removed >= 2, "the run removed at least the two blobs of this item");
    assert_eq!(
        after["usage"]["blobs"].as_i64().expect("blobs"),
        blobs_before - removed as i64,
        "the vault lost exactly the blobs the run reported"
    );

    // A released version stands: release the head, add one more, prune with keep=1.
    let (s, _) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/release"),
        &admin_token(),
        Some(json!({ "note": "release for the pruning test" })),
    )
    .await;
    assert!(s.is_success(), "release: {s}");
    let v5 = checkin_more(&c, &admin_token(), &item, json!({})).await;
    let (s, _) = send(
        &c,
        Method::PUT,
        "/settings/retention",
        &admin_token(),
        Some(json!({ "mode": "last_n", "keep": 1 })),
    )
    .await;
    assert!(s.is_success(), "save retention: {s}");
    let (s, done) = send(
        &c,
        Method::POST,
        "/settings/retention/prune",
        &admin_token(),
        Some(json!({ "dry_run": false })),
    )
    .await;
    assert!(s.is_success(), "prune: {s} {done}");
    let (_, detail) = send(&c, Method::GET, &format!("/items/{item}"), &admin_token(), None).await;
    let left = detail["versions"].as_array().expect("versions").clone();
    let ids: Vec<&Value> = left.iter().collect();
    assert_eq!(ids.len(), 2, "the released head and the new one stand");
    assert!(ids.iter().any(|v| v["id"] == json!(v5)), "the new version stands");
    let released = left.iter().find(|v| v["id"] != json!(v5)).expect("the released one");
    let (s, revs) = send(
        &c,
        Method::GET,
        &format!("/items/{item}/revisions"),
        &admin_token(),
        None,
    )
    .await;
    assert!(s.is_success());
    assert!(
        revs["revisions"]
            .as_array()
            .expect("revisions")
            .iter()
            .any(|r| r["version_id"] == released["id"]),
        "the version that stands is the released one"
    );

    // A viewer is refused the setting and the pruning.
    let (_, viewer_token) = user_with_role(&c, &format!("viewer-{key}"), "viewer").await;
    let (s, _) = send(&c, Method::GET, "/settings/retention", &viewer_token, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = send(
        &c,
        Method::PUT,
        "/settings/retention",
        &viewer_token,
        Some(json!({ "mode": "all" })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = send(
        &c,
        Method::POST,
        "/settings/retention/prune",
        &viewer_token,
        Some(json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Back to keeping every version, so a later test on this server is not pruned.
    let (s, _) = send(
        &c,
        Method::PUT,
        "/settings/retention",
        &admin_token(),
        Some(json!({ "mode": "all" })),
    )
    .await;
    assert!(s.is_success(), "restore the policy: {s}");
}