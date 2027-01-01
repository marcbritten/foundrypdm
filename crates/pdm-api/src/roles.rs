//! Who may call which route: the least role for each write route, checked after routing.
//!
//! - One table ([`POLICY`]) names the least role for each route that changes data. A handler's
//!   own check can only make a route stricter.
//! - The middleware fails closed. A write route that is not in the table is refused, so a new
//!   route cannot skip the check. Reads not in the table need the viewer role.
//! - Roles: viewer < operator < editor < admin. Upstream's handlers check the same roles with
//!   `routes::require_role` and `routes::require_admin`.
//! - A token with no user behind it (a service account) meets the viewer role only, except on the
//!   write-back routes an integration owns (issue #156 part 3), which the scope gate lists in
//!   `scopes::SCOPED_ROUTES`: there the role check steps aside and the scope gate decides.
//! - Requests that the auth middleware lets through without a token (sign-in, health) carry no
//!   caller, so they pass here.

use crate::auth::Authed;
use crate::error::AppError;
use crate::scopes;
use axum::extract::{MatchedPath, Request};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;
use pdm_core::PdmError;

/// The least role a route needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Need {
    /// Anyone, with or without a token.
    Public,
    /// Any caller the auth middleware admits.
    Viewer,
    /// Shop-floor records: production and print job status, inspections.
    Operator,
    Editor,
    Admin,
}

impl Need {
    fn name(self) -> &'static str {
        match self {
            Need::Public => "public",
            Need::Viewer => "viewer",
            Need::Operator => "operator",
            Need::Editor => "editor",
            Need::Admin => "admin",
        }
    }
}

/// The level a user's role gives. An unknown role gives only `Public`.
fn level(role: &str) -> Need {
    match role {
        "viewer" => Need::Viewer,
        "operator" => Need::Operator,
        "editor" => Need::Editor,
        "admin" => Need::Admin,
        _ => Need::Public,
    }
}

use Need::{Admin, Editor, Operator, Public, Viewer};

/// The least role for every write route, by method and route pattern exactly as
/// `routes::api_router` and `branding::router` register them.
///
/// Each entry matches the check the handler already makes. Where a handler makes no role
/// check, the entry is a choice of this table, and the handler's comment names it.
pub const POLICY: &[(&str, &str, Need)] = &[
    // Signing in and out, and one's own account.
    ("POST", "/auth/login", Public),
    // First-run setup: the server has no accounts yet, so no one is signed in. The handler
    // checks the one-time setup code itself and locks itself after the first admin (setup.rs).
    ("POST", "/setup", Public),
    // Company sign-in: the config, the start, the provider's return and the collect. No one is signed in yet.
    ("GET", "/auth/oidc/config", Public),
    ("POST", "/auth/oidc/start", Public),
    ("GET", "/auth/oidc/callback", Public),
    ("GET", "/auth/oauth/mail/callback", Public),
    ("POST", "/auth/oidc/collect", Public),
    // Leaver sync: the identity provider's SCIM writes. The routes sit outside the layers of this
    // table and check the SCIM token themselves, so no user role applies (like /auth/oidc/start).
    ("POST", "/scim/v2/Users", Public),
    ("PUT", "/scim/v2/Users/{id}", Public),
    ("PATCH", "/scim/v2/Users/{id}", Public),
    ("DELETE", "/scim/v2/Users/{id}", Public),
    ("POST", "/scim/v2/Groups", Public),
    ("PUT", "/scim/v2/Groups/{id}", Public),
    ("PATCH", "/scim/v2/Groups/{id}", Public),
    ("DELETE", "/scim/v2/Groups/{id}", Public),
    // One-time password links, used before any sign-in. The routes check the link itself.
    ("POST", "/auth/password-link/check", Public),
    ("POST", "/auth/password-link", Public),
    // Desktop client sign-in. The client's two calls are public: no one is signed in yet. Approving
    // and refusing are for a signed-in user, who decides for their own desktop client.
    ("POST", "/auth/device/start", Public),
    ("POST", "/auth/device/token", Public),
    ("POST", "/auth/device/{user_code}/approve", Viewer),
    ("POST", "/auth/device/{user_code}/deny", Viewer),
    ("POST", "/auth/logout", Viewer),
    // A user revokes one of their own tokens (for example, after a lost PC).
    ("DELETE", "/me/tokens/{token_id}", Viewer),
    ("POST", "/me/password", Viewer),
    ("PUT", "/me/settings", Viewer),
    ("PUT", "/me/menu", Viewer),
    ("DELETE", "/me/menu", Viewer),
    // A user's own unit overrides (Settings › Units): the caller writes their own row.
    ("PUT", "/me/units", Viewer),
    // Calculations that store nothing.
    ("POST", "/gcode/parse", Viewer),
    ("POST", "/laser-nests/validate", Viewer),
    // A short-lived link to a version the caller may already read.
    ("POST", "/versions/{version_id}/design-link", Viewer),
    // An assignee may decide, and so may an editor or admin. The handler checks which.
    ("POST", "/approvals/{request_id}/decide", Viewer),
    // Shop-floor records: operators and above.
    ("POST", "/print-jobs/{id}/status", Operator),
    ("POST", "/production-jobs/{id}/status", Operator),
    ("POST", "/inspections", Operator),
    // Comments and checkout. The handler checks only that a user is signed in. Comments stay open
    // to viewers, because approvers are often viewers. Undoing a checkout needs the editor role.
    ("POST", "/items/{item_id}/comments", Viewer),
    ("DELETE", "/items/{item_id}/checkout", Editor),
    // Handoff requests (issue #189): any signed-in caller may ask the holder to hand a
    // checked-out item over. The handlers check beyond this who may answer (the holder) or cancel
    // (the requester).
    ("POST", "/items/{item_id}/handoff", Viewer),
    ("POST", "/items/{item_id}/handoffs/{request_id}/reply", Viewer),
    ("DELETE", "/items/{item_id}/handoffs/{request_id}", Viewer),
    // Projects and folders. Deleting a project is an editor action, as the handler checks.
    ("POST", "/projects", Editor),
    ("PATCH", "/projects/{project_id}", Editor),
    ("DELETE", "/projects/{project_id}", Editor),
    ("PUT", "/projects/{project_id}/external-ids/{system}", Editor),
    ("DELETE", "/projects/{project_id}/external-ids/{system}", Editor),
    ("PATCH", "/projects/{project_id}/archive", Editor),
    ("PATCH", "/projects/{project_id}/unarchive", Editor),
    // A project back to the versions it held at a chosen time, as new check-ins.
    ("POST", "/projects/{project_id}/restore-as-of", Editor),
    ("PUT", "/projects/{project_id}/main-assembly", Editor),
    ("PUT", "/projects/{project_id}/onshape-folder", Editor),
    ("POST", "/projects/{project_id}/onshape-folder/sync", Editor),
    ("POST", "/projects/{project_id}/onshape-folder/sync/end", Editor),
    ("POST", "/projects/{project_id}/onshape-import", Editor),
    ("POST", "/projects/{project_id}/items", Editor),
    // A new item at a project path. Viewers read paths. Only an editor adds an item.
    ("POST", "/items/by-path", Editor),
    ("POST", "/projects/{project_id}/folders", Editor),
    // Items, files and versions.
    ("PUT", "/items/{item_id}", Editor),
    ("DELETE", "/items/{item_id}", Editor),
    ("PATCH", "/items/{item_id}/lifecycle", Editor),
    ("PATCH", "/items/{item_id}/archive", Editor),
    ("PATCH", "/items/{item_id}/unarchive", Editor),
    ("POST", "/items/{item_id}/checkout", Editor),
    ("POST", "/items/{item_id}/checkin", Editor),
    ("POST", "/items/{item_id}/relink", Editor),
    ("PUT", "/items/{item_id}/properties/{key}", Editor),
    ("DELETE", "/items/{item_id}/properties/{key}", Editor),
    // The ERP write-back (issue #156 part 3): an editor user or an integration token with the
    // `erp.write` scope writes them. The role middleware steps aside for a scoped token on these
    // routes and the scope gate decides (see `role_middleware`).
    ("PUT", "/items/{item_id}/external-ids/{system}", Editor),
    ("DELETE", "/items/{item_id}/external-ids/{system}", Editor),
    ("PUT", "/releases/{revision_id}/sync/{system}", Editor),
    ("POST", "/items/{item_id}/release", Editor),
    ("POST", "/items/{item_id}/documents", Editor),
    ("DELETE", "/items/{item_id}/documents/{document_id}", Editor),
    ("POST", "/items/{item_id}/document-links", Editor),
    ("DELETE", "/items/{item_id}/document-links/{document_id}", Editor),
    ("POST", "/items/{item_id}/sheet-metal", Editor),
    ("POST", "/items/{item_id}/flat-pattern", Editor),
    ("POST", "/items/{item_id}/flat-pattern/generate", Editor),
    ("POST", "/items/{item_id}/router-part", Editor),
    ("POST", "/items/{item_id}/outputs/regenerate", Editor),
    // A production package. The route itself is a read that any signed-in caller may run (a
    // viewer packages the outputs that already exist); the handler only lets an editor or admin
    // queue the generation of a missing output, so the write half is stricter than this row.
    ("POST", "/packages", Viewer),
    ("PUT", "/blobs", Editor),
    ("PUT", "/versions/{version_id}/thumbnail", Editor),
    ("POST", "/versions/{version_id}/solidcraft", Editor),
    ("POST", "/versions/{version_id}/preview", Editor),
    ("POST", "/versions/{version_id}/model", Editor),
    // Approvals and integrations.
    ("POST", "/approvals", Editor),
    ("POST", "/integrations/onshape/send", Editor),
    // Service accounts (issue #156): an org admin creates the account an outside system signs
    // in with, issues and revokes its tokens. The token itself carries only the integration
    // scopes (see `scopes`); these routes are user routes and need the admin role.
    ("POST", "/service-accounts", Admin),
    ("DELETE", "/service-accounts/{service_account_id}", Admin),
    ("POST", "/service-accounts/{service_account_id}/tokens", Admin),
    ("DELETE", "/service-accounts/{service_account_id}/tokens/{token_id}", Admin),
    // Release messages (issue #156 part 2): an org admin registers the endpoints that get signed
    // release messages, and reads and retries the deliveries. The handlers check the admin role too.
    ("GET", "/release-messages/endpoints", Admin),
    ("POST", "/release-messages/endpoints", Admin),
    ("PATCH", "/release-messages/endpoints/{endpoint_id}", Admin),
    ("DELETE", "/release-messages/endpoints/{endpoint_id}", Admin),
    ("POST", "/release-messages/endpoints/{endpoint_id}/secret", Admin),
    ("POST", "/release-messages/endpoints/{endpoint_id}/test", Admin),
    ("GET", "/release-messages/deliveries", Admin),
    ("POST", "/release-messages/deliveries/{delivery_id}/retry", Admin),
    // Shop and manufacturing data.
    ("POST", "/machines", Editor),
    ("POST", "/tools", Editor),
    ("PUT", "/tools/{id}", Editor),
    ("DELETE", "/tools/{id}", Editor),
    ("POST", "/tools/{id}/cutting-data", Editor),
    ("PUT", "/tools/{id}/cutting-data/{cid}", Editor),
    ("DELETE", "/tools/{id}/cutting-data/{cid}", Editor),
    ("POST", "/tools/{id}/documents", Editor),
    ("DELETE", "/tools/{id}/documents/{doc_id}", Editor),
    ("POST", "/post-processors", Editor),
    ("POST", "/mfg-setups", Editor),
    ("POST", "/cam-projects", Editor),
    ("POST", "/cam-projects/{id}/events", Editor),
    ("POST", "/nc-programs", Editor),
    ("POST", "/nc-programs/{id}/release", Editor),
    ("POST", "/nc-programs/{id}/withdraw", Editor),
    ("GET", "/nc-programs/{id}/pulls", Editor),
    ("POST", "/nc-programs/{id}/floor-edits", Viewer),
    ("GET", "/nc-programs/{id}/floor-edits", Editor),
    ("POST", "/production-jobs", Editor),
    ("POST", "/print-jobs", Editor),
    ("POST", "/sheet-metal", Editor),
    ("POST", "/sheet-materials", Editor),
    ("POST", "/laser-nests", Editor),
    ("POST", "/laser-nests/{id}/cancel", Editor),
    ("POST", "/laser-nests/{id}/rerun", Editor),
    // Ending a background job: queued ones settle at once, running ones are killed by the worker.
    ("POST", "/jobs/{id}/cancel", Editor),
    // Agent jobs: queue, claim, report progress, and finish. The agent of an editor runs them.
    ("POST", "/jobs", Editor),
    ("POST", "/jobs/claim", Editor),
    ("POST", "/runners/report", Editor),
    ("GET", "/runners", Editor),
    ("POST", "/jobs/{id}/progress", Editor),
    ("POST", "/jobs/{id}/finish", Editor),
    // Users, tokens and settings. Host-wide settings need a host admin, as the handler checks.
    ("POST", "/users", Admin),
    ("POST", "/users/invite", Admin),
    ("PUT", "/users/{user_id}", Admin),
    ("POST", "/users/{user_id}/password", Admin),
    ("POST", "/users/{user_id}/password-link", Admin),
    ("DELETE", "/users/{user_id}/sign-in-lock", Admin),
    ("POST", "/users/{user_id}/tokens", Admin),
    // Outside accounts and project members. The handlers check the admin role too.
    ("PUT", "/users/{user_id}/kind", Admin),
    // Company sign-in admin controls. The handlers also check the sign-in rules and the link rules.
    ("PUT", "/users/{user_id}/sign-in", Admin),
    ("POST", "/users/{user_id}/sso-link/confirm", Admin),
    ("DELETE", "/users/{user_id}/sso-link", Admin),
    ("GET", "/projects/{project_id}/members", Admin),
    // Name problems: projects, folders and items with no name key, for an admin to rename.
    ("GET", "/paths/problems", Admin),
    // Leaver sync: the admin's view of the SCIM link (the card on the admin page).
    ("GET", "/scim/status", Admin),
    ("PUT", "/projects/{project_id}/members/{user_id}", Admin),
    ("DELETE", "/projects/{project_id}/members/{user_id}", Admin),
    ("PUT", "/users/{user_id}/host-admin", Admin),
    // The vault folder check re-runs the start validation of the admin-provided folder; the
    // handler narrows it to host admins.
    ("POST", "/host/vault-check", Admin),
    ("PUT", "/settings/gpu-policy", Admin),
    ("PUT", "/settings/worker-limits", Admin),
    ("PUT", "/settings/preview-style", Admin),
    ("PUT", "/settings/release-approval", Admin),
    ("PUT", "/settings/release-bom", Admin),
    ("PUT", "/settings/release-drawing-pdf", Admin),
    ("PUT", "/settings/release-properties", Admin),
    // Release PDFs: an admin makes the missing drawing PDFs of one release again.
    ("POST", "/releases/{revision_id}/drawings", Admin),
    ("PUT", "/settings/revision-scheme", Admin),
    // Version retention: the policy and the pruning that removes what it does not keep.
    ("PUT", "/settings/retention", Admin),
    ("POST", "/settings/retention/prune", Admin),
    ("PUT", "/settings/reading-font", Admin),
    ("PUT", "/settings/units", Admin),
    ("POST", "/settings/cad-cli/update", Admin),
    ("PUT", "/settings/dutchman", Admin),
    ("POST", "/settings/dutchman/update", Admin),
    ("PUT", "/settings/nest-defaults", Admin),
    ("POST", "/settings/solidcraft-web/update", Admin),
    ("POST", "/settings/artcraft/update", Admin),
    ("PUT", "/settings/auto-update", Admin),
    // Per-tool install settings (Settings › System): server-wide, host admins only. The version
    // menu (GET /settings/tools/{tool}/versions) has no POLICY row: its handler checks the host
    // admin itself, like the other handler-checked reads.
    ("PUT", "/settings/tools/{tool}", Admin),
    ("POST", "/settings/tools/{tool}/install", Admin),
    ("DELETE", "/settings/tools/{tool}/files", Admin),
    ("PUT", "/settings/pdm-release-repo", Admin),
    ("PUT", "/settings/mail", Admin),
    ("POST", "/settings/mail/test", Admin),
    ("DELETE", "/settings/mail/oauth", Admin),
    ("POST", "/settings/mail/oauth/start", Admin),
    ("POST", "/settings/mail/oauth/collect", Admin),
    ("PUT", "/settings/onshape", Admin),
    ("POST", "/settings/part-number-prefixes", Admin),
    ("DELETE", "/settings/part-number-prefixes/{category}", Admin),
    ("PUT", "/settings/branding", Admin),
    ("DELETE", "/settings/branding", Admin),
    ("PUT", "/settings/branding/logo", Admin),
    ("DELETE", "/settings/branding/logo", Admin),
];

/// The least role for `method` on the route pattern `path`. Unlisted reads need the viewer
/// role. `None` means an unlisted write, which the middleware refuses.
pub fn need(method: &Method, path: &str) -> Option<Need> {
    if let Some((_, _, n)) = POLICY.iter().find(|(m, p, _)| *p == path && method.as_str() == *m) {
        return Some(*n);
    }
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) { Some(Viewer) } else { None }
}

/// Whether a caller may use a route that needs `least`. `role` is the user's role, or `None`
/// for a service token. A service token meets the viewer role only.
fn allowed(least: Need, role: Option<&str>) -> bool {
    let have = match role {
        Some(r) => level(r),
        None => Viewer,
    };
    have >= least
}

/// Whether a request that matched no route may pass. Only reads may pass. Any other request is refused.
fn unmatched_allowed(method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD)
}

/// The middleware. It runs after routing (`Router::route_layer`), so the matched route pattern
/// is known.
pub async fn role_middleware(req: Request, next: Next) -> Result<Response, AppError> {
    let method = req.method().clone();
    let Some(path) = req.extensions().get::<MatchedPath>().map(|m| m.as_str().to_string()) else {
        if unmatched_allowed(&method) {
            return Ok(next.run(req).await);
        }
        return Err(AppError(PdmError::Forbidden(format!(
            "{method} matched no route, so it is refused"
        ))));
    };
    // The auth middleware let this through without a token: a public route.
    let Some(authed) = req.extensions().get::<Authed>() else {
        return Ok(next.run(req).await);
    };
    let least = need(&method, &path).ok_or_else(|| {
        AppError(PdmError::Forbidden(format!(
            "{method} {path} has no role set, so it is refused until it has one"
        )))
    })?;
    let role = authed.user.as_ref().map(|u| u.role.as_str());
    // A service token (no user behind it) reaches the write-back routes an integration owns
    // (issue #156 part 3): the scope gate lets it through only the routes in
    // `scopes::SCOPED_ROUTES` whose scope it carries, so for those routes the role check steps
    // aside and the scope gate decides. A scoped token on a route the scope gate does not list
    // is refused above, like every other unlisted write.
    if role.is_none() && scopes::required(method.as_str(), &path).is_some() {
        return Ok(next.run(req).await);
    }
    if !allowed(least, role) {
        return Err(AppError(PdmError::Forbidden(format!(
            "{method} {path} needs the {} role or above",
            least.name()
        ))));
    }
    Ok(next.run(req).await)
}

/// Every `.route(...)` in `routes::api_router` and `branding::router`, as (method, path): read
/// from the source, so a route added there without a policy fails the test. A route built by a
/// module's method router (menu, reading font, units) is read from that module. Any other route
/// whose methods cannot be read fails the test.
#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic)]
pub(crate) fn registered_routes() -> Vec<(String, String)> {
    let mut out = routes_in(include_str!("routes.rs"), "pub fn api_router()");
    out.extend(routes_in(include_str!("branding.rs"), "pub fn router()"));
    out.extend(routes_in(include_str!("scim.rs"), "pub fn scim_router()"));
    out
}

/// The methods named in a method router's text (`get(..)`, `.put(..)`, and so on).
#[cfg(test)]
fn methods_in(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for method in ["get", "post", "put", "patch", "delete"] {
        let mut s = text;
        while let Some(k) = s.find(&format!("{method}(")) {
            let before = s[..k].chars().last();
            if before.is_none_or(|b| !b.is_ascii_alphanumeric() && b != '_') {
                out.push(method.to_uppercase());
            }
            s = &s[k + method.len() + 1..];
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic)]
fn routes_in(src: &str, start_marker: &str) -> Vec<(String, String)> {
    // Modules whose method router a route names: the router call as routes.rs writes it, the
    // module's source, and the function that builds the router.
    const MODULES: &[(&str, &str, &str)] = &[
        ("crate::menu::method_router()", include_str!("menu.rs"), "pub fn method_router()"),
        ("crate::reading_font::method_router()", include_str!("reading_font.rs"), "pub fn method_router()"),
        ("crate::units::method_router()", include_str!("units.rs"), "pub fn method_router()"),
        ("crate::units::me_router()", include_str!("units.rs"), "pub fn me_router()"),
    ];
    let src = src.replace("\r\n", "\n");
    let start = src.find(start_marker).expect("the router function");
    let mut out = Vec::new();
    let mut rest = &src[start..];
    while let Some(i) = rest.find(".route(") {
        rest = &rest[i + ".route(".len()..];
        // The call's text, up to its closing parenthesis.
        let mut depth = 1;
        let mut end = 0;
        for (j, c) in rest.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = j;
                        break;
                    }
                }
                _ => {}
            }
        }
        let call = &rest[..end];
        let path = call.split('"').nth(1).expect("a route path").to_string();
        let after = &call[call.find(',').expect("a method router")..];
        let methods = match MODULES.iter().find(|(name, _, _)| after.contains(name)) {
            Some((_, module, func)) => {
                let module = module.replace("\r\n", "\n");
                let body = &module[module.find(func).expect(func)..];
                methods_in(&body[..body.find("\n}\n").expect("the end of the router function")])
            }
            None => methods_in(after),
        };
        assert!(!methods.is_empty(), "{path}: the test can't read this route's methods");
        out.extend(methods.into_iter().map(|m| (m, path.clone())));
    }
    out
}

/// Reads `PDM_HARD_DELETE_ROLE`: `editor` (the default) or `admin`. A blank or unset value gives
/// `editor`. Any other value is an `Err` with the value as written, and the caller keeps `editor`.
pub fn parse_hard_delete_role(value: Option<&str>) -> Result<&'static str, String> {
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok("editor"),
        Some(v) if v.eq_ignore_ascii_case("editor") => Ok("editor"),
        Some(v) if v.eq_ignore_ascii_case("admin") => Ok("admin"),
        Some(v) => Err(v.to_string()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn hard_delete_role_is_editor_by_default_and_admin_when_set() {
        assert_eq!(parse_hard_delete_role(None), Ok("editor"));
        assert_eq!(parse_hard_delete_role(Some("")), Ok("editor"));
        assert_eq!(parse_hard_delete_role(Some(" editor ")), Ok("editor"));
        assert_eq!(parse_hard_delete_role(Some("Admin")), Ok("admin"));
        assert_eq!(parse_hard_delete_role(Some("operator")), Err("operator".to_string()));
        assert_eq!(parse_hard_delete_role(Some("yes")), Err("yes".to_string()));
    }

    #[test]
    fn every_write_route_has_a_role_and_every_policy_entry_is_a_route() {
        let routes = registered_routes();
        assert!(routes.len() > 100, "found only {} routes", routes.len());
        let missing: Vec<_> = routes
            .iter()
            .filter(|(m, p)| m != "GET" && !POLICY.iter().any(|(pm, pp, _)| pm == m && pp == p))
            .collect();
        assert!(missing.is_empty(), "write routes with no role: {missing:?}");
        let stale: Vec<_> = POLICY
            .iter()
            .filter(|(m, p, _)| !routes.iter().any(|(rm, rp)| rm == m && rp == p))
            .collect();
        assert!(stale.is_empty(), "policy entries for routes that don't exist: {stale:?}");
    }

    #[test]
    fn lookups_and_defaults() {
        assert_eq!(need(&Method::POST, "/projects"), Some(Editor));
        assert_eq!(need(&Method::DELETE, "/projects/{project_id}"), Some(Editor));
        assert_eq!(need(&Method::POST, "/users"), Some(Admin));
        assert_eq!(need(&Method::POST, "/auth/login"), Some(Public));
        assert_eq!(need(&Method::GET, "/items/{item_id}"), Some(Viewer), "unlisted reads need the viewer role");
        assert_eq!(need(&Method::POST, "/not/a/route"), None, "unlisted writes are refused");
        assert_eq!(need(&Method::POST, "/inspections"), Some(Operator));
        assert!(Admin > Editor && Editor > Operator && Operator > Viewer && Viewer > Public);
        assert_eq!(level("intruder"), Public);
    }

    #[test]
    fn requests_without_a_matched_route_fail_closed() {
        assert!(unmatched_allowed(&Method::GET));
        assert!(unmatched_allowed(&Method::HEAD));
        assert!(!unmatched_allowed(&Method::POST));
        assert!(!unmatched_allowed(&Method::PUT));
        assert!(!unmatched_allowed(&Method::DELETE));
    }

    #[test]
    fn decisions_follow_the_role_order() {
        assert!(allowed(Editor, Some("editor")));
        assert!(allowed(Editor, Some("admin")));
        assert!(!allowed(Editor, Some("viewer")));
        assert!(!allowed(Editor, Some("operator")));
        assert!(allowed(Operator, Some("operator")));
        assert!(!allowed(Admin, Some("editor")));
        assert!(allowed(Viewer, Some("viewer")));
        assert!(!allowed(Viewer, Some("intruder")), "an unknown role meets only public");
        assert!(allowed(Public, None), "public routes pass with no user");
    }

    #[test]
    fn a_service_token_meets_the_viewer_role_only() {
        assert!(allowed(Viewer, None), "reads and viewer writes");
        assert!(!allowed(Operator, None));
        assert!(!allowed(Editor, None));
        assert!(!allowed(Admin, None));
    }
}
