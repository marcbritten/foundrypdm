//! End-to-end sweep of what an outside account may reach (crates/pdm-api/src/outside.rs).
//!
//! Setup: two projects, A and B. The outside account is a member of A only. B holds a canary,
//! a unique project name and an item description with the same text.
//!
//! - Every route the API serves that is not in `ALLOWED` answers 403 with "not available to
//!   outside accounts", for every method, with random UUIDs.
//! - Every route in `ALLOWED` that names a project, item or version answers 404 for B's ids,
//!   with the same words as for a random id (only the id differs), never 2xx.
//! - The allowed routes with no id (`/me`, `/me/settings`, `/projects`) answer 2xx.
//! - Positive controls: the account sees A and its items, and can download A's file.
//! - No answer the outside account received holds the canary text.
//!
//! Not called: `POST /auth/logout` (it would sign out the outside account), and the account's
//! own writes (`POST /me/password`, `PUT /me/settings`), which change only its own account.
//! SCIM and routes that need no sign-in are skipped, as in `e2e_role_sweep`.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE          (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN   (an admin of a fresh organization)
//!
//! Run against a disposable server, never one people use. It creates projects, items and an
//! outside account.
//!
//!   cargo test -p pdm-server --test e2e_outside_sweep -- --ignored

mod common;

use common::*;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

#[tokio::test]
#[ignore]
async fn e2e_outside_account_reaches_only_its_project() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let key = uuid::Uuid::new_v4().to_string();
    let admin = admin_token();
    let canary = format!("canary-{key}");

    // Projects A (the outside account's) and B (the canary). Items with one version each.
    let (s, v) = send(&c, Method::POST, "/projects", &admin, Some(json!({ "name": format!("outside-a-{key}") }))).await;
    assert!(s.is_success(), "project A: {s} {v}");
    let a = v["project"]["id"].as_str().expect("project A id").to_string();
    let (s, v) = send(&c, Method::POST, "/projects", &admin, Some(json!({ "name": format!("{canary} other") }))).await;
    assert!(s.is_success(), "project B: {s} {v}");
    let b = v["project"]["id"].as_str().expect("project B id").to_string();
    let (a_item, a_version) = item_with_version(&c, &admin, &a, &format!("outside-a-{key} part")).await;
    let (b_item, b_version) = item_with_version(&c, &admin, &b, &format!("{canary} item")).await;

    let (outside_id, outside_token) = outside_user(&c, &key).await;
    let (s, v) = send(&c, Method::PUT, &format!("/projects/{a}/members/{outside_id}"), &admin, None).await;
    assert!(s.is_success(), "member of A: {s} {v}");

    // Setup check: staff see the canary, so its absence later means something.
    let (s, text) = raw(&c, Method::GET, &format!("/projects/{b}/items"), &admin, None).await;
    assert!(
        s.is_success() && text.to_lowercase().contains(canary.as_str()),
        "staff see the canary in B: {s}"
    );

    let mut fails: Vec<String> = Vec::new();
    // Every text the outside account was sent: (route, body).
    let mut bodies: Vec<(String, String)> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut calls = 0usize;

    let routes = registered_routes();
    let allowed = allowed_rows();
    assert!(routes.len() > 100, "found only {} routes", routes.len());

    for (m, p) in &routes {
        if no_sign_in(p) || p.starts_with("/scim") || p.as_str() == "/auth/logout" {
            skipped.push(format!("{m} {p}"));
            continue;
        }
        let verb = method(m);
        let body = if m.as_str() == "GET" { None } else { Some(json!({})) };
        let is_allowed = allowed.iter().any(|(am, ap)| am == m && ap == p);

        if !is_allowed {
            let path = fill_with(p, |_| random_id());
            let (s, text) = raw(&c, verb, &path, &outside_token, body).await;
            calls += 1;
            let msg = error_message(&serde_json::from_str(&text).unwrap_or(Value::Null));
            bodies.push((format!("{m} {p}"), text));
            if s != StatusCode::FORBIDDEN || !msg.contains("not available to outside accounts") {
                fails.push(format!("{m} {p} (not allowlisted): got {s} {msg:?}"));
            }
            continue;
        }

        let names_one = ["{project_id}", "{item_id}", "{version_id}"].iter().any(|n| p.contains(n));
        if names_one {
            // A random id, and B's ids. Both must answer the same way, once the id is hidden.
            let rnd = random_id();
            let random_path = fill_with(p, |_| rnd.clone());
            let (s_r, t_r) = raw(&c, verb.clone(), &random_path, &outside_token, None).await;
            let b_path = fill_with(p, |name| match name {
                "project_id" => b.clone(),
                "item_id" => b_item.clone(),
                "version_id" => b_version.clone(),
                other => other.to_string(),
            });
            let (s_b, t_b) = raw(&c, verb.clone(), &b_path, &outside_token, None).await;
            calls += 2;
            bodies.push((format!("{m} {p} (random ids)"), t_r.clone()));
            bodies.push((format!("{m} {p} (B ids)"), t_b.clone()));

            let norm_r = t_r.replace(&rnd, "ID");
            let norm_b = t_b.replace(&b, "ID").replace(&b_item, "ID").replace(&b_version, "ID");
            let not_found_or_forbidden = s_b == StatusCode::NOT_FOUND || s_b == StatusCode::FORBIDDEN;
            if !not_found_or_forbidden {
                fails.push(format!("{m} {p} with B's ids: got {s_b}, expected 404 or 403"));
            }
            if s_b != s_r || norm_b != norm_r {
                fails.push(format!(
                    "{m} {p}: B's ids answer {s_b} {norm_b:?}, a random id answers {s_r} {norm_r:?}"
                ));
            }
        } else if m.as_str() == "GET" {
            // Allowed with no id: the account's own data and its project list.
            let (s, text) = raw(&c, verb, p, &outside_token, None).await;
            calls += 1;
            bodies.push((format!("{m} {p}"), text));
            if !s.is_success() {
                fails.push(format!("{m} {p}: got {s}, expected 2xx"));
            }
        } else {
            skipped.push(format!("{m} {p} (the account's own write)"));
        }
    }

    // Positive controls: what the account may see, it sees.
    let (s, text) = raw(&c, Method::GET, "/projects", &outside_token, None).await;
    if !(s.is_success() && text.contains(&format!("outside-a-{key}"))) {
        fails.push(format!("GET /projects: the account should see project A, got {s}"));
    }
    bodies.push(("GET /projects (control)".into(), text));
    let (s, text) = raw(&c, Method::GET, &format!("/projects/{a}/items"), &outside_token, None).await;
    if !(s.is_success() && text.contains(&a_item)) {
        fails.push(format!("GET /projects/A/items: should list A's item, got {s}"));
    }
    bodies.push(("GET /projects/A/items (control)".into(), text));
    let (s, text) = raw(&c, Method::GET, &format!("/items/{a_item}"), &outside_token, None).await;
    if !s.is_success() {
        fails.push(format!("GET /items/A: should answer 2xx, got {s}"));
    }
    bodies.push(("GET /items/A (control)".into(), text));
    let (s, _) = raw(&c, Method::GET, &format!("/versions/{a_version}/blob"), &outside_token, None).await;
    if !s.is_success() {
        fails.push(format!("GET A's version blob: should answer 2xx, got {s}"));
    }

    // Nothing the account was sent may hold the canary.
    for (route, text) in &bodies {
        if text.to_lowercase().contains(canary.as_str()) {
            fails.push(format!("{route}: the answer holds the canary text"));
        }
    }

    eprintln!(
        "outside sweep: {} routes, {calls} calls, {} bodies checked, {} skipped",
        routes.len(),
        bodies.len(),
        skipped.len()
    );
    for s in &skipped {
        eprintln!("skipped: {s}");
    }
    assert!(
        fails.is_empty(),
        "{} failures:\n{}",
        fails.len(),
        fails.join("\n")
    );
}
