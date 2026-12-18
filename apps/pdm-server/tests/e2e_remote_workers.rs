//! End-to-end check of the worker registry and the job-kind filter (issue #135:
//! remote Servers / Containers for Dutchman, Solidcraft, artcraft, camcraft).
//!
//! Every worker process beats into the `workers` table; `GET /system-info`
//! lists the workers for host admins only, with the job kinds each claims and
//! how many jobs it holds. A worker claims only the kinds it lists
//! (`PDM_WORKER_KINDS`), so a kind can be routed to a worker on another server
//! or container.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE              (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN       a host admin (on a new server: its first admin)
//!   PDM_E2E_DATABASE_URL      (optional) the server's database, for the
//!                             registry round-trip and the claim-filter check
//!
//! Run against a disposable server, never one people use: it claims and
//! settles test jobs of its own.

use pdm_db::{claim_jobs, enqueue_job, list_workers, upsert_worker};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;

fn base() -> String {
    std::env::var("PDM_E2E_BASE").unwrap_or_else(|_| "http://127.0.0.1:8080".into())
}

fn admin_token() -> String {
    std::env::var("PDM_E2E_ADMIN_TOKEN").expect("PDM_E2E_ADMIN_TOKEN must be set")
}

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
    (status, r.json().await.unwrap_or(Value::Null))
}

/// A new viewer of the host admin's organization, and a token for them.
async fn viewer_token(c: &Client, key: &str) -> String {
    let (s, v) = send(
        c,
        Method::POST,
        "/users",
        &admin_token(),
        Some(json!({ "email": format!("viewer-{key}@test.invalid"), "role": "viewer" })),
    )
    .await;
    assert!(s.is_success(), "create viewer: {s}");
    let id = v["user"]["id"].as_str().expect("user id").to_string();
    let (s, v) = send(
        c,
        Method::POST,
        &format!("/users/{id}/tokens"),
        &admin_token(),
        Some(json!({ "name": "e2e-remote-workers" })),
    )
    .await;
    assert!(s.is_success(), "token for viewer: {s}");
    v["token"].as_str().expect("token").to_string()
}

#[tokio::test]
#[ignore]
async fn e2e_workers_visible_to_host_admins_only() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    let key = uuid::Uuid::new_v4().simple().to_string();

    // The host admin sees the worker registry: who claims jobs, what kinds,
    // how many jobs it holds and whether it is beating.
    let (s, v) = send(&c, Method::GET, "/system-info", &admin_token(), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["host_details"], json!(true), "{v}");
    let workers = v["workers"]
        .as_array()
        .expect("host admin gets the workers array")
        .clone();
    for w in &workers {
        assert!(w["name"].is_string(), "worker name: {w}");
        assert!(w["kinds"].is_array(), "worker kinds: {w}");
        assert!(w["online"].is_boolean(), "worker online state: {w}");
        assert!(w["running"].is_i64(), "worker running count: {w}");
        assert!(w["last_seen"].is_string(), "worker last beat: {w}");
    }
    // The list is ordered by the most recent beat, so its first row is the
    // worker that beat last — online on any stack with a running worker.
    if let Some(w) = workers.first() {
        assert_eq!(w["online"], json!(true), "the most recent beat is online: {w}");
    }

    // Everyone else: no worker registry at all.
    let (s, v) = send(&c, Method::GET, "/system-info", &viewer_token(&c, &key).await, None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["host_details"], json!(false), "{v}");
    assert!(v.get("workers").is_none(), "a viewer must not get the workers: {v}");
}

#[tokio::test]
#[ignore]
async fn e2e_worker_registry_and_kind_filter() {
    if std::env::var("PDM_E2E").ok().as_deref() != Some("1") {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let Ok(url) = std::env::var("PDM_E2E_DATABASE_URL") else {
        eprintln!("PDM_E2E_DATABASE_URL not set: the registry and claim-filter checks are skipped");
        return;
    };
    let pool = sqlx::PgPool::connect(&url).await.expect("PDM_E2E_DATABASE_URL");

    let org_id: Option<uuid::Uuid> =
        sqlx::query_scalar("SELECT id FROM organizations ORDER BY created_at LIMIT 1")
            .fetch_optional(&pool)
            .await
            .expect("organizations query");
    let Some(org_id) = org_id else {
        eprintln!("no organization on this server: the claim-filter check is skipped");
        return;
    };

    // The registry round-trip: a worker registers, refreshes its row and is
    // listed with what it claimed; its row goes away with the delete.
    let kinds = vec!["cad.solidcraft".to_string(), "onshape.import".to_string()];
    upsert_worker(&pool, "e2e-remote-worker", &kinds, "e2e-build", "e2e-host")
        .await
        .expect("upsert_worker");
    let listed = list_workers(&pool).await.expect("list_workers");
    let me = listed
        .iter()
        .find(|w| w.name == "e2e-remote-worker")
        .expect("the registered worker is listed");
    assert_eq!(me.kinds, kinds);
    assert_eq!(me.build, "e2e-build");
    assert_eq!(me.host, "e2e-host");
    let first_seen = me.last_seen;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    upsert_worker(&pool, "e2e-remote-worker", &kinds, "e2e-build", "e2e-host")
        .await
        .expect("upsert_worker (heartbeat)");
    let listed = list_workers(&pool).await.expect("list_workers");
    let me = listed
        .iter()
        .find(|w| w.name == "e2e-remote-worker")
        .expect("the registered worker is listed after the heartbeat");
    assert!(
        me.last_seen > first_seen,
        "the heartbeat moved last_seen: {} <= {}",
        me.last_seen,
        first_seen
    );
    sqlx::query("DELETE FROM workers WHERE name = 'e2e-remote-worker'")
        .execute(&pool)
        .await
        .expect("registry cleanup");

    // The claim filter: a job of a kind the claiming worker does not list stays
    // queued; the worker that lists it claims it. The task cap counts per
    // worker, so these claims are never short of slots by the stack's load.
    // The server's own worker claims every kind when it has no filter and
    // settles unknown kinds at once, so it can race for the test job — retry
    // with a fresh job until this test's claim wins.
    let other_kinds = vec!["e2e.test.other".to_string()];
    let my_kinds = vec!["e2e.test.kind".to_string()];
    let mut won = false;
    for attempt in 0..12 {
        let job = enqueue_job(&pool, org_id, "e2e.test.kind", &json!({}))
            .await
            .expect("enqueue_job");
        // A worker limited to other kinds must not claim it.
        let other = claim_jobs(&pool, "e2e-other-worker", Some(&other_kinds), 5, 64)
            .await
            .expect("claim_jobs (other kinds)");
        assert!(
            !other.iter().any(|j| j.id == job.id),
            "a worker for other kinds claimed {}",
            job.kind
        );
        // The worker that lists the kind claims it, under its own name.
        let mine = claim_jobs(&pool, "e2e-remote-worker", Some(&my_kinds), 5, 64)
            .await
            .expect("claim_jobs (my kinds)");
        if mine.iter().any(|j| j.id == job.id) {
            let locked: String =
                sqlx::query_scalar("SELECT locked_by FROM jobs WHERE id = $1")
                    .bind(job.id)
                    .fetch_one(&pool)
                    .await
                    .expect("locked_by query");
            assert_eq!(locked, "e2e-remote-worker", "the claim names the worker");
            // Settle the test job so it does not sit in `running` on this server.
            sqlx::query(
                "UPDATE jobs SET status = 'failed', last_error = 'e2e cleanup', updated_at = now()
                 WHERE id = $1 AND status = 'running'",
            )
            .bind(job.id)
            .execute(&pool)
            .await
            .expect("settle test job");
            won = true;
            break;
        }
        eprintln!(
            "attempt {attempt}: the server's own worker claimed the unfiltered test job first; retrying"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    assert!(
        won,
        "the server's worker kept claiming the test jobs; the retry window is too small"
    );
}