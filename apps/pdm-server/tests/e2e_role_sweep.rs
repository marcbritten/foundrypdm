//! End-to-end sweep of the role policy (crates/pdm-api/src/roles.rs).
//!
//! The routes and the POLICY table are read from the source at compile time. Each write route
//! is called with a random UUID in every path parameter and an empty JSON body, once as each
//! role: viewer, operator, editor and admin.
//!
//! - A role below the route's least role must get the role refusal: 403 with "role or above".
//! - A role at or above the least role must not get that refusal, and must not get a 5xx.
//!   A 400, 404 or 422 is the expected answer for a random id or an empty body.
//!
//! Skipped: SCIM routes (their own token), routes that need no sign-in, `POST /auth/logout`
//! (it would sign out the caller), and, for a role that may reach them, routes that call out of
//! the server (update checks, mail, Onshape). A role below the least role still calls those.
//!
//! Requires:
//!   PDM_E2E=1
//!   PDM_E2E_BASE          (default http://127.0.0.1:8080)
//!   PDM_E2E_ADMIN_TOKEN   (an admin of a fresh organization)
//!
//! Run against a disposable server, never one people use. Empty bodies can create records with
//! default values.
//!
//!   cargo test -p pdm-server --test e2e_role_sweep -- --ignored

mod common;

use common::*;
use reqwest::StatusCode;
use serde_json::json;

/// Route parts that reach out of the server. A role at or above the least role skips these.
const OUTSIDE_EFFECTS: &[&str] = &[
    "/update",
    "/settings/mail",
    "/users/invite",
    "/password-link",
    "/integrations/",
    "/settings/onshape",
];

#[tokio::test]
#[ignore]
async fn e2e_every_write_route_refuses_each_lower_role() {
    if !enabled() {
        eprintln!("PDM_E2E not set; skipping");
        return;
    }
    let c = client();
    let key = uuid::Uuid::new_v4().to_string();

    // One user of each role, with a token each: (role, level, token).
    let mut roles: Vec<(&str, u8, String)> = Vec::new();
    for role in ["viewer", "operator", "editor", "admin"] {
        let (_, token) = user_with_role(&c, &key, role).await;
        roles.push((role, level(role), token));
    }

    let routes = registered_routes();
    let policy = policy_rows();
    assert!(routes.len() > 100, "found only {} routes", routes.len());

    let mut fails: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut calls = 0usize;
    let mut write_routes = 0usize;

    for (m, p) in &routes {
        if m.as_str() == "GET" || m.as_str() == "HEAD" {
            continue;
        }
        write_routes += 1;
        if p.starts_with("/scim") || no_sign_in(p) || p.as_str() == "/auth/logout" {
            skipped.push(format!("{m} {p}"));
            continue;
        }
        let Some((_, _, need_name)) = policy.iter().find(|(pm, pp, _)| pm == m && pp == p) else {
            fails.push(format!("{m} {p}: no POLICY row"));
            continue;
        };
        let need = level(need_name);
        if need == 0 {
            // Public: no role applies, and the route needs no token.
            skipped.push(format!("{m} {p} (public)"));
            continue;
        }
        for (role, lvl, token) in &roles {
            if *lvl >= need && OUTSIDE_EFFECTS.iter().any(|s| p.contains(s)) {
                skipped.push(format!("{m} {p} as {role} (calls out of the server)"));
                continue;
            }
            calls += 1;
            let path = fill_with(p, |_| random_id());
            let (status, text) = raw(&c, method(m), &path, token, Some(json!({}))).await;
            let body: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
            let msg = error_message(&body);
            let role_refusal = status == StatusCode::FORBIDDEN && msg.contains("role or above");
            if *lvl < need {
                if !role_refusal {
                    fails.push(format!(
                        "{m} {p} as {role} (level {lvl}), needs {need_name}: got {status} {msg:?}"
                    ));
                }
            } else if role_refusal || status.is_server_error() {
                fails.push(format!(
                    "{m} {p} as {role} (level {lvl}), needs {need_name}: got {status} {msg:?}"
                ));
            }
        }
    }

    // Every POLICY row must name a route that exists.
    for (pm, pp, _) in &policy {
        if !routes.iter().any(|(rm, rp)| rm == pm && rp == pp) {
            fails.push(format!("{pm} {pp}: POLICY row with no route"));
        }
    }

    eprintln!(
        "role sweep: {} routes, {write_routes} write routes, {calls} calls, {} skipped",
        routes.len(),
        skipped.len()
    );
    for s in &skipped {
        eprintln!("skipped: {s}");
    }
    assert!(
        fails.is_empty(),
        "{} failures in {calls} calls:\n{}",
        fails.len(),
        fails.join("\n")
    );
}
