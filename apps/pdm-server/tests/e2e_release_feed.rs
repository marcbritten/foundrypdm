//! End-to-end check of the release feed and the service accounts (issue #156, parts 1 and 4).
//!
//! The feed is the record an ERP reads: every release of the organization in release order,
//! with a cursor so a consumer loses no release. A service account's token reads the feed and
//! the released files, and nothing else: it cannot check out, check in, release or write.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE   (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!
//! Run against a disposable server, never one people use: it turns the organization's release
//! approval on and off (and back off) and creates users, a project, items and revisions.
//! The tests of this file share the organization, so run them one at a time
//! (`--test-threads=1`).

mod common;

use common::{admin_token, client, enabled, item_with_version, send, user_with_role};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use uuid::Uuid;

async fn project(c: &Client, token: &str, key: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/projects",
        token,
        Some(json!({ "name": format!("feed-{key}") })),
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

/// A service account and its first token: (account id, token value).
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

/// The feed entries whose item is `item`, in feed order.
async fn feed_for(c: &Client, token: &str, item: &str) -> Vec<Value> {
    let (s, v) = send(c, Method::GET, "/releases?limit=500", token, None).await;
    assert!(s.is_success(), "feed: {s} {v}");
    v["releases"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r["item_id"] == json!(item))
        .collect()
}

/// The entry of one release in the feed.
async fn feed_entry(c: &Client, token: &str, revision: &str) -> Value {
    let (s, v) = send(c, Method::GET, &format!("/releases/{revision}"), token, None).await;
    assert!(s.is_success(), "feed entry {revision}: {s} {v}");
    v
}

// ── The service account and what its token may reach ───────────────────────

#[tokio::test]
#[ignore]
async fn e2e_service_account_reads_the_feed_and_nothing_else() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = Uuid::new_v4().to_string();
    set_gate(&c, false).await;
    let proj = project(&c, &admin, &key).await;
    let (item, version) = item_with_version(&c, &admin, &proj, "Feed panel").await;
    let (ed_id, ed) = user_with_role(&c, &key, "editor").await;

    // The item as its page reports it, and a direct release of it.
    let (_, detail) = send(&c, Method::GET, &format!("/items/{item}"), &ed, None).await;
    let sha256 = detail["versions"][0]["sha256"]
        .as_str()
        .expect("sha256")
        .to_string();
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/release"),
        &ed,
        Some(json!({ "note": "first feed release" })),
    )
    .await;
    assert!(s.is_success(), "release: {s} {v}");
    let revision = v["revision"]["id"].as_str().expect("revision id").to_string();
    let label = v["revision"]["label"].as_str().expect("label").to_string();

    // The service account: one name per organization, an admin only.
    let (account, token) = service_account(&c, &key).await;
    let (s, v) = send(
        &c,
        Method::POST,
        "/service-accounts",
        &admin,
        Some(json!({ "name": format!("erp-{key}") })),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "duplicate name: {s} {v}");
    let (_, viewer) = user_with_role(&c, &key, "viewer").await;
    let (s, v) = send(
        &c,
        Method::POST,
        "/service-accounts",
        &viewer,
        Some(json!({ "name": format!("erp-{key}-2") })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "viewer creates an account: {s} {v}");
    assert!(
        common::error_message(&v).contains("admin role or above"),
        "viewer refusal: {v}"
    );
    let (s, v) = send(
        &c,
        Method::POST,
        "/service-accounts",
        &admin,
        Some(json!({ "name": "   " })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "a blank name: {s} {v}");

    // The token list shows the token, never its hash or value.
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/service-accounts/{account}/tokens"),
        &admin,
        None,
    )
    .await;
    assert!(s.is_success(), "list tokens: {s} {v}");
    let tokens = v["tokens"].as_array().cloned().unwrap_or_default();
    assert_eq!(tokens.len(), 1, "{tokens:?}");
    assert_eq!(tokens[0]["scopes"], json!("releases.read files.read"));
    assert!(tokens[0].get("token_hash").is_none(), "no hash: {tokens:?}");

    // The feed, with the service token: the release, in full.
    let (s, v) = send(&c, Method::GET, "/releases", &token, None).await;
    assert!(s.is_success(), "feed with the service token: {s} {v}");
    let entries = v["releases"].as_array().cloned().unwrap_or_default();
    let entry = entries
        .iter()
        .find(|r| r["id"] == json!(revision))
        .cloned()
        .unwrap_or_else(|| panic!("the release is in the feed: {entries:?}"));
    assert_eq!(entry["item_id"], detail["item"]["id"]);
    assert_eq!(entry["part_number"], detail["item"]["part_number"]);
    assert_eq!(entry["label"], json!(label));
    assert_eq!(entry["kind"], json!("production"));
    assert_eq!(entry["state"], json!("current"));
    assert_eq!(entry["note"], json!("first feed release"));
    assert_eq!(entry["version"]["id"], json!(version));
    assert_eq!(entry["version"]["sha256"], json!(sha256));
    assert_eq!(
        entry["download_url"],
        json!(format!("/versions/{version}/blob"))
    );
    let snapshot = entry["snapshot"].clone();
    assert_eq!(
        snapshot["part_number"],
        detail["item"]["part_number"],
        "{snapshot}"
    );
    assert_eq!(snapshot["description"], json!("Feed panel"), "{snapshot}");
    // Released by the editor; nothing approved it.
    assert_eq!(entry["released_by"]["id"], json!(ed_id));
    assert!(
        entry["approved_by"].is_null(),
        "a direct release has no approver: {entry}"
    );

    // The same entry on its own; a foreign id and a broken cursor are refused.
    let one = feed_entry(&c, &token, &revision).await;
    assert_eq!(one["id"], entry["id"]);
    assert_eq!(one["label"], entry["label"]);
    let (s, _) = send(
        &c,
        Method::GET,
        &format!("/releases/{}", Uuid::new_v4()),
        &token,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "a foreign release id");
    let (s, v) = send(&c, Method::GET, "/releases?since=not-a-cursor", &token, None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "a broken cursor: {s} {v}");

    // The released file downloads with the service token, the bytes and all.
    let r = c
        .get(format!(
            "{}{}",
            common::base(),
            entry["download_url"].as_str().expect("url")
        ))
        .bearer_auth(&token)
        .send()
        .await
        .expect("download");
    assert_eq!(r.status(), StatusCode::OK, "download the released file");
    let bytes = r.bytes().await.expect("bytes");
    assert_eq!(
        bytes.as_ref(),
        format!("sweep test {item}").as_bytes(),
        "the released bytes"
    );

    // An unreleased version does not download: the token reads released files only.
    let (_other, other_version) = item_with_version(&c, &admin, &proj, "Unreleased panel").await;
    let (s, _) = send(
        &c,
        Method::GET,
        &format!("/versions/{other_version}/blob"),
        &token,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "an unreleased version: {s}");

    // What the token cannot do: everything else is closed to it.
    for (m, path) in [
        (Method::GET, "/items".to_string()),
        (Method::GET, format!("/items/{item}")),
        (Method::POST, format!("/items/{item}/release")),
        (Method::POST, format!("/items/{item}/checkout")),
        (Method::POST, format!("/items/{item}/checkin")),
        (Method::PUT, format!("/items/{item}/properties/material")),
        (Method::GET, "/service-accounts".to_string()),
        (Method::GET, format!("/projects/{proj}/items")),
    ] {
        let body = if m == Method::PUT {
            Some(json!({ "value": "steel", "value_type": "text" }))
        } else {
            Some(json!({}))
        };
        let (s, v) = send(&c, m.clone(), &path, &token, body).await;
        assert_eq!(
            s,
            StatusCode::FORBIDDEN,
            "{m} {path} is closed to the service token: {s} {v}"
        );
        let msg = common::error_message(&v);
        assert!(
            msg.contains("tokens without the full scope") || msg.contains("role or above"),
            "{m} {path} refusal: {v}"
        );
    }

    // A full token (a user's) reads the feed too.
    let (s, _) = send(&c, Method::GET, "/releases", &ed, None).await;
    assert!(s.is_success(), "a user reads the feed: {s}");

    // Revoking the token ends it at once; deleting the account takes its tokens with it.
    let token_id = tokens[0]["id"].as_str().expect("token id").to_string();
    let (s, _) = send(
        &c,
        Method::DELETE,
        &format!("/service-accounts/{account}/tokens/{token_id}"),
        &admin,
        None,
    )
    .await;
    assert!(s.is_success(), "revoke: {s}");
    let (s, _) = send(&c, Method::GET, "/releases", &token, None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "the revoked token: {s}");
    let (s, _) = send(
        &c,
        Method::DELETE,
        &format!("/service-accounts/{account}/tokens/{token_id}"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "revoking twice: {s}");
    let (s, _) = send(
        &c,
        Method::DELETE,
        &format!("/service-accounts/{account}"),
        &admin,
        None,
    )
    .await;
    assert!(s.is_success(), "delete account: {s}");
    let (s, _) = send(
        &c,
        Method::GET,
        &format!("/service-accounts/{account}/tokens"),
        &admin,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "the gone account: {s}");
}

// ── States and paging ──────────────────────────────────────────────────────

#[tokio::test]
#[ignore]
async fn e2e_feed_states_and_paging() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = Uuid::new_v4().to_string();
    set_gate(&c, false).await;
    let proj = project(&c, &admin, &key).await;
    let (item, _v1) = item_with_version(&c, &admin, &proj, "States panel").await;
    let (_, ed) = user_with_role(&c, &key, "editor").await;

    // The first release, then a newer version and its release.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/release"),
        &ed,
        Some(json!({})),
    )
    .await;
    assert!(s.is_success(), "first release: {s} {v}");
    let first = v["revision"]["id"].clone();
    let (s, _) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        &ed,
        Some(json!({ "workstation": "e2e" })),
    )
    .await;
    assert!(s.is_success(), "checkout v2: {s}");
    let (s, blob) = common::upload(&c, &ed, b"second version".to_vec()).await;
    assert!(s.is_success(), "upload v2: {s} {blob}");
    let (_, detail) = send(&c, Method::GET, &format!("/items/{item}"), &ed, None).await;
    let v1_seq = detail["versions"][0]["seq"].clone();
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/checkin"),
        &ed,
        Some(json!({
            "sha256": blob["blob"]["sha256"],
            "filename": format!("part-{item}-2.step"),
            "base_version": v1_seq,
        })),
    )
    .await;
    assert!(s.is_success(), "checkin v2: {s} {v}");
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/release"),
        &ed,
        Some(json!({})),
    )
    .await;
    assert!(s.is_success(), "second release: {s} {v}");
    let second = v["revision"]["id"].clone();
    assert_ne!(first, second);

    // The newest release is current, the older one superseded by its label.
    let entries = feed_for(&c, &admin, &item).await;
    assert_eq!(entries.len(), 2, "{entries:?}");
    let by_id = |id: &Value| {
        entries
            .iter()
            .find(|r| r["id"] == *id)
            .cloned()
            .unwrap_or_else(|| panic!("{} is in the feed", id))
    };
    assert_eq!(by_id(&first)["state"], json!("superseded"));
    assert_eq!(by_id(&second)["state"], json!("current"));
    // Feed order is release order: the first release comes first.
    assert_eq!(
        entries[0]["id"], first,
        "the feed is in release order: {entries:?}"
    );

    // Paging with the cursor: every entry once, in order, and the end says so.
    let (s, full) = send(&c, Method::GET, "/releases?limit=500", &admin, None).await;
    assert!(s.is_success(), "full feed: {s}");
    let all = full["releases"].as_array().cloned().unwrap_or_default();
    assert!(full["next_cursor"].is_null(), "the whole feed fits one page");
    let mut cursor: Option<String> = None;
    let mut paged: Vec<Value> = Vec::new();
    for _ in 0..100 {
        let mut path = "/releases?limit=2".to_string();
        if let Some(c) = &cursor {
            path.push_str(&format!("&since={c}"));
        }
        let (s, v) = send(&c, Method::GET, &path, &admin, None).await;
        assert!(s.is_success(), "page: {s} {v}");
        paged.extend(v["releases"].as_array().cloned().unwrap_or_default());
        match v["next_cursor"].as_str() {
            Some(next) => cursor = Some(next.to_string()),
            None => break,
        }
    }
    assert_eq!(
        paged.iter().map(|r| r["id"].clone()).collect::<Vec<_>>(),
        all.iter().map(|r| r["id"].clone()).collect::<Vec<_>>(),
        "paging loses no release and repeats none"
    );

    // A preliminary release of another item carries its kind.
    let (pre_item, _) = item_with_version(&c, &admin, &proj, "Preliminary panel").await;
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{pre_item}/release"),
        &ed,
        Some(json!({ "kind": "preliminary" })),
    )
    .await;
    assert!(s.is_success(), "preliminary release: {s} {v}");
    let pre_entry = feed_entry(&c, &admin, v["revision"]["id"].as_str().expect("revision")).await;
    assert_eq!(pre_entry["kind"], json!("preliminary"));
    assert_eq!(pre_entry["state"], json!("current"));

    // An obsolete item's releases are obsolete.
    let (s, _) = send(
        &c,
        Method::PATCH,
        &format!("/items/{item}/lifecycle"),
        &ed,
        Some(json!({ "state": "obsolete" })),
    )
    .await;
    assert!(s.is_success(), "obsolete: {s}");
    let entries = feed_for(&c, &admin, &item).await;
    assert!(
        entries.iter().all(|r| r["state"] == json!("obsolete")),
        "obsolete item: {entries:?}"
    );
}

// ── The approved release ───────────────────────────────────────────────────

#[tokio::test]
#[ignore]
async fn e2e_feed_approved_release() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = Uuid::new_v4().to_string();
    set_gate(&c, true).await;
    let proj = project(&c, &admin, &key).await;
    let (item, _version) = item_with_version(&c, &admin, &proj, "Approved panel").await;
    let (_, ed) = user_with_role(&c, &key, "editor").await;
    let (s, _) = send(
        &c,
        Method::PUT,
        &format!("/items/{item}/properties/material"),
        &ed,
        Some(json!({ "value": "oak", "value_type": "text" })),
    )
    .await;
    assert!(s.is_success(), "set material: {s}");

    // The admin's own id, to check the entry names the approver.
    let (s, me) = send(&c, Method::GET, "/me", &admin, None).await;
    assert!(s.is_success(), "me: {s}");
    let admin_id = me["user"]["id"].as_str().expect("user id").to_string();

    // The editor asks for the release; the admin approves it.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/release"),
        &ed,
        Some(json!({ "note": "please release" })),
    )
    .await;
    assert!(
        s.is_success() && v["status"] == json!("pending_approval"),
        "gated release: {s} {v}"
    );
    let request = v["approval_request"]["id"]
        .as_str()
        .expect("request id")
        .to_string();
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/approvals/{request}/decide"),
        &admin,
        Some(json!({ "decision": "approve" })),
    )
    .await;
    assert!(s.is_success(), "approve: {s} {v}");
    let revision = v["revision"]["id"].as_str().expect("revision id").to_string();

    // The feed entry says who approved it, and keeps the values it released.
    let entry = feed_entry(&c, &admin, &revision).await;
    assert_eq!(entry["state"], json!("current"));
    assert_eq!(entry["note"], json!("please release"));
    assert_eq!(
        entry["approved_by"]["id"],
        json!(admin_id),
        "the approval is named: {entry}"
    );
    // The approver made the release, so the two names match.
    assert_eq!(entry["released_by"]["id"], entry["approved_by"]["id"]);
    let snapshot = entry["snapshot"].clone();
    assert_eq!(
        snapshot["properties"],
        json!([
            { "key": "material", "value_type": "text", "value": "oak" },
        ]),
        "the release keeps the values it released: {snapshot}"
    );

    // A change after the release does not move the frozen values.
    let (s, _) = send(
        &c,
        Method::PUT,
        &format!("/items/{item}/properties/material"),
        &ed,
        Some(json!({ "value": "ash", "value_type": "text" })),
    )
    .await;
    assert!(s.is_success(), "change material: {s}");
    let after = feed_entry(&c, &admin, &revision).await;
    assert_eq!(after["snapshot"], snapshot, "the snapshot does not move");

    set_gate(&c, false).await;
}