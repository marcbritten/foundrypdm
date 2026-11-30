//! End-to-end check of the laser nest queue: queueing a nest (`POST /laser-nests`) and running
//! it again (`POST /laser-nests/{id}/rerun`) each answer with a job row, and that job is listed
//! by `GET /jobs`.
//!
//! Background: on upstream main, "Queue nest" and "Re-run" both answered 500 with
//! "database error: no column found for name: progress". The job row was read back without the
//! progress columns that migration 0034 added.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE   (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN
//!   a worker that runs laser nests (the server's worker with PDM_SPARROW_CLI set), so a queued
//!   nest reaches the end of its run
//!
//! Run against a disposable server, never one people use: it creates a project, an item, a
//! checked-in DXF and nests.

use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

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
    // A closed 100 x 50 mm rectangle, units in mm ($INSUNITS 4), so a nest can place it.
    let dxf = format!(
        "0\nSECTION\n2\nHEADER\n9\n$INSUNITS\n70\n4\n0\nENDSEC\n\
         0\nSECTION\n2\nENTITIES\n\
         0\nLWPOLYLINE\n8\n0\n90\n4\n70\n1\n\
         10\n0\n20\n0\n10\n{w}\n20\n0\n10\n{w}\n20\n50\n10\n0\n20\n50\n\
         0\nENDSEC\n0\nEOF\n",
        w = 100 + base.unwrap_or(0)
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

#[tokio::test]
#[ignore]
async fn e2e_a_nest_queues_and_runs_again() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let key = uuid::Uuid::new_v4().simple().to_string();
    let token = admin_token();

    // A project with one item that has a checked-in DXF. A DXF can be nested.
    let (s, v) = send(
        &c,
        Method::POST,
        "/projects",
        &token,
        Some(json!({ "name": format!("nest-queue-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s} {v}");
    let project = v["project"]["id"].as_str().expect("project id").to_string();
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/projects/{project}/items"),
        &token,
        Some(json!({ "description": "nest queue test" })),
    )
    .await;
    assert!(s.is_success(), "create item: {s} {v}");
    let item = v["item"]["id"].as_str().expect("item id").to_string();
    check_in(&c, &token, &item, None, false).await;

    // Queueing answers 202 with the nest and its job. The job row carries the progress fields.
    let (s, v) = send(
        &c,
        Method::POST,
        "/laser-nests",
        &token,
        Some(json!({
            "name": format!("queue-{key}"),
            "stock_width_mm": 1000.0,
            "stock_height_mm": 500.0,
            "parts": [{ "item_id": item, "quantity": 2 }],
        })),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "queue nest: {v}");
    assert_eq!(v["job"]["kind"], json!("laser.nest"), "{v}");
    assert!(v["job"]["progress_note"].is_string(), "{v}");
    assert!(v["job"].get("progress").is_some(), "{v}");
    let nest = v["nest"]["id"].as_str().expect("nest id").to_string();

    // Wait until the run ends, for at most 180 seconds.
    // A worker retries a failed run, so this can take a minute or two.
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut status = String::new();
    while Instant::now() < deadline {
        let (s, v) = send(
            &c,
            Method::GET,
            &format!("/laser-nests/{nest}"),
            &token,
            None,
        )
        .await;
        assert!(s.is_success(), "read nest: {s} {v}");
        status = v["detail"]["nest"]["status"]
            .as_str()
            .expect("nest status")
            .to_string();
        if matches!(status.as_str(), "completed" | "failed" | "cancelled") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(
        matches!(status.as_str(), "completed" | "failed" | "cancelled"),
        "the run did not end within 180 seconds, last status {status:?}"
    );

    // Running again answers 202 with a new nest and a new job.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/laser-nests/{nest}/rerun"),
        &token,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "rerun nest: {v}");
    assert_eq!(v["job"]["kind"], json!("laser.nest"), "{v}");
    assert!(v["job"]["progress_note"].is_string(), "{v}");
    let rerun_nest = v["nest"]["id"].as_str().expect("rerun nest id").to_string();
    assert_ne!(
        rerun_nest.as_str(),
        nest.as_str(),
        "a rerun is a different nest"
    );
    let rerun_job = v["job"]["id"].as_str().expect("rerun job id").to_string();

    // The rerun job is listed, and its row has the progress note.
    let (s, v) = send(&c, Method::GET, "/jobs?limit=100", &token, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let jobs = v["jobs"].as_array().expect("jobs list");
    let row = jobs
        .iter()
        .find(|j| j["id"] == json!(rerun_job))
        .expect("the rerun job is listed");
    assert!(row.get("progress_note").is_some(), "{row}");
}
