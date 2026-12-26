//! End-to-end check of manufacturing where-used (`GET /items/{id}/where-used`): an item's NC
//! programs, nests and production jobs, each with the version it uses, for members of the
//! organization only.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE   (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//! Optional:
//!   PDM_E2E_OTHER_ORG_TOKEN  (a member of a second organization, for the cross-organization check)
//!
//! Run against a disposable server, never one people use: it creates users, a project, items,
//! an NC program, a production job and a nest.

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
        Some(json!({ "email": format!("wu-{role}-{key}@test.invalid"), "role": role })),
    )
    .await;
    assert!(s.is_success(), "create {role}: {s}");
    let id = v["user"]["id"].as_str().expect("user id").to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/users/{id}/tokens"),
        &admin_token(),
        Some(json!({ "name": "e2e-where-used" })),
    )
    .await;
    assert!(s.is_success(), "token for {role}: {s}");
    v["token"].as_str().expect("token").to_string()
}

/// Check in a DXF as a new version on top of `base`. `design` makes it a design change.
async fn check_in(c: &Client, token: &str, item: &str, base: Option<i64>, design: bool) -> String {
    let (s, _) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        token,
        Some(json!({ "workstation": "e2e" })),
    )
    .await;
    assert!(s.is_success(), "checkout: {s}");
    let dxf = format!(
        "0\nSECTION\n2\nENTITIES\n0\nLINE\n8\n0\n10\n0\n20\n0\n11\n{}\n21\n0\n0\nENDSEC\n0\nEOF\n",
        100 + base.unwrap_or(0)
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
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkin"),
        token,
        Some(json!({
            "sha256": blob["blob"]["sha256"],
            "filename": "bracket.dxf",
            "base_version": base,
            "new_version": design,
        })),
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

async fn where_used(c: &Client, token: &str, item: &str) -> (StatusCode, Value) {
    send(
        c,
        Method::GET,
        &format!("/items/{item}/where-used"),
        token,
        None,
    )
    .await
}

#[tokio::test]
#[ignore]
async fn e2e_where_used_lists_programs_nests_and_jobs_with_their_versions() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let key = uuid::Uuid::new_v4().to_string();
    let ed = user_with_role(&c, &key, "editor").await;
    let viewer = user_with_role(&c, &key, "viewer").await;
    let (s, v) = send(
        &c,
        Method::POST,
        "/projects",
        &ed,
        Some(json!({ "name": format!("where-used-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s}");
    let project = v["project"]["id"].as_str().expect("project").to_string();
    let mut items = Vec::new();
    for name in ["bracket", "unused"] {
        let (s, v) = send(
            &c,
            Method::POST,
            &format!("/projects/{project}/items"),
            &ed,
            Some(json!({ "description": format!("where used {name}") })),
        )
        .await;
        assert!(s.is_success(), "create item: {s}");
        items.push(v["item"]["id"].as_str().expect("item").to_string());
    }
    let (item, unused) = (&items[0], &items[1]);

    // An item that nothing uses has six empty lists.
    let (s, v) = where_used(&c, &ed, unused).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        v["where_used"],
        json!({ "assemblies": [], "document_parts": [], "nc_programs": [], "nests": [],
                "production_jobs": [], "released_parents": [] })
    );

    // v1, then v2 as a design change. The NC program and its job use v1, the nest uses v2.
    let v1 = check_in(&c, &ed, item, None, false).await;
    let v2 = check_in(&c, &ed, item, Some(1), true).await;
    let (s, nc) = send(
        &c,
        Method::POST,
        "/nc-programs",
        &ed,
        Some(json!({ "item_id": item, "file_version_id": v1 })),
    )
    .await;
    assert!(s.is_success(), "create NC program: {s} {nc}");
    let nc = nc["nc_program"]["id"].as_str().expect("nc id").to_string();
    let (s, job) = send(
        &c,
        Method::POST,
        "/production-jobs",
        &ed,
        Some(json!({ "nc_program_id": nc, "operator": "Sam" })),
    )
    .await;
    assert!(s.is_success(), "create production job: {s} {job}");
    let job = job["production_job"]["id"]
        .as_str()
        .expect("job id")
        .to_string();
    let (s, nest) = send(
        &c,
        Method::POST,
        "/laser-nests",
        &ed,
        Some(json!({
            "name": format!("nest-{key}"),
            "stock_width_mm": 1000.0,
            "stock_height_mm": 500.0,
            "parts": [
                { "item_id": item, "file_version_id": v2, "quantity": 4 },
                { "item_id": item, "file_version_id": v1, "quantity": 1 },
            ],
        })),
    )
    .await;
    assert!(s.is_success(), "create nest: {s} {nest}");
    let nest = nest["nest"]["id"]
        .as_str()
        .or_else(|| nest["laser_nest"]["id"].as_str())
        .expect("nest id")
        .to_string();

    // Below the editor role, an unreleased NC program is not listed. The editor releases it.
    let (s, v) = where_used(&c, &viewer, item).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["where_used"]["nc_programs"], json!([]), "unreleased: {v}");
    let (s, rel) = send(
        &c,
        Method::POST,
        &format!("/nc-programs/{nc}/release"),
        &admin_token(),
        Some(json!({})),
    )
    .await;
    assert!(s.is_success(), "release the NC program: {s} {rel}");

    // A viewer reads the same lists, each row with the version it uses.
    let (s, v) = where_used(&c, &viewer, item).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let w = &v["where_used"];
    assert_eq!(w["nc_programs"].as_array().map(Vec::len), Some(1), "{w}");
    assert_eq!(w["nc_programs"][0]["id"], json!(nc));
    assert_eq!(w["nc_programs"][0]["version_seq"], json!(1));
    assert_eq!(w["production_jobs"][0]["id"], json!(job));
    assert_eq!(
        w["production_jobs"][0]["version_seq"],
        json!(1),
        "a job uses its program's version"
    );
    assert_eq!(w["production_jobs"][0]["operator"], json!("Sam"));
    assert_eq!(w["nests"][0]["id"], json!(nest));
    assert_eq!(w["nests"][0]["version_seq"], json!(2));
    assert_eq!(
        w["nests"][0]["version"],
        json!(2),
        "v2 is a design change: major version 2"
    );
    assert_eq!(w["nests"][0]["revision"], json!(1));
    assert_eq!(w["nests"][0]["quantity"], json!(4));
    assert_eq!(
        w["nests"].as_array().map(Vec::len),
        Some(2),
        "one row for each version in the nest"
    );
    assert_eq!(w["nests"][1]["id"], json!(nest));
    assert_eq!(w["nests"][1]["version_seq"], json!(1));
    assert!(v["limit"].as_i64().is_some_and(|l| l > 0), "{v}");

    // The route uses the item check of GET /items/{id}: an item outside the caller's
    // organization, or no item, is 404.
    let (s, _) = where_used(&c, &ed, &uuid::Uuid::new_v4().to_string()).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "an unknown item");
    // With a second organization's token, this organization's item is 404 too.
    if let Ok(other) = std::env::var("PDM_E2E_OTHER_ORG_TOKEN") {
        let (s, v) = where_used(&c, &other, item).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "another organization: {v}");
    } else {
        eprintln!("PDM_E2E_OTHER_ORG_TOKEN not set; the cross-organization check is skipped");
    }
    let r = c
        .get(format!("{}/items/{item}/where-used", base()))
        .send()
        .await
        .expect("GET");
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "no token");
}
