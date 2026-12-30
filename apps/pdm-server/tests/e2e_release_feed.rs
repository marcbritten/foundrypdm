//! End-to-end check of the release feed and the service accounts (issue #156, parts 1 and 4).
//!
//! The feed is the record an ERP reads: every release of the organization in release order,
//! with a cursor so a consumer loses no release. A service account's token reads the feed and
//! the released files, and writes the fields an ERP owns (`erp.*` properties, the items'
//! external IDs and the sync status of each release, issue #156 part 3). It cannot check out,
//! check in or release: those routes need an editor user.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE   (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!   PDM_E2E_OTHER_ORG_TOKEN  (optional: an editor of a second organization; the
//!   cross-organization check is left out without it)
//!
//! The feed list holds back releases newer than the server's safety window
//! (`PDM_FEED_HOLD_BACK_SECS`, 30 s by default), so a just-made release can take a moment to
//! appear: the tests wait for the entries they expect (`feed_for`, `whole_feed_with`).
//! Single-entry reads (`GET /releases/{id}`) are never held back.
//!
//! The BOM summary (`e2e_feed_bom_summary`) checks the `bom` key of an assembly release in the
//! entry and in the list. The check is a separate test, as the other checks of this file are.
//!
//! Run against a disposable server, never one people use: it turns the organization's release
//! approval on and off (and back off) and creates users, a project, items and revisions.
//! The tests of this file share the organization, so run them one at a time
//! (`--test-threads=1`).

mod common;

use common::{admin_token, client, enabled, item_with_version, send, upload, user_with_role};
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

/// The feed entries whose item is `item`, in feed order, waiting until `expect` of them show:
/// the list holds back releases newer than the safety window (`PDM_FEED_HOLD_BACK_SECS`), so a
/// just-made release can take a moment to appear.
async fn feed_for(c: &Client, token: &str, item: &str, expect: usize) -> Vec<Value> {
    for _ in 0..60 {
        let (s, v) = send(c, Method::GET, "/releases?limit=500", token, None).await;
        assert!(s.is_success(), "feed: {s} {v}");
        let entries: Vec<Value> = v["releases"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r["item_id"] == json!(item))
            .collect();
        if entries.len() >= expect {
            return entries;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    panic!("fewer than {expect} feed entries for {item} after 60 s");
}

/// The whole feed (`limit=500`), waiting until `revision` shows in it: the list holds back
/// releases newer than the safety window (`PDM_FEED_HOLD_BACK_SECS`), so a just-made release
/// can take a moment to appear.
async fn whole_feed_with(c: &Client, token: &str, revision: &str) -> Vec<Value> {
    for _ in 0..60 {
        let (s, v) = send(c, Method::GET, "/releases?limit=500", token, None).await;
        assert!(s.is_success(), "feed: {s} {v}");
        let entries = v["releases"].as_array().cloned().unwrap_or_default();
        if entries.iter().any(|r| r["id"] == json!(revision)) {
            return entries;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    panic!("the release {revision} is not in the feed after 60 s");
}

/// The token of a second organization's editor, for the cross-organization checks. `None` when
/// `PDM_E2E_OTHER_ORG_TOKEN` is not set: those checks are then left out.
fn other_org_token() -> Option<String> {
    std::env::var("PDM_E2E_OTHER_ORG_TOKEN")
        .ok()
        .filter(|t| !t.is_empty())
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
    assert_eq!(tokens[0]["scopes"], json!("releases.read files.read erp.write"));
    assert!(tokens[0].get("token_hash").is_none(), "no hash: {tokens:?}");

    // The feed, with the service token: the release, in full. The list waits for the release:
    // it holds back releases newer than the safety window.
    let entries = whole_feed_with(&c, &token, &revision).await;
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

    // The same entry on its own; an unknown id and a broken cursor are refused.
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
    assert_eq!(s, StatusCode::NOT_FOUND, "an unknown release id");
    let (s, v) = send(&c, Method::GET, "/releases?since=not-a-cursor", &token, None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "a broken cursor: {s} {v}");

    // Another organization's release is refused by its real id, and stays out of this feed.
    if let Some(other) = other_org_token() {
        let (s, v) = send(
            &c,
            Method::POST,
            "/projects",
            &other,
            Some(json!({ "name": format!("feed-other-{key}") })),
        )
        .await;
        assert!(s.is_success(), "other organization's project: {s} {v}");
        let other_proj = v["project"]["id"].as_str().expect("project id").to_string();
        let (other_item, _other_version) =
            item_with_version(&c, &other, &other_proj, "Other organization panel").await;
        let (s, v) = send(
            &c,
            Method::POST,
            &format!("/items/{other_item}/release"),
            &other,
            Some(json!({ "note": "another organization" })),
        )
        .await;
        assert!(s.is_success(), "other organization's release: {s} {v}");
        let other_revision = v["revision"]["id"]
            .as_str()
            .expect("other revision id")
            .to_string();
        let (s, v) = send(
            &c,
            Method::GET,
            &format!("/releases/{other_revision}"),
            &token,
            None,
        )
        .await;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "another organization's release by its real id: {s} {v}"
        );
        let all = whole_feed_with(&c, &token, &revision).await;
        assert!(
            all.iter().all(|r| r["id"] != json!(other_revision)),
            "the other organization's release is not in this feed"
        );
    } else {
        eprintln!("PDM_E2E_OTHER_ORG_TOKEN not set; the cross-organization check is left out");
    }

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
            msg.contains("tokens without the full scope")
                || msg.contains("role or above")
                // The token carries `erp.write`, so it passes the scope gate; the handler then
                // refuses the key it does not own (issue #156 part 3).
                || msg.contains("erp.* properties"),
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
    let entries = feed_for(&c, &admin, &item, 2).await;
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
    assert_eq!(full["has_more"], json!(false), "the whole feed fits one page");
    let end = full["next_cursor"].as_str().expect("the last page still gives a cursor").to_string();
    // Resuming from the end gives an empty page that keeps the same cursor.
    let (s, tail) =
        send(&c, Method::GET, &format!("/releases?since={end}"), &admin, None).await;
    assert!(s.is_success(), "tail page: {s} {tail}");
    assert_eq!(tail["releases"], json!([]), "nothing after the end: {tail}");
    assert_eq!(tail["next_cursor"].as_str(), Some(end.as_str()), "an empty page keeps the cursor");
    assert_eq!(tail["has_more"], json!(false));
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
        cursor = v["next_cursor"].as_str().map(str::to_string);
        if v["has_more"] != json!(true) {
            break;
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
    let entries = feed_for(&c, &admin, &item, 2).await;
    assert!(
        entries.iter().all(|r| r["state"] == json!("obsolete")),
        "obsolete item: {entries:?}"
    );
}

// ── A preliminary release does not supersede a production release ───────────

#[tokio::test]
#[ignore]
async fn e2e_feed_preliminary_does_not_supersede_production() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = Uuid::new_v4().to_string();
    set_gate(&c, false).await;
    let proj = project(&c, &admin, &key).await;
    let (item, _v1) = item_with_version(&c, &admin, &proj, "Kinds panel").await;
    let (_, ed) = user_with_role(&c, &key, "editor").await;

    // The production release of v1 (label A), then a new version and its preliminary release
    // (label P1).
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/release"),
        &ed,
        Some(json!({})),
    )
    .await;
    assert!(s.is_success(), "production release: {s} {v}");
    let prod = v["revision"]["id"].as_str().expect("revision id").to_string();
    assert_eq!(v["revision"]["label"], json!("A"), "the first production label");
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
        Some(json!({ "kind": "preliminary" })),
    )
    .await;
    assert!(s.is_success(), "preliminary release: {s} {v}");
    let pre = v["revision"]["id"].as_str().expect("revision id").to_string();
    assert_eq!(v["revision"]["label"], json!("P1"), "the first preliminary label");

    // The preliminary release does not supersede the production release: each release is
    // current within its own kind. The single-entry reads never wait for the safety window.
    let prod_entry = feed_entry(&c, &admin, &prod).await;
    assert_eq!(
        prod_entry["state"],
        json!("current"),
        "A is still the current production release: {prod_entry}"
    );
    let pre_entry = feed_entry(&c, &admin, &pre).await;
    assert_eq!(pre_entry["state"], json!("current"));

    // A newer production release supersedes the first one, within its kind; the preliminary
    // release keeps its own state.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{item}/release"),
        &ed,
        Some(json!({ "kind": "production" })),
    )
    .await;
    assert!(s.is_success(), "second production release: {s} {v}");
    let prod2 = v["revision"]["id"].as_str().expect("revision id").to_string();
    assert_eq!(v["revision"]["label"], json!("B"), "the second production label");
    let prod_entry = feed_entry(&c, &admin, &prod).await;
    assert_eq!(prod_entry["state"], json!("superseded"));
    let prod2_entry = feed_entry(&c, &admin, &prod2).await;
    assert_eq!(prod2_entry["state"], json!("current"));
    let pre_entry = feed_entry(&c, &admin, &pre).await;
    assert_eq!(
        pre_entry["state"],
        json!("current"),
        "B does not supersede P1: {pre_entry}"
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

/// The BOM summary of a release: an assembly with one reference has `bom.parts` 1 in the entry and
/// in the list, with the source and the URL of its lines.
#[tokio::test]
#[ignore]
async fn e2e_feed_bom_summary() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = Uuid::new_v4().to_string();
    set_gate(&c, false).await;
    let proj = project(&c, &admin, &key).await;
    let (_child, child_version) = item_with_version(&c, &admin, &proj, "BOM summary child").await;

    // The assembly: one new item, checked in with one reference to the child version.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/projects/{proj}/items"),
        &admin,
        Some(json!({ "description": "BOM summary assembly", "classification": "BE" })),
    )
    .await;
    assert!(s.is_success(), "create assembly: {s} {v}");
    let asm = v["item"]["id"].as_str().expect("item id").to_string();
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{asm}/checkout"),
        &admin,
        Some(json!({ "workstation": "e2e-feed" })),
    )
    .await;
    assert!(s.is_success(), "checkout assembly: {s} {v}");
    let (s, blob) = upload(&c, &admin, format!("bom summary {asm}").into_bytes()).await;
    assert!(s.is_success(), "upload for the assembly: {s} {blob}");
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{asm}/checkin"),
        &admin,
        Some(json!({
            "sha256": blob["blob"]["sha256"],
            "filename": "bom-summary.solvecraft",
            "workstation": "e2e-feed",
            "references": [{ "version_id": child_version, "occurrences": 1, "kind": "model" }],
        })),
    )
    .await;
    assert!(s.is_success(), "check in the assembly: {s} {v}");
    let _ = send(
        &c,
        Method::DELETE,
        &format!("/items/{asm}/checkout"),
        &admin,
        None,
    )
    .await;

    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/items/{asm}/release"),
        &admin,
        Some(json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "release the assembly: {s} {v}");
    let revision = v["revision"]["id"].as_str().expect("revision id").to_string();
    let url = format!("/releases/{revision}/bom");

    let entry = feed_entry(&c, &admin, &revision).await;
    assert_eq!(entry["bom"]["parts"], json!(1), "{entry}");
    assert_eq!(entry["bom"]["source"], json!("release"), "{entry}");
    assert_eq!(entry["bom"]["url"], json!(url), "{entry}");

    let listed = whole_feed_with(&c, &admin, &revision).await;
    let row = listed
        .into_iter()
        .find(|r| r["id"] == json!(revision))
        .expect("the release is in the list");
    assert_eq!(row["bom"]["parts"], json!(1), "{row}");
    assert_eq!(row["bom"]["source"], json!("release"), "{row}");
    assert_eq!(row["bom"]["url"], json!(url), "{row}");

    set_gate(&c, false).await;
}