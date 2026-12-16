//! What an outside account may reach.
//!
//! An outside account is a designer or customer from outside the company. It may view and
//! download, and only in the projects it is a member of. Staff accounts are not affected by
//! anything here.
//!
//! - **One allowlist** ([`ALLOWED`]) names every route an outside account may call, by method and
//!   route pattern. Every other route answers 403, so a route added later is closed to outside
//!   accounts until it is listed here.
//! - **Membership** is checked for every listed route that names a project, an item or a version.
//!   One query also checks the organization and that nothing is archived. A project, item or
//!   version the account may not see answers the same 404 as an id that does not exist, so ids
//!   cannot be probed.
//! - **Answers are built here**, from named fields, for the listing and detail routes. They hold
//!   no staff names or emails, no check-out holders, no commit messages, no properties and no
//!   comments. Downloads and the account's own routes go on to their handlers once the checks
//!   pass.
//! - **Every file download** (a version's file, or its converted STEP) is recorded in the audit
//!   log as `outside.download`. If the record cannot be written, the download is refused.
//! - **Previews are not recorded.** A project listing loads many of them.
//! - **Staff accounts see every project.** Only outside accounts depend on membership.

use crate::auth::{Authed, require_user};
use crate::error::AppError;
use crate::state::AppState;
use axum::Json;
use axum::extract::{MatchedPath, Query, Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use pdm_core::{Folder, ItemSummary, PdmError, Project, VersionDetail};
use pdm_db::OutsideTarget;
use serde_json::{Value, json};
use std::collections::HashMap;
use uuid::Uuid;

/// What the gate does with a route an outside account may call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Allow {
    /// The account's own data (its display settings, password and sign-out): the handler answers.
    Own,
    /// Answered here, from named fields.
    Answer(Answer),
    /// A download: membership is checked, the download is recorded in the audit log when
    /// `audited`, then the handler answers.
    Download { audited: bool },
}

/// The routes the gate answers itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Projects,
    Folders,
    Items,
    Item,
    ItemVersions,
    Version,
}

use Allow::{Download, Own};

/// Every route an outside account may call, by method and route pattern exactly as
/// `routes::api_router` registers it.
pub const ALLOWED: &[(&str, &str, Allow)] = &[
    // Its own account: the display settings, the password and sign-out.
    ("GET", "/me", Own),
    ("GET", "/me/settings", Own),
    ("PUT", "/me/settings", Own),
    ("POST", "/me/password", Own),
    ("POST", "/auth/logout", Own),
    // Its projects, to look at.
    ("GET", "/projects", Allow::Answer(Answer::Projects)),
    ("GET", "/projects/{project_id}/folders", Allow::Answer(Answer::Folders)),
    ("GET", "/projects/{project_id}/items", Allow::Answer(Answer::Items)),
    ("GET", "/items/{item_id}", Allow::Answer(Answer::Item)),
    ("GET", "/items/{item_id}/versions", Allow::Answer(Answer::ItemVersions)),
    ("GET", "/versions/{version_id}", Allow::Answer(Answer::Version)),
    // And to download. Previews are not recorded.
    ("GET", "/versions/{version_id}/blob", Download { audited: true }),
    ("GET", "/versions/{version_id}/derived-step", Download { audited: true }),
    ("GET", "/versions/{version_id}/thumbnail", Download { audited: false }),
    ("GET", "/items/{item_id}/thumbnail", Download { audited: false }),
];

/// What an outside account may do with `method` on the route pattern `pattern`. `None` means the
/// request is refused.
pub fn allowed(method: &str, pattern: &str) -> Option<Allow> {
    ALLOWED.iter().find(|(m, p, _)| *m == method && *p == pattern).map(|(_, _, a)| *a)
}

/// The value of the path parameter `{name}` in `path`, which matched the route pattern `pattern`.
/// Route patterns here have one parameter per segment and no wildcards.
fn param<'a>(pattern: &str, path: &'a str, name: &str) -> Option<&'a str> {
    let want = format!("{{{name}}}");
    let pat: Vec<&str> = pattern.split('/').collect();
    let got: Vec<&str> = path.split('/').collect();
    if pat.len() != got.len() {
        return None;
    }
    pat.iter().position(|s| *s == want).map(|i| got[i])
}

/// Makes the target for an id taken from the path.
type MakeTarget = fn(Uuid) -> OutsideTarget;

/// The project, item or version that a route pattern names, read from the request path. `Ok(None)`
/// means the route names none. An id that is not a UUID is refused.
fn target_of(pattern: &str, path: &str) -> Result<Option<OutsideTarget>, AppError> {
    let kinds: [(&str, MakeTarget); 3] = [
        ("project_id", OutsideTarget::Project),
        ("item_id", OutsideTarget::Item),
        ("version_id", OutsideTarget::Version),
    ];
    for (name, make) in kinds {
        if let Some(raw) = param(pattern, path, name) {
            let id = Uuid::parse_str(raw)
                .map_err(|_| AppError(PdmError::BadRequest(format!("{name} is not a valid id"))))?;
            return Ok(Some(make(id)));
        }
    }
    Ok(None)
}

/// The 404 for something an outside account may not see. It uses the same words as for an id
/// that does not exist.
fn not_found(target: OutsideTarget) -> AppError {
    AppError(PdmError::NotFound(match target {
        OutsideTarget::Project(id) => format!("project {id}"),
        OutsideTarget::Item(id) => format!("item {id}"),
        OutsideTarget::Version(id) => format!("version {id}"),
    }))
}

/// The middleware. It runs after routing (`Router::route_layer`), so the matched route pattern is
/// known. Requests from staff, from tokens with no user, and to public routes pass untouched.
pub async fn outside_gate(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, AppError> {
    let Some(authed) = req.extensions().get::<Authed>().filter(|a| a.outside).cloned() else {
        return Ok(next.run(req).await);
    };
    let method = req.method().as_str().to_string();
    // A route layer always knows the route. If it somehow does not, the request is refused.
    let pattern = req
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_string())
        .unwrap_or_default();
    let Some(allow) = allowed(&method, &pattern) else {
        return Err(AppError(PdmError::Forbidden(format!(
            "{method} {pattern} is not available to outside accounts"
        ))));
    };
    let user_id = require_user(&authed)?.id;
    let org = authed.org_id;
    let target = target_of(&pattern, req.uri().path())?;
    match target {
        Some(t) => {
            pdm_db::outside_project_of(&state.pool, org, user_id, t)
                .await?
                .ok_or_else(|| not_found(t))?;
        }
        // Only the account's own routes and its project list name nothing to check.
        None if matches!(allow, Own | Allow::Answer(Answer::Projects)) => {}
        None => {
            return Err(AppError(PdmError::Forbidden(format!(
                "{method} {pattern} names no project, item or version to check"
            ))));
        }
    }
    match allow {
        Own => Ok(next.run(req).await),
        Allow::Answer(a) => {
            let query = Query::<HashMap<String, String>>::try_from_uri(req.uri())
                .map(|q| q.0)
                .unwrap_or_default();
            Ok(Json(answer(&state, org, user_id, a, target, &query).await?).into_response())
        }
        Download { audited } => {
            let response = next.run(req).await;
            if audited && response.status().is_success() {
                let version = match target {
                    Some(OutsideTarget::Version(v)) => Some(v),
                    _ => None,
                };
                // On failure the response, and its file, are dropped unsent.
                pdm_db::record_audit(
                    &state.pool,
                    org,
                    Some(user_id),
                    "",
                    "outside.download",
                    "version",
                    version,
                    Some(json!({ "route": pattern })),
                )
                .await?;
            }
            Ok(response)
        }
    }
}

/// The answer to a route the gate answers itself. Membership was checked before this call.
async fn answer(
    state: &AppState,
    org: Uuid,
    user_id: Uuid,
    a: Answer,
    target: Option<OutsideTarget>,
    query: &HashMap<String, String>,
) -> Result<Value, AppError> {
    let pool = &state.pool;
    let missing = || AppError(PdmError::Internal("outside answer without its id".into()));
    Ok(match (a, target) {
        (Answer::Projects, _) => {
            let projects = pdm_db::outside_projects(pool, org, user_id).await?;
            json!({ "projects": projects.iter().map(project_json).collect::<Vec<_>>() })
        }
        (Answer::Folders, Some(OutsideTarget::Project(p))) => {
            let folders = pdm_db::list_folders(pool, org, p).await?;
            json!({ "folders": folders.iter().map(folder_json).collect::<Vec<_>>() })
        }
        (Answer::Items, Some(OutsideTarget::Project(p))) => {
            let number = |k: &str| query.get(k).and_then(|v| v.parse::<u32>().ok());
            let (page, limit) = pdm_db::pagination(number("page"), number("limit"));
            let folder = query.get("folder").and_then(|v| Uuid::parse_str(v).ok());
            let q = query.get("q").map(String::as_str).filter(|s| !s.is_empty());
            let items = pdm_db::list_items_paginated(
                pool,
                org,
                Some(p),
                false,
                None,
                None,
                None,
                None,
                folder,
                q,
                None,
                None,
                None,
                &pdm_db::SearchFilters::default(),
                page,
                limit,
            )
            .await?;
            json!({
                "items": items.items.iter().map(item_json).collect::<Vec<_>>(),
                "page": items.page,
                "limit": items.limit,
                "total": items.total,
                "has_more": items.has_more,
            })
        }
        (Answer::Item, Some(OutsideTarget::Item(i))) => {
            let item = pdm_db::get_item_summary(pool, i, org)
                .await?
                .ok_or_else(|| not_found(OutsideTarget::Item(i)))?;
            let versions = item_versions(state, i).await?;
            json!({
                "item": item_json(&item),
                "head_version": versions.first().cloned(),
                "versions": versions,
            })
        }
        (Answer::ItemVersions, Some(OutsideTarget::Item(i))) => {
            json!({ "versions": item_versions(state, i).await? })
        }
        (Answer::Version, Some(OutsideTarget::Version(v))) => {
            let version = pdm_db::get_version_detail(pool, org, v)
                .await?
                .ok_or_else(|| not_found(OutsideTarget::Version(v)))?;
            json!({ "version": version_json(&version) })
        }
        _ => return Err(missing()),
    })
}

/// The versions of an item, newest first, in the outside answer shape.
async fn item_versions(state: &AppState, item_id: Uuid) -> Result<Vec<Value>, AppError> {
    Ok(match pdm_db::get_file(&state.pool, item_id).await? {
        Some(f) => pdm_db::list_version_details(&state.pool, f.id)
            .await?
            .iter()
            .map(version_json)
            .collect(),
        None => Vec::new(),
    })
}

fn project_json(p: &Project) -> Value {
    json!({
        "id": p.id,
        "name": p.name,
        "description": p.description,
        "created_at": p.created_at,
        "main_assembly_id": p.main_assembly_id,
    })
}

fn folder_json(f: &Folder) -> Value {
    json!({ "id": f.id, "project_id": f.project_id, "parent_id": f.parent_id, "name": f.name })
}

fn item_json(i: &ItemSummary) -> Value {
    json!({
        "id": i.id,
        "project_id": i.project_id,
        "folder_id": i.folder_id,
        "part_number": i.part_number,
        "description": i.description,
        "classification": i.classification,
        "lifecycle_state": i.lifecycle_state,
        "created_at": i.created_at,
        "updated_at": i.updated_at,
        "modified_at": i.modified_at,
        "head_version_seq": i.head_version_seq,
        "head_version": i.head_version,
        "head_revision": i.head_revision,
        "filename": i.filename,
        "mime_type": i.mime_type,
    })
}

fn version_json(v: &VersionDetail) -> Value {
    json!({
        "id": v.id,
        "seq": v.seq,
        "version": v.version,
        "revision": v.revision,
        "committed_at": v.committed_at,
        "filename": v.filename,
        "mime_type": v.mime_type,
        "sha256": v.sha256,
        "size_bytes": v.size_bytes,
        "has_thumbnail": v.thumbnail_sha256.is_some(),
        "converted_step_size_bytes": v.derived_step_sha256.as_ref().and(v.derived_step_size_bytes),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::roles::{Need, need, registered_routes};
    use axum::http::Method;

    #[test]
    fn every_allowed_route_exists_and_outside_writes_are_only_its_own_account() {
        let routes = registered_routes();
        for (m, p, a) in ALLOWED {
            assert!(routes.iter().any(|(rm, rp)| rm == m && rp == p), "{m} {p} is not a route");
            if *m != "GET" {
                assert_eq!(*a, Own, "{m} {p}: an outside account changes nothing but its own account");
            }
            // The role check runs too: what is allowed here must not need more than a viewer.
            let n = need(&Method::from_bytes(m.as_bytes()).unwrap(), p).unwrap();
            assert!(n <= Need::Viewer, "{m} {p} needs {n:?}");
        }
        assert_eq!(ALLOWED.len(), 15, "a change to what outside accounts reach is a decision: update the docs");
    }

    #[test]
    fn project_routes_are_checked_for_membership_and_own_routes_name_no_project() {
        for (_, p, a) in ALLOWED {
            let names_one = ["{project_id}", "{item_id}", "{version_id}"].iter().any(|n| p.contains(n));
            match a {
                Own => assert!(!names_one, "{p}"),
                Allow::Answer(Answer::Projects) => assert!(!names_one, "{p}"),
                _ => assert!(names_one, "{p} names no project, item or version to check"),
            }
        }
    }

    #[test]
    fn staff_only_routes_are_refused() {
        for (m, p) in [
            ("GET", "/items"),
            ("GET", "/search"),
            ("GET", "/users"),
            ("GET", "/audit"),
            ("GET", "/items/{item_id}/properties"),
            ("GET", "/items/{item_id}/comments"),
            ("GET", "/items/by-path"),
            ("POST", "/items/by-path"),
            ("GET", "/items/paths"),
            ("GET", "/projects/{project_id}/members"),
            ("GET", "/paths/problems"),
            ("PUT", "/projects/{project_id}/members/{user_id}"),
            ("DELETE", "/projects/{project_id}/members/{user_id}"),
            ("PUT", "/users/{user_id}/kind"),
            ("PUT", "/users/{user_id}/sign-in"),
            ("POST", "/users/{user_id}/sso-link/confirm"),
            ("DELETE", "/users/{user_id}/sso-link"),
            ("POST", "/items/{item_id}/checkout"),
            ("PUT", "/blobs"),
            ("HEAD", "/versions/{version_id}/blob"),
            ("GET", "/nc-programs/{id}"),
            ("POST", "/nc-programs/{id}/release"),
            ("POST", "/nc-programs/{id}/withdraw"),
            ("GET", "/nc-programs/{id}/releases"),
            ("GET", "/nc-programs/{id}/inputs"),
            ("GET", "/nc-programs/{id}/file"),
            ("HEAD", "/nc-programs/{id}/file"),
            ("GET", "/nc-programs/{id}/pulls"),
            ("POST", "/nc-programs/{id}/floor-edits"),
            ("GET", "/nc-programs/{id}/floor-edits"),
            ("POST", "/cam-projects/{id}/events"),
            ("GET", "/cam-projects/{id}/events"),
            ("GET", "/events/stream"),
            ("GET", "/me/menu"),
            ("PUT", "/me/menu"),
            ("GET", "/me/tokens"),
            ("DELETE", "/me/tokens/{token_id}"),
            ("GET", "/auth/device/{user_code}"),
            ("POST", "/auth/device/{user_code}/approve"),
            ("POST", "/auth/device/{user_code}/deny"),
            ("GET", "/settings/branding"),
            ("GET", "/settings/reading-font"),
            ("GET", "/host-admins"),
        ] {
            assert_eq!(allowed(m, p), None, "{m} {p}");
        }
    }

    #[test]
    fn ids_come_from_the_path() {
        let v = "7b0e3c1a-9f43-4c55-8a51-2a7f1d1e2b3c";
        assert_eq!(param("/versions/{version_id}/blob", &format!("/versions/{v}/blob"), "version_id"), Some(v));
        assert_eq!(param("/versions/{version_id}/blob", "/versions/x/y/blob", "version_id"), None);
        assert_eq!(
            target_of("/items/{item_id}", &format!("/items/{v}")).unwrap(),
            Some(OutsideTarget::Item(Uuid::parse_str(v).unwrap()))
        );
        assert_eq!(target_of("/users/{user_id}/kind", &format!("/users/{v}/kind")).unwrap(), None);
        assert_eq!(target_of("/projects", "/projects").unwrap(), None);
        assert!(target_of("/items/{item_id}", "/items/not-a-uuid").is_err());
    }
}
