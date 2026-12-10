//! End-to-end check of agent jobs: a signed-in desktop agent claims and runs a job of its pool.
//!
//! The steps:
//!
//! - an editor queues a job for a pool, and a viewer or an operator cannot;
//! - another editor claims it by pool and kind, and a second claim finds nothing;
//! - progress and finish answer 409 for an agent that does not hold the job;
//! - an end request reaches the holder on its next progress report, and the job settles to `cancelled`;
//! - a lease that runs out puts the job back in the queue, and a second agent takes it;
//! - six claims at once give the job to one agent only;
//! - the server worker does not take an agent job;
//! - bad input answers 400.
//!
//! Requires a live stack, never one people use:
//!   PDM_E2E=1
//!   PDM_E2E_BASE              (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN       an admin's API token
//!
//!   cargo test -p pdm-server --test e2e_agent_jobs -- --ignored

mod common;

use common::{admin_token, client, enabled, send, user_with_role};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

/// The job of `GET /jobs/{id}`.
async fn job_of(c: &Client, token: &str, id: &str) -> Value {
    let (s, v) = send(c, Method::GET, &format!("/jobs/{id}"), token, None).await;
    assert!(s.is_success(), "read job {id}: {s} {v}");
    v["job"].clone()
}

/// Queue an agent job in `pool` as `token`. Returns the job.
async fn queue(c: &Client, token: &str, kind: &str, pool: &str, payload: Value) -> Value {
    let (s, v) = send(
        c,
        Method::POST,
        "/jobs",
        token,
        Some(json!({ "kind": kind, "pool": pool, "payload": payload })),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "queue {kind}: {s} {v}");
    v["job"].clone()
}

/// Claim a job as `token`. Returns the job, or `Null` when none matches.
async fn claim(c: &Client, token: &str, pool: &str, kinds: &[&str], lease: Option<i64>) -> (StatusCode, Value) {
    let mut body = json!({ "pool": pool, "kinds": kinds });
    if let Some(l) = lease {
        body["lease_seconds"] = json!(l);
    }
    let (s, v) = send(c, Method::POST, "/jobs/claim", token, Some(body)).await;
    (s, v["job"].clone())
}

#[tokio::test]
#[ignore = "requires PDM_E2E=1 and a live server"]
async fn e2e_agent_jobs_claim_progress_finish_and_lease() {
    if !enabled() {
        return;
    }
    let c = client();
    let key = Uuid::new_v4().simple().to_string();
    let pool = format!("cam-e2e-{key}");
    let other_pool = format!("{pool}-other");

    // 1. The capability is listed.
    let (s, v) = send(&c, Method::GET, "/capabilities", &admin_token(), None).await;
    assert!(s.is_success(), "capabilities: {s} {v}");
    let features = v["features"].as_array().expect("features array");
    assert!(
        features.iter().any(|f| f == "agent_jobs"),
        "agent_jobs is not listed: {v}"
    );

    let (a_id, a) = user_with_role(&c, &format!("a-{key}"), "editor").await;
    let (b_id, b) = user_with_role(&c, &format!("b-{key}"), "editor").await;
    let (c_id, cu) = user_with_role(&c, &format!("c-{key}"), "editor").await;
    let (_, viewer) = user_with_role(&c, &format!("v-{key}"), "viewer").await;
    let (_, operator) = user_with_role(&c, &format!("o-{key}"), "operator").await;

    // 2. An editor queues a job for the pool.
    let job1 = queue(&c, &a, "cam.build", &pool, json!({ "note": "first" })).await;
    let job1_id = job1["id"].as_str().expect("job id").to_string();
    assert_eq!(job1["status"], "queued", "{job1}");
    assert_eq!(job1["runner"], "agent", "{job1}");
    assert_eq!(job1["requested_by"], json!(a_id), "{job1}");

    // 3. A viewer and an operator cannot queue a job.
    for (name, tok) in [("viewer", &viewer), ("operator", &operator)] {
        let (s, v) = send(
            &c,
            Method::POST,
            "/jobs",
            tok,
            Some(json!({ "kind": "cam.build", "pool": pool })),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{name} queued a job: {s} {v}");
    }

    // 4. Claims match on pool and kind. A claim with the job's own pool and kind gets it, once.
    let (s, j) = claim(&c, &b, &other_pool, &["cam.build"], None).await;
    assert!(s.is_success() && j.is_null(), "another pool got a job: {s} {j}");
    let (s, j) = claim(&c, &b, &pool, &["cam.post"], None).await;
    assert!(s.is_success() && j.is_null(), "another kind got a job: {s} {j}");
    let (s, j) = claim(&c, &b, &pool, &["cam.build"], None).await;
    assert!(s.is_success(), "claim: {s} {j}");
    assert_eq!(j["id"], json!(job1_id), "{j}");
    assert_eq!(j["status"], "running", "{j}");
    assert_eq!(j["claimed_by"], json!(b_id), "{j}");
    assert!(j["lease_until"].is_string(), "the claim sets a lease: {j}");
    let (s, j) = claim(&c, &b, &pool, &["cam.build"], None).await;
    assert!(s.is_success() && j.is_null(), "a second claim got a job: {s} {j}");

    // 5. Progress: A does not hold the job (409), and B does.
    let progress_path = format!("/jobs/{job1_id}/progress");
    let (s, v) = send(&c, Method::POST, &progress_path, &a, Some(json!({ "progress": 10 }))).await;
    assert_eq!(s, StatusCode::CONFLICT, "a non-holder reported progress: {s} {v}");
    let (s, v) = send(
        &c,
        Method::POST,
        &progress_path,
        &b,
        Some(json!({ "progress": 40, "note": "Building" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "progress: {s} {v}");
    assert_eq!(v["cancel_requested"], false, "{v}");
    let got = job_of(&c, &a, &job1_id).await;
    assert_eq!(got["progress"], 40, "{got}");
    assert_eq!(got["progress_note"], "Building", "{got}");

    // 6. An end request reaches the holder on its next progress report. The finish settles it.
    let (s, v) = send(&c, Method::POST, &format!("/jobs/{job1_id}/cancel"), &a, None).await;
    assert_eq!(s, StatusCode::OK, "cancel: {s} {v}");
    let (s, v) = send(&c, Method::POST, &progress_path, &b, Some(json!({ "progress": 50 }))).await;
    assert_eq!(s, StatusCode::OK, "progress after cancel: {s} {v}");
    assert_eq!(v["cancel_requested"], true, "{v}");
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/jobs/{job1_id}/finish"),
        &b,
        Some(json!({ "ok": false, "error": "stopped" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "finish: {s} {v}");
    assert_eq!(v["job"]["status"], "cancelled", "an ended job settles to cancelled: {v}");

    // 7. A lease that runs out puts the job back in the queue. The next agent takes it.
    let job2 = queue(&c, &a, "cam.build", &pool, json!({ "note": "second" })).await;
    let job2_id = job2["id"].as_str().expect("job id").to_string();
    let (s, j) = claim(&c, &b, &pool, &["cam.build"], Some(10)).await;
    assert!(s.is_success() && j["id"] == json!(job2_id), "B claims job 2: {s} {j}");
    tokio::time::sleep(Duration::from_secs(12)).await;
    let (s, j) = claim(&c, &cu, &pool, &["cam.build"], None).await;
    assert!(s.is_success(), "claim after the lease: {s} {j}");
    assert_eq!(j["id"], json!(job2_id), "C gets the job whose lease ran out: {j}");
    assert_eq!(j["attempts"], 1, "the expired lease counts as one attempt: {j}");
    assert_eq!(j["claimed_by"], json!(c_id), "{j}");
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/jobs/{job2_id}/finish"),
        &cu,
        Some(json!({ "ok": true, "result": { "nc_programs": [] } })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "finish job 2: {s} {v}");
    assert_eq!(v["job"]["status"], "done", "{v}");
    let got = job_of(&c, &a, &job2_id).await;
    assert_eq!(got["status"], "done", "{got}");
    assert_eq!(got["result"], json!({ "nc_programs": [] }), "{got}");
    let (s, _) = send(&c, Method::POST, &format!("/jobs/{job2_id}/progress"), &cu, Some(json!({ "progress": 5 }))).await;
    assert_eq!(s, StatusCode::CONFLICT, "progress on a done job is refused");
    let (s, _) = send(
        &c,
        Method::POST,
        &format!("/jobs/{job2_id}/finish"),
        &cu,
        Some(json!({ "ok": true })),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "finish on a done job is refused");

    // 8. Six claims at once. Exactly one agent gets the job.
    let job3 = queue(&c, &a, "cam.build", &pool, json!({})).await;
    let job3_id = job3["id"].as_str().expect("job id").to_string();
    let kinds = ["cam.build"];
    let (r1, r2, r3, r4, r5, r6) = tokio::join!(
        claim(&c, &b, &pool, &kinds, None),
        claim(&c, &b, &pool, &kinds, None),
        claim(&c, &b, &pool, &kinds, None),
        claim(&c, &cu, &pool, &kinds, None),
        claim(&c, &cu, &pool, &kinds, None),
        claim(&c, &cu, &pool, &kinds, None),
    );
    let results = [r1, r2, r3, r4, r5, r6];
    let tokens = [&b, &b, &b, &cu, &cu, &cu];
    let mut winners = Vec::new();
    for (i, (s, j)) in results.iter().enumerate() {
        assert!(s.is_success(), "concurrent claim {i}: {s}");
        if !j.is_null() {
            assert_eq!(j["id"], json!(job3_id), "{j}");
            winners.push(i);
        }
    }
    assert_eq!(winners.len(), 1, "exactly one claim gets the job, got {winners:?}");
    let win = winners[0];
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/jobs/{job3_id}/finish"),
        tokens[win],
        Some(json!({ "ok": false, "error": "cleanup" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "finish job 3: {s} {v}");

    // 9. The server worker does not take an agent job.
    let job4 = queue(&c, &a, "design.analyze", &pool, json!({})).await;
    let job4_id = job4["id"].as_str().expect("job id").to_string();
    tokio::time::sleep(Duration::from_secs(5)).await;
    let got = job_of(&c, &a, &job4_id).await;
    assert_eq!(got["status"], "queued", "the server worker took an agent job: {got}");
    let (s, j) = claim(&c, &b, &pool, &["design.analyze"], None).await;
    assert!(s.is_success() && j["id"] == json!(job4_id), "claim job 4: {s} {j}");
    let (s, v) = send(
        &c,
        Method::POST,
        &format!("/jobs/{job4_id}/finish"),
        &b,
        Some(json!({ "ok": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "finish job 4: {s} {v}");
    assert_eq!(v["job"]["status"], "done", "{v}");

    // 10. Bad input answers 400 and names the field.
    let (s, v) = send(
        &c,
        Method::POST,
        "/jobs",
        &a,
        Some(json!({ "kind": "CAM", "pool": pool })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "an upper-case kind: {s} {v}");
    assert!(common::error_message(&v).contains("kind"), "the message names kind: {v}");
    let (s, v) = send(
        &c,
        Method::POST,
        "/jobs",
        &a,
        Some(json!({ "kind": "cam.build", "pool": pool, "payload": [1, 2] })),
    )
    .await;
    assert!(
        s == StatusCode::BAD_REQUEST || s == StatusCode::UNPROCESSABLE_ENTITY,
        "a payload that is an array: {s} {v}"
    );
    let (s, v) = send(
        &c,
        Method::POST,
        "/jobs/claim",
        &b,
        Some(json!({ "pool": pool, "kinds": ["cam.build"], "lease_seconds": 5 })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "a lease of 5 seconds: {s} {v}");
}

