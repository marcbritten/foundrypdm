//! End-to-end checks of the ERP write-back (issue #156, part 3): the external IDs of an item,
//! the `erp.*` properties an integration token owns, and the sync status of each release.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE   (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!   PDM_E2E_OTHER_ORG_TOKEN  (optional: an editor of a second organization; the
//!   cross-organization checks are left out without it)
//!
//! Run against a disposable server, never one people use: it creates users, projects, items and
//! revisions. The tests of this file share the organization, so run them one at a time
//! (`--test-threads=1`).

mod common;

use common::{admin_token, client, enabled, error_message, item_with_version, send, user_with_role};
use reqwest::{Client, Method, StatusCode};
use serde_json::json;
use uuid::Uuid;

/// A token of a second organization, when the sweep provides one: those checks are left out
/// without it.
fn other_org_token() -> Option<String> {
    std::env::var("PDM_E2E_OTHER_ORG_TOKEN")
        .ok()
        .filter(|t| !t.is_empty())
}

async fn project(c: &Client, token: &str, key: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/projects",
        token,
        Some(json!({ "name": format!("writeback-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s} {v}");
    v["project"]["id"].as_str().expect("project id").to_string()
}

async fn set_gate(c: &Client, on: bool) {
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

/// A service account and its token: (account id, token value). The token carries the current
/// service scopes, `erp.write` among them.
async fn service_account(c: &Client, key: &str) -> (String, String) {
    let (s, v) = send(
        c,
        Method::POST,
        "/service-accounts",
        &admin_token(),
        Some(json!({ "name": format!("erp-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create service account: {s} {v}");
    let id = v["service_account"]["id"]
        .as_str()
        .expect("account id")
        .to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/service-accounts/{id}/tokens"),
        &admin_token(),
        Some(json!({ "name": "erp-token" })),
    )
    .await;
    assert!(s.is_success(), "issue token: {s} {v}");
    let token = v["token"].as_str().expect("token").to_string();
    (id, token)
}

/// A direct release of `item` by `editor`: the revision id.
async fn release_of(c: &Client, editor: &str, item: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/release"),
        editor,
        Some(json!({ "note": "write-back test" })),
    )
    .await;
    assert!(s.is_success(), "release: {s} {v}");
    v["revision"]["id"].as_str().expect("revision id").to_string()
}

// ── The external IDs of an item ─────────────────────────────────────────────

#[tokio::test]
#[ignore]
async fn e2e_item_external_ids() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = Uuid::new_v4().to_string();
    set_gate(&c, false).await;
    let proj = project(&c, &admin, &key).await;
    let (item, _version) = item_with_version(&c, &admin, &proj, "Write-back panel").await;
    let (other_item, _other_version) = item_with_version(&c, &admin, &proj, "Write-back other").await;
    let (_, ed) = user_with_role(&c, &key, "editor").await;
    let (_, viewer) = user_with_role(&c, &key, "viewer").await;

    // The audit cursor before this test writes anything.
    let v = send(&c, Method::GET, "/audit?since=0&limit=1", &admin, None).await.1;
    let since = v["last_id"].as_i64().unwrap_or(0);

    // An editor sets the ID of the ERP system; the list shows it.
    let (s, v) = send(
        &c,
        Method::PUT,
        &format!("/items/{item}/external-ids/erp"),
        &ed,
        Some(json!({ "external_id": format!("ERP-ITEM-{key}") })),
    )
    .await;
    assert!(s.is_success(), "set the external ID: {s} {v}");
    let ids = v["external_ids"].as_array().cloned().unwrap_or_default();
    assert_eq!(ids.len(), 1, "{ids:?}");
    assert_eq!(ids[0]["system"], json!("erp"));
    assert_eq!(ids[0]["external_id"], json!(format!("ERP-ITEM-{key}")));
    assert_eq!(ids[0]["item_id"], json!(item));

    // A second system gets its own ID; the list keeps both, ordered by system.
    let (s, v) = send(
        &c,
        Method::PUT,
        &format!("/items/{item}/external-ids/mes"),
        &ed,
        Some(json!({ "external_id": format!("MES-{key}") })),
    )
    .await;
    assert!(s.is_success(), "set the second system's ID: {s} {v}");
    let ids = v["external_ids"].as_array().cloned().unwrap_or_default();
    assert_eq!(ids.len(), 2, "{ids:?}");
    assert_eq!(ids[0]["system"], json!("erp"), "ordered by system");
    assert_eq!(ids[1]["system"], json!("mes"));

    // Setting the same system again replaces the ID.
    let (s, v) = send(
        &c,
        Method::PUT,
        &format!("/items/{item}/external-ids/erp"),
        &ed,
        Some(json!({ "external_id": format!("ERP-NEW-{key}") })),
    )
    .await;
    assert!(s.is_success(), "replace the ID: {s} {v}");
    let ids = v["external_ids"].as_array().cloned().unwrap_or_default();
    assert_eq!(ids.len(), 2, "{ids:?}");
    assert_eq!(
        ids[0]["external_id"],
        json!(format!("ERP-NEW-{key}")),
        "the ID was replaced: {ids:?}"
    );

    // Another item cannot take the same system and ID: 409, naming the holder.
    let (s, v) = send(
        &c,
        Method::PUT,
        &format!("/items/{other_item}/external-ids/erp"),
        &ed,
        Some(json!({ "external_id": format!("ERP-NEW-{key}") })),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "the ID is taken: {s} {v}");
    assert!(
        error_message(&v).contains("already on the item"),
        "the refusal names the holder: {v}"
    );

    // A viewer only reads: 403 with the role in the message.
    let (s, v) = send(
        &c,
        Method::PUT,
        &format!("/items/{item}/external-ids/erp"),
        &viewer,
        Some(json!({ "external_id": "no" })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a viewer writes: {s} {v}");
    assert!(
        error_message(&v).contains("role or above"),
        "the viewer refusal: {v}"
    );

    // Removing the ID leaves the other; removing it again is 404.
    let (s, v) = send(
        &c,
        Method::DELETE,
        &format!("/items/{item}/external-ids/erp"),
        &ed,
        None,
    )
    .await;
    assert!(s.is_success(), "remove the ID: {s} {v}");
    let ids = v["external_ids"].as_array().cloned().unwrap_or_default();
    assert_eq!(ids.len(), 1, "{ids:?}");
    assert_eq!(ids[0]["system"], json!("mes"));
    let (s, v) = send(
        &c,
        Method::DELETE,
        &format!("/items/{item}/external-ids/erp"),
        &ed,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "removing twice: {s} {v}");

    // Another organization's item is refused by its real id.
    if let Some(other) = other_org_token() {
        let other_proj = project(&c, &other, &key).await;
        let (other_it, _other_v) = item_with_version(&c, &other, &other_proj, "Other org").await;
        let (s, v) = send(
            &c,
            Method::PUT,
            &format!("/items/{other_it}/external-ids/erp"),
            &ed,
            Some(json!({ "external_id": format!("ERP-OTHER-{key}") })),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "another organization's item: {s} {v}"
        );
    } else {
        eprintln!("PDM_E2E_OTHER_ORG_TOKEN not set; the cross-organization check is left out");
    }

    // The audit log names both actions, with the system and the ID.
    let v = send(
        &c,
        Method::GET,
        &format!("/audit?since={since}&limit=500"),
        &admin,
        None,
    )
    .await
    .1;
    let events = v["events"].as_array().cloned().unwrap_or_default();
    let set = events
        .iter()
        .find(|e| e["action"] == json!("item.external_id_set"))
        .unwrap_or_else(|| panic!("item.external_id_set in the audit: {v}"));
    assert_eq!(set["object_type"], json!("item"));
    assert_eq!(set["object_id"], json!(item));
    assert_eq!(set["detail"]["system"], json!("erp"));
    let removed = events
        .iter()
        .find(|e| e["action"] == json!("item.external_id_deleted"))
        .unwrap_or_else(|| panic!("item.external_id_deleted in the audit: {v}"));
    assert_eq!(removed["object_id"], json!(item));
    assert_eq!(removed["detail"]["external_id"], json!(format!("ERP-NEW-{key}")));
}

// ── The sync status of a release ────────────────────────────────────────────

#[tokio::test]
#[ignore]
async fn e2e_release_sync_status() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = Uuid::new_v4().to_string();
    set_gate(&c, false).await;
    let proj = project(&c, &admin, &key).await;
    let (item, _version) = item_with_version(&c, &admin, &proj, "Sync panel").await;
    let (_, ed) = user_with_role(&c, &key, "editor").await;
    let revision = release_of(&c, &ed, &item).await;

    // Nothing was recorded yet: an empty list, not an error.
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/releases/{revision}/sync"),
        &ed,
        None,
    )
    .await;
    assert!(s.is_success(), "read the sync: {s} {v}");
    assert_eq!(v["sync"], json!([]), "nothing was recorded: {v}");

    // An unknown status is refused.
    let (s, v) = send(
        &c,
        Method::PUT,
        &format!("/releases/{revision}/sync/erp"),
        &ed,
        Some(json!({ "status": "done" })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "an unknown status: {s} {v}");

    // A synced status needs the ERP reference, a failed one the reason.
    let (s, v) = send(
        &c,
        Method::PUT,
        &format!("/releases/{revision}/sync/erp"),
        &ed,
        Some(json!({ "status": "synced" })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "synced without a reference: {s} {v}");
    let (s, v) = send(
        &c,
        Method::PUT,
        &format!("/releases/{revision}/sync/erp"),
        &ed,
        Some(json!({ "status": "failed" })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "failed without a reason: {s} {v}");

    // A synced row keeps the reference and no reason.
    let (s, v) = send(
        &c,
        Method::PUT,
        &format!("/releases/{revision}/sync/erp"),
        &ed,
        Some(json!({ "status": "synced", "erp_reference": format!("ERP-REF-{key}"), "reason": "ignored" })),
    )
    .await;
    assert!(s.is_success(), "synced: {s} {v}");
    let rows = v["sync"].as_array().cloned().unwrap_or_default();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["status"], json!("synced"));
    assert_eq!(rows[0]["erp_reference"], json!(format!("ERP-REF-{key}")));
    assert!(rows[0]["reason"].is_null(), "a synced row keeps no reason: {rows:?}");

    // Setting the same system again replaces the row.
    let (s, v) = send(
        &c,
        Method::PUT,
        &format!("/releases/{revision}/sync/erp"),
        &ed,
        Some(json!({ "status": "failed", "reason": format!("ERP said no {key}") })),
    )
    .await;
    assert!(s.is_success(), "failed: {s} {v}");
    let rows = v["sync"].as_array().cloned().unwrap_or_default();
    assert_eq!(rows.len(), 1, "one row per system: {rows:?}");
    assert_eq!(rows[0]["status"], json!("failed"));
    assert_eq!(rows[0]["reason"], json!(format!("ERP said no {key}")));
    assert!(rows[0]["erp_reference"].is_null(), "a failed row keeps no reference: {rows:?}");

    // Another organization's release is refused by its real id.
    if let Some(other) = other_org_token() {
        let other_proj = project(&c, &other, &key).await;
        let (other_it, _other_v) = item_with_version(&c, &other, &other_proj, "Other org").await;
        let other_rev = release_of(&c, &other, &other_it).await;
        let (s, v) = send(
            &c,
            Method::PUT,
            &format!("/releases/{other_rev}/sync/erp"),
            &ed,
            Some(json!({ "status": "pending" })),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "another organization's release: {s} {v}"
        );
    } else {
        eprintln!("PDM_E2E_OTHER_ORG_TOKEN not set; the cross-organization check is left out");
    }

    // The audit log names the sync status, with the previous status when there was one.
    let v = send(
        &c,
        Method::GET,
        &format!("/audit?since=0&limit=500"),
        &admin,
        None,
    )
    .await
    .1;
    let events = v["events"].as_array().cloned().unwrap_or_default();
    let last = events
        .iter()
        .rev()
        .find(|e| e["action"] == json!("release.sync_status_set"))
        .unwrap_or_else(|| panic!("release.sync_status_set in the audit: {v}"));
    assert_eq!(last["object_id"], json!(revision));
    assert_eq!(last["detail"]["system"], json!("erp"));
    assert_eq!(last["detail"]["status"], json!("failed"));
    assert_eq!(
        last["detail"]["previous_status"],
        json!("synced"),
        "the audit names the previous status: {last}"
    );
}

// ── The service account writes the fields an ERP owns ───────────────────────

#[tokio::test]
#[ignore]
async fn e2e_erp_writeback_service_token() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = Uuid::new_v4().to_string();
    set_gate(&c, false).await;
    let proj = project(&c, &admin, &key).await;
    let (item, _version) = item_with_version(&c, &admin, &proj, "Token write-back panel").await;
    let (_, ed) = user_with_role(&c, &key, "editor").await;
    let revision = release_of(&c, &ed, &item).await;
    let (_account, token) = service_account(&c, &key).await;

    // The token writes an `erp.*` property, and the editor reads it.
    let (s, v) = send(
        &c,
        Method::PUT,
        &format!("/items/{item}/properties/erp.cost_center"),
        &token,
        Some(json!({ "value": "CC-42", "value_type": "text" })),
    )
    .await;
    assert!(s.is_success(), "the token writes an erp.* property: {s} {v}");
    let (s, v) = send(&c, Method::GET, &format!("/items/{item}/properties"), &ed, None).await;
    assert!(s.is_success(), "read the properties: {s} {v}");
    let props = v["properties"].as_array().cloned().unwrap_or_default();
    assert!(
        props.iter().any(|p| p["prop_key"] == json!("erp.cost_center") && p["value"] == json!("CC-42")),
        "the property is on the item: {props:?}"
    );

    // A property it does not own is refused.
    let (s, v) = send(
        &c,
        Method::PUT,
        &format!("/items/{item}/properties/material"),
        &token,
        Some(json!({ "value": "steel", "value_type": "text" })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a non-erp property: {s} {v}");
    assert!(
        error_message(&v).contains("erp.* properties"),
        "the refusal names the rule: {v}"
    );
    let (s, v) = send(
        &c,
        Method::DELETE,
        &format!("/items/{item}/properties/material"),
        &token,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "deleting a non-erp property: {s} {v}");

    // The token deletes its own `erp.*` property.
    let (s, v) = send(
        &c,
        Method::DELETE,
        &format!("/items/{item}/properties/erp.cost_center"),
        &token,
        None,
    )
    .await;
    assert!(s.is_success(), "the token deletes its property: {s} {v}");

    // The token writes the item's external ID, and the feed carries it.
    let (s, v) = send(
        &c,
        Method::PUT,
        &format!("/items/{item}/external-ids/erp"),
        &token,
        Some(json!({ "external_id": format!("ERP-TOKEN-{key}") })),
    )
    .await;
    assert!(
        s.is_success(),
        "the token writes an external ID: {s} {v}"
    );
    let (s, v) = send(&c, Method::GET, &format!("/releases/{revision}"), &token, None).await;
    assert!(s.is_success(), "the feed entry: {s} {v}");
    assert_eq!(
        v["external_ids"],
        json!({ "erp": format!("ERP-TOKEN-{key}") }),
        "the feed carries the item's external IDs: {v}"
    );

    // The token writes the sync status of the release, and reads it back.
    let (s, v) = send(
        &c,
        Method::PUT,
        &format!("/releases/{revision}/sync/erp"),
        &token,
        Some(json!({ "status": "synced", "erp_reference": format!("ERP-TOKEN-REF-{key}") })),
    )
    .await;
    assert!(
        s.is_success(),
        "the token writes the sync status: {s} {v}"
    );
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/releases/{revision}/sync"),
        &token,
        None,
    )
    .await;
    assert!(s.is_success(), "read the sync: {s} {v}");
    let rows = v["sync"].as_array().cloned().unwrap_or_default();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["status"], json!("synced"));
    assert_eq!(rows[0]["erp_reference"], json!(format!("ERP-TOKEN-REF-{key}")));

    // Another organization's item and release are refused by their real ids.
    if let Some(other) = other_org_token() {
        let other_proj = project(&c, &other, &key).await;
        let (other_it, _other_v) = item_with_version(&c, &other, &other_proj, "Other org").await;
        let (s, _) = send(
            &c,
            Method::PUT,
            &format!("/items/{other_it}/external-ids/erp"),
            &token,
            Some(json!({ "external_id": format!("ERP-OTHER-{key}") })),
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND, "another organization's item: {s}");
        let other_rev = release_of(&c, &other, &other_it).await;
        let (s, _) = send(
            &c,
            Method::PUT,
            &format!("/releases/{other_rev}/sync/erp"),
            &token,
            Some(json!({ "status": "pending" })),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "another organization's release: {s}"
        );
    } else {
        eprintln!("PDM_E2E_OTHER_ORG_TOKEN not set; the cross-organization check is left out");
    }
}