//! End-to-end check of the released parents of an item (`GET /items/{id}/where-used`, the
//! `released_parents` list): the releases whose version pins a version of the item.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE   (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!
//! Run against a disposable server, never one people use: it creates users, a project and items.
//!
//! Checks:
//!   1. A parent v1 uses the child v1 as a model, twice. Both are released for production. The
//!      child's list has one row: the parent's release, the pinned version and no newer release.
//!   2. A preliminary release of the child v2 sets no newer release. A production release does.
//!   3. The parent v2 uses the child v2 and is released. The v1 row is superseded and comes last,
//!      and the v2 row is current and comes first.
//!   4. `GET /capabilities` lists `where_used_releases`.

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

/// Send a request. Returns the status and the JSON body (`Null` when there is none).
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
        Some(json!({ "email": format!("wur-{role}-{key}@test.invalid"), "role": role })),
    )
    .await;
    assert!(s.is_success(), "create {role}: {s}");
    let id = v["user"]["id"].as_str().expect("user id").to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/users/{id}/tokens"),
        &admin_token(),
        Some(json!({ "name": "e2e-where-used-releases" })),
    )
    .await;
    assert!(s.is_success(), "token for {role}: {s}");
    v["token"].as_str().expect("token").to_string()
}

/// Check in a DXF with the given references as a new version. `base` is the head seq that a
/// second version names. `design` makes it a design change. Returns the version id.
async fn check_in(
    c: &Client,
    token: &str,
    item: &str,
    base: Option<i64>,
    design: bool,
    references: Value,
) -> String {
    let (s, _) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        token,
        Some(json!({ "workstation": "e2e" })),
    )
    .await;
    assert!(s.is_success(), "checkout: {s}");
    // Each check-in has its own bytes, so no two versions share a blob.
    let dxf = format!(
        "999\n{}\n0\nSECTION\n2\nENTITIES\n0\nLINE\n8\n0\n10\n0\n20\n0\n11\n100\n21\n0\n0\nENDSEC\n0\nEOF\n",
        uuid::Uuid::new_v4()
    );
    let r = c
        .put(format!("{}/blobs", self::base()))
        .bearer_auth(token)
        .header("Content-Type", "application/octet-stream")
        .body(dxf.into_bytes())
        .send()
        .await
        .expect("PUT /blobs");
    assert!(r.status().is_success(), "upload: {}", r.status());
    let blob: Value = r.json().await.expect("blob");
    let mut body = json!({
        "sha256": blob["blob"]["sha256"],
        "filename": format!("released-parent-{item}.dxf"),
        "base_version": base,
        "new_version": design,
    });
    if !references.is_null() {
        body["references"] = references;
    }
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkin"),
        token,
        Some(body),
    )
    .await;
    assert!(s.is_success(), "checkin: {s} {v}");
    let _ = send(
        c,
        Method::DELETE,
        &format!("/items/{item}/checkout"),
        token,
        None,
    )
    .await;
    v["version"]["id"].as_str().expect("version id").to_string()
}

/// Releases the head of `item` and expects 200. Returns the whole answer.
async fn release_ok(c: &Client, token: &str, item: &str, body: Value) -> Value {
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/release"),
        token,
        Some(body),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "release {item}: {s} {v}");
    v
}

/// The released parents of `item`, as a viewer reads them.
async fn released_parents(c: &Client, token: &str, item: &str) -> Vec<Value> {
    let (s, v) = send(
        c,
        Method::GET,
        &format!("/items/{item}/where-used"),
        token,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v["where_used"]["released_parents"]
        .as_array()
        .expect("released_parents array")
        .clone()
}

#[tokio::test]
#[ignore]
async fn e2e_where_used_releases_lists_the_released_parents_of_an_item() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = uuid::Uuid::new_v4().to_string();
    let ed = user_with_role(&c, &key, "editor").await;
    let viewer = user_with_role(&c, &key, "viewer").await;
    let (s, v) = send(
        &c,
        Method::POST,
        "/projects",
        &ed,
        Some(json!({ "name": format!("where-used-releases-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s}");
    let project = v["project"]["id"].as_str().expect("project").to_string();
    let mut items = Vec::new();
    for name in ["child", "parent"] {
        let (s, v) = send(
            &c,
            Method::POST,
            &format!("/projects/{project}/items"),
            &ed,
            Some(json!({ "description": format!("released parents {name}") })),
        )
        .await;
        assert!(s.is_success(), "create item: {s}");
        items.push(v["item"]["id"].as_str().expect("item").to_string());
    }
    let (child, parent) = (&items[0], &items[1]);

    // 1. The child v1 is released. The parent v1 uses it twice as a model and is released.
    let c1 = check_in(&c, &ed, child, None, false, Value::Null).await;
    release_ok(&c, &admin, child, json!({})).await;
    check_in(
        &c,
        &ed,
        parent,
        None,
        false,
        json!([{ "version_id": c1, "occurrences": 2, "kind": "model" }]),
    )
    .await;
    let p1_answer = release_ok(&c, &admin, parent, json!({})).await;
    let p1_rev = p1_answer["revision"]["id"].as_str().expect("revision id").to_string();

    let rows = released_parents(&c, &viewer, child).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["revision_id"], json!(p1_rev));
    assert_eq!(rows[0]["item_id"], json!(parent));
    assert_eq!(rows[0]["uses_version"], json!(1));
    assert_eq!(rows[0]["kind_of_use"], json!("model"));
    assert_eq!(rows[0]["occurrences"], json!(2));
    assert_eq!(rows[0]["child_release_kind"], json!("production"));
    assert_eq!(rows[0]["state"], json!("current"));
    assert_eq!(rows[0]["newer_release"], Value::Null, "{rows:?}");

    // 2. The child v2 is released for preliminary use: no newer release. Then for production: the
    // newer release is v2.
    let c2 = check_in(&c, &ed, child, Some(1), true, Value::Null).await;
    release_ok(&c, &admin, child, json!({ "kind": "preliminary" })).await;
    let rows = released_parents(&c, &viewer, child).await;
    assert_eq!(rows[0]["newer_release"], Value::Null, "{rows:?}");
    let c2_answer = release_ok(&c, &admin, child, json!({})).await;
    let rows = released_parents(&c, &viewer, child).await;
    assert_eq!(rows[0]["newer_release"]["version"], json!(2), "{rows:?}");
    assert_eq!(
        rows[0]["newer_release"]["label"], c2_answer["revision"]["label"],
        "{rows:?}"
    );

    // 3. The parent v2 uses the child v2 and is released. The v1 release is superseded and comes
    // last. The v2 release is current and comes first.
    check_in(
        &c,
        &ed,
        parent,
        Some(1),
        false,
        json!([{ "version_id": c2, "occurrences": 2, "kind": "model" }]),
    )
    .await;
    let p2_answer = release_ok(&c, &admin, parent, json!({})).await;
    let p2_rev = p2_answer["revision"]["id"].as_str().expect("revision id").to_string();
    let rows = released_parents(&c, &viewer, child).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0]["revision_id"], json!(p2_rev));
    assert_eq!(rows[0]["state"], json!("current"));
    assert_eq!(rows[0]["uses_version"], json!(2));
    assert_eq!(rows[1]["revision_id"], json!(p1_rev));
    assert_eq!(rows[1]["state"], json!("superseded"));
    assert_eq!(rows[1]["newer_release"]["version"], json!(2));

    // 4. The capability is listed. The route is public.
    let r = c
        .get(format!("{}/capabilities", base()))
        .send()
        .await
        .expect("GET /capabilities");
    assert_eq!(r.status(), StatusCode::OK);
    let caps: Value = r.json().await.expect("capabilities");
    let features: Vec<&str> = caps["features"]
        .as_array()
        .expect("features is an array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(features.contains(&"where_used_releases"), "{caps}");
}
