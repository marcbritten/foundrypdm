//! End-to-end sweeps of the role policy (crates/pdm-api/src/roles.rs).
//!
//! The routes and the POLICY table are read from the source at compile time. Two tests:
//!
//! - `e2e_every_write_route_refuses_each_lower_role`: each write route is called with a random
//!   UUID in every path parameter and an empty JSON body, once as each role: viewer, operator,
//!   editor and admin.
//! - `e2e_every_read_route_refuses_each_lower_role`: each GET route is called with a random UUID
//!   in every path parameter and no body, once as each role. A GET with no POLICY row needs the
//!   viewer role. Three GET routes have no POLICY row but check the role in the handler:
//!   GET /settings/mail and GET /settings/onshape (admin), and GET /host-admins (a host admin,
//!   so every role of the sweep is refused). `HANDLER_CHECKED_READS` lists them.
//!
//! In both tests:
//!
//! - A role below the route's least role must get a role refusal: 403 with "role or above" (the
//!   role middleware), or the text of a handler's own role check ("requires role", "admin only"
//!   or "only a host admin").
//! - A role at or above the least role must not get a role refusal, and must not get a 5xx.
//!   A 400, 404 or 422 is the expected answer for a random id or an empty body.
//!
//! Skipped: SCIM routes (their own token), routes that need no sign-in, and POST /auth/logout
//! (it would sign out the caller). The read test also skips GET /events/stream, which never ends.
//! Routes that call out of the server are skipped for a role at or above the least role. A role
//! below the least role still calls them.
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

/// Route parts that reach out of the server, for the read test. This is `OUTSIDE_EFFECTS` without
/// `/settings/mail` and `/settings/onshape`: their GET routes only read the saved settings, and
/// they check the admin role in the handler, so the read test must call them.
const READ_OUTSIDE_EFFECTS: &[&str] = &["/update", "/users/invite", "/password-link", "/integrations/"];

/// Routes that stream and never end. The client times out after 30 seconds, so these are not
/// called. The only one is GET /events/stream (`events::stream`, an SSE response).
const STREAMING: &[&str] = &["/events/stream"];

/// GET routes that have no POLICY row but check the role in their handler: (route, least role).
/// The role middleware lets every role reach them as viewer, and the handler refuses. Level 5 is a
/// host admin, which no role of this sweep is, so every role must be refused there.
const HANDLER_CHECKED_READS: &[(&str, &str, u8)] = &[
    ("/settings/mail", "Admin (handler)", 4),
    ("/settings/onshape", "Admin (handler)", 4),
    ("/settings/retention", "Admin (handler)", 4),
    ("/settings/tools/{tool}/versions", "host admin (handler)", 5),
    ("/host-admins", "host admin (handler)", 5),
    ("/service-accounts", "Admin (handler)", 4),
    ("/service-accounts/{service_account_id}/tokens", "Admin (handler)", 4),
];

/// Whether a refusal is a role refusal: the role middleware, or a handler's own role check.
fn is_role_refusal(status: StatusCode, msg: &str) -> bool {
    status == StatusCode::FORBIDDEN
        && (msg.contains("role or above")
            || msg.contains("requires role")
            || msg.contains("admin only")
            || msg.contains("only a host admin"))
}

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

#[tokio::test]
#[ignore]
async fn e2e_every_read_route_refuses_each_lower_role() {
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
    let mut read_routes = 0usize;

    for (m, p) in &routes {
        if m.as_str() != "GET" {
            continue;
        }
        read_routes += 1;
        if p.starts_with("/scim") || no_sign_in(p) || STREAMING.contains(&p.as_str()) {
            skipped.push(format!("GET {p}"));
            continue;
        }
        // A GET with no POLICY row needs the viewer role, unless its handler checks the role.
        let policy_need = policy
            .iter()
            .find(|(pm, pp, _)| pm == "GET" && pp == p)
            .map(|(_, _, n)| n.clone());
        let handler_need = HANDLER_CHECKED_READS.iter().find(|(hp, _, _)| hp == p);
        let (need_name, need) = match (policy_need, handler_need) {
            (Some(n), _) => {
                let l = level(&n);
                (n, l)
            }
            (None, Some((_, n, l))) => (n.to_string(), *l),
            (None, None) => ("Viewer".to_string(), level("Viewer")),
        };
        if need == 0 {
            // Public: no role applies, and the route needs no token.
            skipped.push(format!("GET {p} (public)"));
            continue;
        }
        for (role, lvl, token) in &roles {
            if *lvl >= need && READ_OUTSIDE_EFFECTS.iter().any(|s| p.contains(s)) {
                skipped.push(format!("GET {p} as {role} (calls out of the server)"));
                continue;
            }
            calls += 1;
            let path = fill_with(p, |_| random_id());
            let (status, text) = raw(&c, method("GET"), &path, token, None).await;
            let body: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
            let msg = error_message(&body);
            let refusal = is_role_refusal(status, &msg);
            if *lvl < need {
                if !refusal {
                    fails.push(format!(
                        "GET {p} as {role} (level {lvl}), needs {need_name}: got {status} {msg:?}"
                    ));
                }
            } else if refusal || status.is_server_error() {
                fails.push(format!(
                    "GET {p} as {role} (level {lvl}), needs {need_name}: got {status} {msg:?}"
                ));
            }
        }
    }

    // Every GET POLICY row and every handler-checked read must name a route that exists.
    for (pm, pp, _) in policy.iter().filter(|(pm, _, _)| pm == "GET") {
        if !routes.iter().any(|(rm, rp)| rm == pm && rp == pp) {
            fails.push(format!("GET {pp}: POLICY row with no route"));
        }
    }
    for (hp, _, _) in HANDLER_CHECKED_READS {
        if !routes.iter().any(|(rm, rp)| rm == "GET" && rp == hp) {
            fails.push(format!("GET {hp}: handler-checked read with no route"));
        }
    }

    eprintln!(
        "read sweep: {} routes, {read_routes} GET routes, {calls} calls, {} skipped",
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
