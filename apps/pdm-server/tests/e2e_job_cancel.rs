//! End-to-end check of ending background jobs: `POST /jobs/{id}/cancel`.
//!
//! A queued job settles to `cancelled` at once (and a queued laser nest settles
//! its nest row too); a running job gets `cancel_requested`, and the worker's
//! watchdog kills its process and settles it within a couple of seconds.
//! Terminal jobs answer 409, unknown ones 404.
//!
//! Requires a live stack, never one people use:
//!   PDM_E2E=1
//!   PDM_E2E_BASE              (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN       an admin's API token
//!   a worker on the same database with
//!       PDM_WORKER_CONCURRENCY=1
//!       PDM_SPARROW_CLI=<a script that runs for a long time, e.g. `#!/bin/sh` + `sleep 300`>
//!   so a queued nest stays queued behind the running one and the running one
//!   can be watched while its process is killed.
//!
//!   cargo test -p pdm-server --test e2e_job_cancel -- --ignored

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

/// The job of `GET /jobs/{id}`.
async fn job(c: &Client, token: &str, id: &str) -> Value {
    let (s, v) = send(c, Method::GET, &format!("/jobs/{id}"), token, None).await;
    assert!(s.is_success(), "read job: {s} {v}");
    v["job"].clone()
}

/// Poll a job until it reaches one of `want` (or bail after `deadline`).
async fn wait_job(c: &Client, token: &str, id: &str, want: &[&str], deadline: Duration) -> Value {
    let until = Instant::now() + deadline;
    loop {
        let j = job(c, token, id).await;
        if want.iter().any(|w| j["status"].as_str() == Some(*w)) {
            return j;
        }
        assert!(
            Instant::now() < until,
            "job {id} did not reach {want:?}, last: {j}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// The nest row of `GET /laser-nests/{id}`.
async fn nest(c: &Client, token: &str, id: &str) -> Value {
    let (s, v) = send(c, Method::GET, &format!("/laser-nests/{id}"), token, None).await;
    assert!(s.is_success(), "read nest: {s} {v}");
    v["detail"]["nest"].clone()
}

/// A project with one item that has a checked-in DXF (a nest-able part).
async fn project_with_dxf(c: &Client, token: &str, key: &str) -> (String, String) {
    let (s, v) = send(
        c,
        Method::POST,
        "/projects",
        token,
        Some(json!({ "name": format!("job-cancel-{key}") })),
    )
    .await;
    assert!(s.is_success(), "create project: {s} {v}");
    let project = v["project"]["id"].as_str().expect("project id").to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/projects/{project}/items"),
        token,
        Some(json!({ "description": "job cancel test" })),
    )
    .await;
    assert!(s.is_success(), "create item: {s} {v}");
    let item = v["item"]["id"].as_str().expect("item id").to_string();
    let (s, _) = send(
        c,
        Method::POST,
        &format!("/items/{item}/checkout"),
        token,
        Some(json!({ "workstation": "e2e" })),
    )
    .await;
    assert!(s.is_success(), "checkout: {s}");
    let dxf = "0\nSECTION\n2\nHEADER\n9\n$INSUNITS\n70\n4\n0\nENDSEC\n\
        0\nSECTION\n2\nENTITIES\n\
        0\nLWPOLYLINE\n8\n0\n90\n4\n70\n1\n\
        10\n0\n20\n0\n10\n100\n20\n0\n10\n100\n20\n50\n10\n0\n20\n50\n\
        0\nENDSEC\n0\nEOF\n";
    let r = c
        .put(format!("{}/blobs", base()))
        .bearer_auth(token)
        .header("Content-Type", "application/octet-stream")
        .body(dxf.as_bytes())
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
            "base_version": null,
            "new_version": false,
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
    (project, item)
}

/// Queue a nest; answers 202 with its nest and job.
async fn queue_nest(c: &Client, token: &str, item: &str, name: &str) -> (String, String) {
    let (s, v) = send(
        c,
        Method::POST,
        "/laser-nests",
        token,
        Some(json!({
            "name": name,
            "stock_width_mm": 1000.0,
            "stock_height_mm": 500.0,
            "parts": [{ "item_id": item, "quantity": 2 }],
        })),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "queue nest: {v}");
    assert_eq!(v["job"]["kind"], json!("laser.nest"), "{v}");
    let nest = v["nest"]["id"].as_str().expect("nest id").to_string();
    let job = v["job"]["id"].as_str().expect("job id").to_string();
    (nest, job)
}

#[tokio::test]
#[ignore]
async fn e2e_jobs_can_be_ended_queued_and_running() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let key = uuid::Uuid::new_v4().simple().to_string();
    let token = admin_token();

    let (_project, item) = project_with_dxf(&c, &token, &key).await;

    // Nest A runs on the slow sparrow script; with PDM_WORKER_CONCURRENCY=1
    // nest B stays queued behind it, which gives one job of each kind to end.
    let (nest_a, job_a) = queue_nest(&c, &token, &item, &format!("cancel-a-{key}")).await;
    let (nest_b, job_b) = queue_nest(&c, &token, &item, &format!("cancel-b-{key}")).await;

    // A: running — the worker picked it up.
    let a = wait_job(&c, &token, &job_a, &["running"], Duration::from_secs(60)).await;
    assert_eq!(a["cancel_requested"], json!(false), "{a}");

    // Ending a queued job settles it at once, nest row included.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/jobs/{job_b}/cancel"),
        &token,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "cancel queued: {s} {v}");
    let b = job(&c, &token, &job_b).await;
    assert_eq!(b["status"], json!("cancelled"), "{b}");
    assert_eq!(b["cancel_requested"], json!(false), "{b}");
    assert_eq!(
        nest(&c, &token, &nest_b).await["status"],
        json!("cancelled"),
        "a queued nest settles with its job"
    );

    // Ending a running job asks for it; the worker kills the process and settles.
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/jobs/{job_a}/cancel"),
        &token,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "cancel running: {s} {v}");
    let a = job(&c, &token, &job_a).await;
    assert_eq!(a["status"], json!("running"), "{a}");
    assert_eq!(a["cancel_requested"], json!(true), "{a}");
    let started = Instant::now();
    let a = wait_job(&c, &token, &job_a, &["cancelled"], Duration::from_secs(30)).await;
    assert!(
        started.elapsed() < Duration::from_secs(25),
        "the end was not prompt: {} s",
        started.elapsed().as_secs_f32()
    );
    assert_eq!(a["cancel_requested"], json!(false), "{a}");
    assert!(
        a["progress_note"].as_str() == Some("Ended") || a["progress"].is_null(),
        "no stale progress on an ended job: {a}"
    );
    // The ended nest settled to `cancelled` with its job.
    assert_eq!(
        nest(&c, &token, &nest_a).await["status"],
        json!("cancelled"),
        "a running nest settles with its ended job"
    );

    // Terminal jobs refuse to be ended again; unknown jobs 404.
    for id in [&job_a, &job_b] {
        let (s, v) = send(
            &c,
            Method::POST,
            &format!("/jobs/{id}/cancel"),
            &token,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT, "re-cancel: {s} {v}");
    }
    let (s, _) = send(
        &c,
        Method::POST,
        &format!("/jobs/{}/cancel", uuid::Uuid::new_v4()),
        &token,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "unknown job: {s}");
}
