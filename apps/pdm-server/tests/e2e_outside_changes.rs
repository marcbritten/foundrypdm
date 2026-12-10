//! End-to-end check that account changes reach an outside account at its next request
//! (crates/pdm-api/src/outside.rs, auth.rs and the handlers in routes.rs). No one signs in again
//! between the steps.
//!
//! Setup: projects A and B, each with one item and one version. The outside account is a member
//! of A only.
//!
//! 1. Downloads: the account gets A's version (200) and B's version (404). The audit log holds one
//!    `outside.download` by the account for A's version, with the route pattern in `detail`. It
//!    holds none for B's version.
//! 2. Removal: the membership ends. At the next request A's item and A's version answer 404, and A
//!    is not in `GET /projects`.
//! 3. Adding back: the membership returns, and A's item answers 200.
//! 4. Archive: archiving A gives 404 for A's item and hides A from `GET /projects`. Unarchiving A
//!    gives access back.
//! 5. Kind: as staff, the account may read `GET /users` and sees B's item. As outside again, the
//!    route is refused (403, "not available to outside accounts") and B's item answers 404.
//! 6. Logout: `POST /auth/logout` ends the account's API token, so `GET /me` answers 401.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE          (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN   (an admin of a fresh organization)
//!
//! Run against a disposable server, never one people use. It creates projects, items and an
//! outside account, and it changes that account's kind.
//!
//!   cargo test -p pdm-server --test e2e_outside_changes -- --ignored

mod common;

use common::*;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

#[tokio::test]
#[ignore]
async fn e2e_outside_account_changes_apply_at_the_next_request() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let key = uuid::Uuid::new_v4().to_string();
    let admin = admin_token();

    // Setup: projects A and B, each with one item and one version.
    let (s, v) = send(&c, Method::POST, "/projects", &admin, Some(json!({ "name": format!("outside-changes-a-{key}") }))).await;
    assert!(s.is_success(), "project A: {s} {v}");
    let a = v["project"]["id"].as_str().expect("project A id").to_string();
    let (s, v) = send(&c, Method::POST, "/projects", &admin, Some(json!({ "name": format!("outside-changes-b-{key}") }))).await;
    assert!(s.is_success(), "project B: {s} {v}");
    let b = v["project"]["id"].as_str().expect("project B id").to_string();
    let (a_item, a_version) = item_with_version(&c, &admin, &a, &format!("outside-changes-a-{key} part")).await;
    let (b_item, b_version) = item_with_version(&c, &admin, &b, &format!("outside-changes-b-{key} part")).await;

    let (outside_id, outside_token) = outside_user(&c, &key).await;
    let member = format!("/projects/{a}/members/{outside_id}");
    let (s, v) = send(&c, Method::PUT, &member, &admin, None).await;
    assert!(s.is_success(), "member of A: {s} {v}");
    assert_eq!(v["added"], json!(true), "the account was added to A");

    // Step 1: downloads, and the audit log that records them.
    let (s, _) = raw(&c, Method::GET, &format!("/versions/{a_version}/blob"), &outside_token, None).await;
    assert_eq!(s, StatusCode::OK, "member downloads A's version");
    let (s, _) = raw(&c, Method::GET, &format!("/versions/{b_version}/blob"), &outside_token, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "non-member asks for B's version");

    let (s, v) = send(&c, Method::GET, &format!("/audit?item={a_version}&limit=200"), &admin, None).await;
    assert!(s.is_success(), "audit for A's version: {s} {v}");
    let a_downloads: Vec<&Value> = v["events"]
        .as_array()
        .expect("audit events")
        .iter()
        .filter(|e| e["action"] == "outside.download" && e["actor_id"] == outside_id.as_str())
        .collect();
    assert_eq!(a_downloads.len(), 1, "one outside.download for A's version: {a_downloads:?}");
    assert_eq!(a_downloads[0]["object_id"], a_version.as_str(), "the download names A's version");
    assert_eq!(
        a_downloads[0]["detail"]["route"],
        "/versions/{version_id}/blob",
        "the download records the route pattern"
    );

    let (s, v) = send(&c, Method::GET, &format!("/audit?item={b_version}&limit=200"), &admin, None).await;
    assert!(s.is_success(), "audit for B's version: {s} {v}");
    let b_downloads: Vec<&Value> = v["events"]
        .as_array()
        .expect("audit events")
        .iter()
        .filter(|e| e["action"] == "outside.download" && e["actor_id"] == outside_id.as_str())
        .collect();
    assert!(b_downloads.is_empty(), "no outside.download for B's version: {b_downloads:?}");

    // Step 2: removal applies at the next request.
    let (s, v) = send(&c, Method::DELETE, &member, &admin, None).await;
    assert!(s.is_success(), "remove from A: {s} {v}");
    assert_eq!(v["removed"], json!(true), "the account was removed from A");
    let (s, _) = raw(&c, Method::GET, &format!("/items/{a_item}"), &outside_token, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "removed account asks for A's item");
    let (s, _) = raw(&c, Method::GET, &format!("/versions/{a_version}/blob"), &outside_token, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "removed account asks for A's version blob");
    let (s, text) = raw(&c, Method::GET, "/projects", &outside_token, None).await;
    assert!(s.is_success(), "GET /projects: {s}");
    assert!(!text.contains(&a), "removed account still lists project A");

    // Step 3: adding back applies at the next request.
    let (s, v) = send(&c, Method::PUT, &member, &admin, None).await;
    assert!(s.is_success(), "add to A again: {s} {v}");
    let (s, _) = raw(&c, Method::GET, &format!("/items/{a_item}"), &outside_token, None).await;
    assert_eq!(s, StatusCode::OK, "added account sees A's item again");

    // Step 4: archive hides A, and unarchive gives it back.
    let (s, v) = send(&c, Method::PATCH, &format!("/projects/{a}/archive"), &admin, None).await;
    assert!(s.is_success(), "archive A: {s} {v}");
    let (s, _) = raw(&c, Method::GET, &format!("/items/{a_item}"), &outside_token, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "account asks for the item of archived A");
    let (s, text) = raw(&c, Method::GET, "/projects", &outside_token, None).await;
    assert!(s.is_success(), "GET /projects: {s}");
    assert!(!text.contains(&a), "account still lists archived project A");

    let (s, v) = send(&c, Method::PATCH, &format!("/projects/{a}/unarchive"), &admin, None).await;
    assert!(s.is_success(), "unarchive A: {s} {v}");
    let (s, _) = raw(&c, Method::GET, &format!("/items/{a_item}"), &outside_token, None).await;
    assert_eq!(s, StatusCode::OK, "account sees A's item after unarchive");

    // Step 5: kind. Staff may read `GET /users` and see B. Outside refuses it again.
    let kind = format!("/users/{outside_id}/kind");
    let (s, v) = send(&c, Method::PUT, &kind, &admin, Some(json!({ "kind": "staff" }))).await;
    assert!(s.is_success(), "make staff: {s} {v}");
    let (s, _) = raw(&c, Method::GET, "/users", &outside_token, None).await;
    assert_eq!(s, StatusCode::OK, "staff account reads GET /users");
    let (s, _) = raw(&c, Method::GET, &format!("/items/{b_item}"), &outside_token, None).await;
    assert_eq!(s, StatusCode::OK, "staff account sees B's item");

    let (s, v) = send(&c, Method::PUT, &kind, &admin, Some(json!({ "kind": "outside" }))).await;
    assert!(s.is_success(), "make outside again: {s} {v}");
    let (s, text) = raw(&c, Method::GET, "/users", &outside_token, None).await;
    let msg = error_message(&serde_json::from_str(&text).unwrap_or(Value::Null));
    assert_eq!(s, StatusCode::FORBIDDEN, "outside account reads GET /users");
    assert!(msg.contains("not available to outside accounts"), "refusal text: {msg:?}");
    let (s, _) = raw(&c, Method::GET, &format!("/items/{b_item}"), &outside_token, None).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "outside account asks for B's item");

    // Step 6: logout ends the API token the account used.
    let (s, _) = raw(&c, Method::GET, "/me", &outside_token, None).await;
    assert_eq!(s, StatusCode::OK, "account is signed in before logout");
    let (s, _) = raw(&c, Method::POST, "/auth/logout", &outside_token, None).await;
    assert_eq!(s, StatusCode::OK, "logout");
    let (s, _) = raw(&c, Method::GET, "/me", &outside_token, None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "the logged out token is refused");

    eprintln!("outside changes: 6 steps passed for project A {a} and project B {b}");
}
