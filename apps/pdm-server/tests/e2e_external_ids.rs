//! End-to-end checks of project external IDs: an outside system finds, creates, sets, replaces
//! and removes a project's ID, a viewer only reads, the latest released file of each item is
//! listed, and the job status and change feed of a project follow its jobs.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE   (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!   PDM_E2E_OTHER_ORG_TOKEN  (an editor of a second organization; the cross-organization
//!                             checks are left out without it)
//!
//! Run against a disposable server, never one people use: it creates users, projects, items,
//! releases, an NC program, a production job and a print job.

use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn enabled() -> bool {
    if std::env::var("PDM_E2E").ok().as_deref() == Some("1") {
        return true;
    }
    eprintln!("PDM_E2E not set; skipping");
    false
}

fn base() -> String {
    std::env::var("PDM_E2E_BASE").unwrap_or_else(|_| "http://127.0.0.1:8080".into())
}

fn admin_token() -> String {
    std::env::var("PDM_E2E_ADMIN_TOKEN").expect("PDM_E2E_ADMIN_TOKEN must be set")
}

fn other_org_token() -> Option<String> {
    std::env::var("PDM_E2E_OTHER_ORG_TOKEN")
        .ok()
        .filter(|t| !t.is_empty())
}

fn client() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client")
}

/// A value that differs on every run, so the tests can run many times against one server.
fn run_key() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos()
        .to_string()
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

/// A GET that keeps the raw body, for a file download. Returns the status and the bytes.
async fn get_bytes(c: &Client, path: &str, token: &str) -> (StatusCode, Vec<u8>) {
    let r = c
        .get(format!("{}{path}", base()))
        .bearer_auth(token)
        .send()
        .await
        .expect("request");
    let status = r.status();
    let bytes = r.bytes().await.expect("body").to_vec();
    (status, bytes)
}

/// Send a request that must succeed. Returns the JSON body.
async fn ok(c: &Client, method: Method, path: &str, token: &str, body: Option<Value>) -> Value {
    let (s, v) = send(c, method.clone(), path, token, body).await;
    assert!(s.is_success(), "{method} {path}: {s} {v}");
    v
}

async fn upload(c: &Client, token: &str, bytes: Vec<u8>) -> (StatusCode, Value) {
    let r = c
        .put(format!("{}/blobs", base()))
        .bearer_auth(token)
        .header("Content-Type", "application/octet-stream")
        .body(bytes)
        .send()
        .await
        .expect("PUT /blobs");
    let status = r.status();
    (status, r.json().await.unwrap_or(Value::Null))
}

/// A new user of the admin's organization with the given role, and a token for them.
async fn user_with_role(c: &Client, key: &str, role: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/users",
        &admin_token(),
        Some(json!({ "email": format!("ext-{role}-{key}@test.invalid"), "role": role })),
    )
    .await;
    assert!(s.is_success(), "create {role}: {s} {v}");
    let id = v["user"]["id"].as_str().expect("user id").to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/users/{id}/tokens"),
        &admin_token(),
        Some(json!({ "name": "e2e-external-ids" })),
    )
    .await;
    assert!(s.is_success(), "token for {role}: {s} {v}");
    v["token"].as_str().expect("token").to_string()
}

/// A new project with no external IDs. Returns its id.
async fn project(c: &Client, token: &str, name: &str) -> String {
    let v = ok(
        c,
        Method::POST,
        "/projects",
        token,
        Some(json!({ "name": name })),
    )
    .await;
    v["project"]["id"].as_str().expect("project id").to_string()
}

/// A new item in `project`. Returns (item id, part number).
async fn new_item(c: &Client, token: &str, project: &str) -> (String, String) {
    let v = ok(
        c,
        Method::POST,
        &format!("/projects/{project}/items"),
        token,
        Some(json!({ "description": "external IDs test" })),
    )
    .await;
    (
        v["item"]["id"].as_str().expect("item id").to_string(),
        v["item"]["part_number"]
            .as_str()
            .expect("part number")
            .to_string(),
    )
}

/// Check in one new version on top of version `base` (`None` for the first). Returns its id.
async fn check_in(c: &Client, token: &str, item: &str, base: Option<i64>) -> String {
    ok(
        c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        token,
        Some(json!({ "workstation": "e2e" })),
    )
    .await;
    let bytes = format!("external IDs {item} {}", uuid::Uuid::new_v4());
    let (s, blob) = upload(c, token, bytes.into_bytes()).await;
    assert!(s.is_success(), "upload: {s} {blob}");
    let v = ok(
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

/// PUT the project's ID for `system`. Returns the status and the body.
async fn put_external_id(
    c: &Client,
    token: &str,
    project: &str,
    system: &str,
    value: &str,
) -> (StatusCode, Value) {
    send(
        c,
        Method::PUT,
        &format!("/projects/{project}/external-ids/{system}"),
        token,
        Some(json!({ "external_id": value })),
    )
    .await
}

/// DELETE the project's ID for `system`. Returns the status and the body.
async fn delete_external_id(
    c: &Client,
    token: &str,
    project: &str,
    system: &str,
) -> (StatusCode, Value) {
    send(
        c,
        Method::DELETE,
        &format!("/projects/{project}/external-ids/{system}"),
        token,
        None,
    )
    .await
}

#[tokio::test]
#[ignore]
async fn e2e_external_ids_find_create_and_refuse() {
    if !enabled() {
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = run_key();
    let crm = format!("E2E-{key}");
    let erp = format!("J-{key}");
    let erp_new = format!("J-{key}-2");

    // A new project with a CRM ID. The system name is stored in lower case.
    let body = json!({ "name": format!("ext-{key}"), "external_ids": { "CRM": crm } });
    let (s, v) = send(&c, Method::POST, "/projects", &admin, Some(body.clone())).await;
    assert!(s.is_success(), "create with an external ID: {s} {v}");
    assert_eq!(v["created"], json!(true), "a new project is created: {v}");
    assert_eq!(v["project"]["external_ids"]["crm"], json!(crm), "{v}");
    let pid = v["project"]["id"].as_str().expect("project id").to_string();

    // A retry with the same ID returns the same project and creates nothing.
    let (s, v) = send(&c, Method::POST, "/projects", &admin, Some(body)).await;
    assert!(s.is_success(), "retry of the create: {s} {v}");
    assert_eq!(v["created"], json!(false), "a retry creates nothing: {v}");
    assert_eq!(
        v["project"]["id"],
        json!(pid),
        "a retry returns the same project: {v}"
    );

    // The ID finds the project, and the project shows its IDs.
    let v = ok(
        &c,
        Method::GET,
        &format!("/projects/lookup?system=crm&external_id={crm}"),
        &admin,
        None,
    )
    .await;
    assert_eq!(v["project"]["id"], json!(pid), "lookup by the CRM ID: {v}");
    let v = ok(&c, Method::GET, &format!("/projects/{pid}"), &admin, None).await;
    assert_eq!(
        v["project"]["external_ids"]["crm"],
        json!(crm),
        "one project: {v}"
    );
    let v = ok(&c, Method::GET, "/projects", &admin, None).await;
    let listed = v["projects"]
        .as_array()
        .expect("projects")
        .iter()
        .find(|p| p["id"].as_str() == Some(pid.as_str()))
        .cloned()
        .expect("the project is in the list");
    assert_eq!(
        listed["external_ids"]["crm"],
        json!(crm),
        "the list: {listed}"
    );

    // Set an ERP ID. A second project cannot take the same pair.
    let v = ok(
        &c,
        Method::PUT,
        &format!("/projects/{pid}/external-ids/erp"),
        &admin,
        Some(json!({ "external_id": erp })),
    )
    .await;
    assert_eq!(v["project"]["external_ids"]["erp"], json!(erp), "{v}");
    let second = project(&c, &admin, &format!("ext-second-{key}")).await;
    let (s, v) = put_external_id(&c, &admin, &second, "erp", &erp).await;
    assert_eq!(
        s,
        StatusCode::CONFLICT,
        "the same ERP ID on a second project: {v}"
    );

    // A new value replaces the old one, and the old value finds nothing.
    let v = ok(
        &c,
        Method::PUT,
        &format!("/projects/{pid}/external-ids/erp"),
        &admin,
        Some(json!({ "external_id": erp_new })),
    )
    .await;
    assert_eq!(v["project"]["external_ids"]["erp"], json!(erp_new), "{v}");
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/projects/lookup?system=erp&external_id={erp}"),
        &admin,
        None,
    )
    .await;
    assert_eq!(
        s,
        StatusCode::NOT_FOUND,
        "the replaced ERP ID finds nothing: {v}"
    );

    // Remove the ERP ID. A second remove and a lookup of it find nothing.
    let v = ok(
        &c,
        Method::DELETE,
        &format!("/projects/{pid}/external-ids/erp"),
        &admin,
        None,
    )
    .await;
    assert!(
        v["project"]["external_ids"]["erp"].is_null(),
        "removed: {v}"
    );
    let (s, v) = delete_external_id(&c, &admin, &pid, "erp").await;
    assert_eq!(s, StatusCode::NOT_FOUND, "a second remove: {v}");
    let (s, v) = send(
        &c,
        Method::GET,
        &format!("/projects/lookup?system=erp&external_id={erp_new}"),
        &admin,
        None,
    )
    .await;
    assert_eq!(
        s,
        StatusCode::NOT_FOUND,
        "the removed ERP ID finds nothing: {v}"
    );

    // A system name with a space and a bang is refused.
    let (s, v) = send(
        &c,
        Method::GET,
        "/projects/lookup?system=bad%20system%21&external_id=x",
        &admin,
        None,
    )
    .await;
    assert_eq!(
        s,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a bad system name: {v}"
    );

    // A project holds 20 IDs at most. The 21st is refused.
    let capped = project(&c, &admin, &format!("ext-cap-{key}")).await;
    for i in 1..=20 {
        let (s, v) = put_external_id(
            &c,
            &admin,
            &capped,
            &format!("sys{i:02}"),
            &format!("CAP-{key}-{i}"),
        )
        .await;
        assert!(s.is_success(), "ID {i} of 20: {s} {v}");
    }
    let (s, v) = put_external_id(&c, &admin, &capped, "sys21", &format!("CAP-{key}-21")).await;
    assert_eq!(
        s,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a 21st external ID: {v}"
    );

    // Another organization finds none of these projects and cannot change them.
    if let Some(other) = other_org_token() {
        let (s, v) = send(
            &c,
            Method::GET,
            &format!("/projects/lookup?system=crm&external_id={crm}"),
            &other,
            None,
        )
        .await;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "lookup from another organization: {v}"
        );
        let (s, v) = send(&c, Method::GET, &format!("/projects/{pid}"), &other, None).await;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "get from another organization: {v}"
        );
        let (s, v) = put_external_id(&c, &other, &pid, "erp", &erp).await;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "set from another organization: {v}"
        );
        let (s, v) = delete_external_id(&c, &other, &pid, "crm").await;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "remove from another organization: {v}"
        );
        let (s, v) = send(
            &c,
            Method::GET,
            &format!("/projects/{pid}/releases"),
            &other,
            None,
        )
        .await;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "releases from another organization: {v}"
        );
        let (s, v) = send(
            &c,
            Method::GET,
            &format!("/projects/{pid}/jobs"),
            &other,
            None,
        )
        .await;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "jobs from another organization: {v}"
        );
    } else {
        eprintln!("PDM_E2E_OTHER_ORG_TOKEN not set; cross-organization checks left out");
    }
}

#[tokio::test]
#[ignore]
async fn e2e_external_ids_viewer_reads_but_cannot_write() {
    if !enabled() {
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = run_key();
    let viewer = user_with_role(&c, &key, "viewer").await;
    let crm = format!("VIEW-{key}");
    let v = ok(
        &c,
        Method::POST,
        "/projects",
        &admin,
        Some(json!({ "name": format!("ext-view-{key}"), "external_ids": { "crm": crm } })),
    )
    .await;
    let pid = v["project"]["id"].as_str().expect("project id").to_string();

    // A viewer finds the project and reads its releases and jobs.
    let v = ok(
        &c,
        Method::GET,
        &format!("/projects/lookup?system=crm&external_id={crm}"),
        &viewer,
        None,
    )
    .await;
    assert_eq!(v["project"]["id"], json!(pid), "a viewer can look up: {v}");
    let v = ok(
        &c,
        Method::GET,
        &format!("/projects/{pid}/releases"),
        &viewer,
        None,
    )
    .await;
    assert!(v["releases"].is_array(), "a viewer can read releases: {v}");
    let v = ok(
        &c,
        Method::GET,
        &format!("/projects/{pid}/jobs"),
        &viewer,
        None,
    )
    .await;
    assert!(v["jobs"].is_array(), "a viewer can read jobs: {v}");

    // A viewer cannot set, remove or create with external IDs.
    let (s, v) = put_external_id(&c, &viewer, &pid, "erp", &format!("V-{key}")).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a viewer cannot set an ID: {v}");
    let (s, v) = delete_external_id(&c, &viewer, &pid, "crm").await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "a viewer cannot remove an ID: {v}"
    );
    let denied = json!({
        "name": format!("ext-denied-{key}"),
        "external_ids": { "crm": format!("D-{key}") },
    });
    let (s, v) = send(&c, Method::POST, "/projects", &viewer, Some(denied)).await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "a viewer cannot create with an ID: {v}"
    );
}

#[tokio::test]
#[ignore]
async fn e2e_project_releases_list_the_latest_release() {
    if !enabled() {
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = run_key();
    let pid = project(&c, &admin, &format!("ext-rel-{key}")).await;
    let (a, _) = new_item(&c, &admin, &pid).await;
    let (b, _) = new_item(&c, &admin, &pid).await;

    // Item A is released twice. The second release (version 2, label B) is the latest.
    let a_v1 = check_in(&c, &admin, &a, None).await;
    ok(
        &c,
        Method::POST,
        &format!("/items/{a}/release"),
        &admin,
        Some(json!({ "version_id": a_v1, "label": "A" })),
    )
    .await;
    let a_v2 = check_in(&c, &admin, &a, Some(1)).await;
    ok(
        &c,
        Method::POST,
        &format!("/items/{a}/release"),
        &admin,
        Some(json!({ "version_id": a_v2, "label": "B" })),
    )
    .await;
    // Item B is checked in and never released.
    check_in(&c, &admin, &b, None).await;

    let v = ok(
        &c,
        Method::GET,
        &format!("/projects/{pid}/releases"),
        &admin,
        None,
    )
    .await;
    let rows = v["releases"].as_array().expect("releases").clone();
    let mine: Vec<&Value> = rows
        .iter()
        .filter(|r| r["item"]["id"].as_str() == Some(a.as_str()))
        .collect();
    assert_eq!(mine.len(), 1, "one row for item A: {v}");
    let row = mine[0];
    assert_eq!(
        row["revision"]["label"],
        json!("B"),
        "the latest label: {row}"
    );
    assert_eq!(row["version"]["seq"], json!(2), "the latest version: {row}");
    assert_eq!(row["version"]["id"], json!(a_v2), "{row}");
    assert!(
        rows.iter()
            .all(|r| r["item"]["id"].as_str() != Some(b.as_str())),
        "an item with no release is left out: {v}"
    );

    // The download link gives the released bytes, and their hash is the stored one.
    let url = row["download_url"].as_str().expect("download_url");
    assert_eq!(url, format!("/versions/{a_v2}/blob"), "{row}");
    let (s, bytes) = get_bytes(&c, url, &admin).await;
    assert!(s.is_success(), "download: {s}");
    assert_eq!(
        row["file"]["size_bytes"].as_i64(),
        Some(bytes.len() as i64),
        "the size: {row}"
    );
    let digest = hex::encode(Sha256::digest(&bytes));
    assert_eq!(
        row["file"]["sha256"].as_str(),
        Some(digest.as_str()),
        "the body hashes to the stored sha256: {row}"
    );

    // Archiving item A drops it from the list, unless the caller asks for archived items.
    ok(
        &c,
        Method::PATCH,
        &format!("/items/{a}/archive"),
        &admin,
        None,
    )
    .await;
    let v = ok(
        &c,
        Method::GET,
        &format!("/projects/{pid}/releases"),
        &admin,
        None,
    )
    .await;
    assert!(
        v["releases"]
            .as_array()
            .expect("releases")
            .iter()
            .all(|r| r["item"]["id"].as_str() != Some(a.as_str())),
        "an archived item is left out: {v}"
    );
    let v = ok(
        &c,
        Method::GET,
        &format!("/projects/{pid}/releases?include_archived=true"),
        &admin,
        None,
    )
    .await;
    let back = v["releases"]
        .as_array()
        .expect("releases")
        .iter()
        .find(|r| r["item"]["id"].as_str() == Some(a.as_str()))
        .cloned()
        .expect("include_archived=true lists item A");
    assert!(!back["item"]["archived_at"].is_null(), "{back}");
    assert_eq!(back["revision"]["label"], json!("B"), "{back}");
}

#[tokio::test]
#[ignore]
async fn e2e_project_jobs_and_change_feed() {
    if !enabled() {
        return;
    }
    let c = client();
    let admin = admin_token();
    let key = run_key();
    let pid = project(&c, &admin, &format!("ext-jobs-{key}")).await;
    let other = project(&c, &admin, &format!("ext-jobs-other-{key}")).await;
    let (it, pn) = new_item(&c, &admin, &pid).await;

    // The audit cursor before this test writes anything.
    let v = ok(&c, Method::GET, "/audit?since=0&limit=1", &admin, None).await;
    assert!(v["next"].is_i64(), "the reply has a numeric next: {v}");
    let since = v["last_id"].as_i64().unwrap_or(0);

    // An NC program and a production job for the item, and a print job on the item.
    let v1 = check_in(&c, &admin, &it, None).await;
    let nc = ok(
        &c,
        Method::POST,
        "/nc-programs",
        &admin,
        Some(json!({ "item_id": it, "file_version_id": v1 })),
    )
    .await;
    let nc = nc["nc_program"]["id"].as_str().expect("nc id").to_string();
    let job = ok(
        &c,
        Method::POST,
        "/production-jobs",
        &admin,
        Some(json!({ "nc_program_id": nc, "operator": "Sam" })),
    )
    .await;
    let job = job["production_job"]["id"]
        .as_str()
        .expect("job id")
        .to_string();
    let print = ok(
        &c,
        Method::POST,
        "/print-jobs",
        &admin,
        Some(json!({ "item_id": it })),
    )
    .await;
    let print = print["print_job"]["id"]
        .as_str()
        .expect("print job id")
        .to_string();
    ok(
        &c,
        Method::POST,
        &format!("/print-jobs/{print}/status"),
        &admin,
        Some(json!({ "status": "printing" })),
    )
    .await;

    // The job list names both kinds with the part number, and the counts add them up.
    let v = ok(
        &c,
        Method::GET,
        &format!("/projects/{pid}/jobs"),
        &admin,
        None,
    )
    .await;
    let jobs = v["jobs"].as_array().expect("jobs").clone();
    let found_job = jobs
        .iter()
        .find(|j| j["kind"] == json!("production_job") && j["id"].as_str() == Some(job.as_str()))
        .unwrap_or_else(|| panic!("the production job is listed: {v}"));
    assert_eq!(
        found_job["part_number"].as_str(),
        Some(pn.as_str()),
        "{found_job}"
    );
    let found_print = jobs
        .iter()
        .find(|j| j["kind"] == json!("print_job") && j["id"].as_str() == Some(print.as_str()))
        .unwrap_or_else(|| panic!("the print job is listed: {v}"));
    assert_eq!(
        found_print["part_number"].as_str(),
        Some(pn.as_str()),
        "{found_print}"
    );
    assert_eq!(found_print["status"], json!("printing"), "{found_print}");
    assert_eq!(v["counts"]["print_job"]["printing"], json!(1), "{v}");
    let production_total: i64 = v["counts"]["production_job"]
        .as_object()
        .expect("production counts")
        .values()
        .filter_map(Value::as_i64)
        .sum();
    assert_eq!(production_total, 1, "one production job: {v}");
    assert!(
        v["counts"]["laser_nest"].is_object(),
        "every kind is present: {v}"
    );
    assert!(v["limit"].as_i64().is_some_and(|l| l > 0), "{v}");

    // The change feed lists the job rows of this project, with the project and the part.
    let path = format!("/audit?since={since}&project={pid}&limit=200");
    let v = ok(&c, Method::GET, &path, &admin, None).await;
    let events = v["events"].as_array().expect("events").clone();
    let feed_print = events
        .iter()
        .find(|e| e["action"] == json!("print_job.status_changed"))
        .unwrap_or_else(|| panic!("print_job.status_changed in the feed: {v}"));
    assert_eq!(
        feed_print["detail"]["project_id"],
        json!(pid),
        "{feed_print}"
    );
    assert_eq!(
        feed_print["detail"]["part_number"],
        json!(pn),
        "{feed_print}"
    );
    let feed_job = events
        .iter()
        .find(|e| e["action"] == json!("production_job.created"))
        .unwrap_or_else(|| panic!("production_job.created in the feed: {v}"));
    assert_eq!(feed_job["detail"]["project_id"], json!(pid), "{feed_job}");
    assert_eq!(feed_job["detail"]["part_number"], json!(pn), "{feed_job}");

    // The cursor is at or past the last row of the feed.
    let max_row = events
        .iter()
        .filter_map(|e| e["id"].as_i64())
        .max()
        .unwrap_or(0);
    assert!(
        v["next"].as_i64() >= Some(max_row),
        "next is at or past the last row: {v}"
    );
    if v["has_more"] == json!(false) {
        assert!(
            v["next"].as_i64() >= v["last_id"].as_i64(),
            "next is at or past last_id when no rows wait: {v}"
        );
    }

    // The same cursor with another project lists none of these jobs.
    let path = format!("/audit?since={since}&project={other}&limit=200");
    let v = ok(&c, Method::GET, &path, &admin, None).await;
    let ours = [job.as_str(), print.as_str()];
    let leaked = v["events"]
        .as_array()
        .expect("events")
        .iter()
        .any(|e| e["object_id"].as_str().is_some_and(|id| ours.contains(&id)));
    assert!(
        !leaked,
        "another project's feed lists none of these jobs: {v}"
    );
}
