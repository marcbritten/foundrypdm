//! Token scopes: what a token whose scopes are not `full` may reach.
//!
//! Every token carries a space-separated list of scopes. `full` — the default, and what every
//! token made before integration accounts carries — grants everything, as before. A token with
//! any other list reaches only the routes in [`SCOPED_ROUTES`] whose scope it carries; every
//! other route answers 403, so a route added later is closed to scoped tokens until it is
//! listed here. The gate fails closed, like the role and outside gates.
//!
//! A service account's token (issue #156 part 4) is issued with [`SERVICE_SCOPES`] and has no
//! user behind it. It reads the release feed and the released files, and it writes the fields an
//! ERP owns (issue #156 part 3) with the `erp.write` scope: `erp.*` item properties and no
//! others, the items' external IDs and the sync status of each release. It cannot check out,
//! check in or release: those routes need an editor user, which the token has no, and the scope
//! gate refuses them anyway.
use crate::auth::Authed;
use crate::error::AppError;
use crate::state::AppState;
use axum::extract::{MatchedPath, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use pdm_core::PdmError;
use uuid::Uuid;

/// The scopes a service-account token carries: read the release feed, download the released
/// files, and write the fields an ERP owns (issue #156 parts 1, 3 and 4). Tokens issued before
/// `erp.write` existed carry the old list; an admin issues a new token for write-back.
pub const SERVICE_SCOPES: &str = "releases.read files.read erp.write";

/// The routes a scoped token may reach, by method and route pattern exactly as
/// `routes::api_router` registers it, and the scope the route needs.
pub const SCOPED_ROUTES: &[(&str, &str, &str)] = &[
    // The feed: the record an ERP reads (issue #156 part 1).
    ("GET", "/releases", "releases.read"),
    ("GET", "/releases/{revision_id}", "releases.read"),
    // The BOM of a release (issue #220).
    ("GET", "/releases/{revision_id}/bom", "releases.read"),
    // A release PDF is part of the released record, so the gate needs no released-version check
    // here: the handler checks that the output belongs to the release.
    ("GET", "/releases/{revision_id}/drawings", "releases.read"),
    ("GET", "/releases/{revision_id}/drawings/{output_id}", "files.read"),
    // The released files the feed links to. The gate checks the version is a released one, so
    // the token reads released files and no others.
    ("GET", "/versions/{version_id}/blob", "files.read"),
    // The sync status of a release (issue #156 part 3): release data, so a read scope.
    ("GET", "/releases/{revision_id}/sync", "releases.read"),
    // The write-back fields (issue #156 part 3). The handlers check what an integration token
    // may write: `erp.*` properties and no others, and the item or release must be the
    // organization's.
    ("PUT", "/items/{item_id}/properties/{key}", "erp.write"),
    ("DELETE", "/items/{item_id}/properties/{key}", "erp.write"),
    ("PUT", "/items/{item_id}/external-ids/{system}", "erp.write"),
    ("DELETE", "/items/{item_id}/external-ids/{system}", "erp.write"),
    ("PUT", "/releases/{revision_id}/sync/{system}", "erp.write"),
];

/// Whether the token carries `scope`. A `full` token carries everything.
pub fn has(authed: &Authed, scope: &str) -> bool {
    authed
        .scopes
        .split_whitespace()
        .any(|s| s == "full" || s == scope)
}

/// Whether the token is unscoped: `full` is its only scope.
pub fn is_full(authed: &Authed) -> bool {
    authed.scopes.split_whitespace().any(|s| s == "full")
}

/// The scope `method` on the route pattern `path` needs of a scoped token, or `None` when the
/// route is closed to scoped tokens.
pub fn required(method: &str, pattern: &str) -> Option<&'static str> {
    SCOPED_ROUTES
        .iter()
        .find(|(m, p, _)| *m == method && *p == pattern)
        .map(|(_, _, s)| *s)
}

/// The value of the path parameter `{name}` in `path`, which matched the route pattern `pattern`.
/// Route patterns here have one parameter per segment and no wildcards (see `outside::param`).
fn param<'a>(pattern: &str, path: &'a str, name: &str) -> Option<&'a str> {
    let want = format!("{{{name}}}");
    let pat: Vec<&str> = pattern.split('/').collect();
    let got: Vec<&str> = path.split('/').collect();
    if pat.len() != got.len() {
        return None;
    }
    pat.iter().position(|s| s == &want).map(|i| got[i])
}

/// The middleware. It runs after routing (`Router::route_layer`), so the matched route pattern
/// is known. Tokens with the `full` scope, and requests the auth middleware let through without
/// a token, pass untouched.
pub async fn scope_gate(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, AppError> {
    let Some(authed) = req.extensions().get::<Authed>().cloned() else {
        return Ok(next.run(req).await);
    };
    if is_full(&authed) {
        return Ok(next.run(req).await);
    }
    let method = req.method().as_str().to_string();
    // A route layer always knows the route. If it somehow does not, the request is refused.
    let pattern = req
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_string())
        .unwrap_or_default();
    let Some(scope) = required(&method, &pattern) else {
        return Err(AppError(PdmError::Forbidden(format!(
            "{method} {pattern} is not available to tokens without the full scope"
        ))));
    };
    if !has(&authed, scope) {
        return Err(AppError(PdmError::Forbidden(format!(
            "this token needs the {scope} scope for {method} {pattern}"
        ))));
    }
    // Released files only: a scoped token downloads the versions a release released, and no
    // others. An id that is not a released version of the organization answers the same 404 as
    // an id that does not exist, so ids cannot be probed.
    if pattern == "/versions/{version_id}/blob" {
        let version_id = param(&pattern, req.uri().path(), "version_id")
            .and_then(|v| Uuid::parse_str(v).ok())
            .ok_or_else(|| {
                AppError(PdmError::BadRequest("version_id is not a valid id".into()))
            })?;
        if !pdm_db::version_is_released(&state.pool, authed.org_id, version_id).await? {
            return Err(AppError(PdmError::NotFound(format!(
                "version {version_id}"
            ))));
        }
    }
    Ok(next.run(req).await)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::auth::Authed;

    fn authed(scopes: &str) -> Authed {
        Authed {
            org_id: Uuid::new_v4(),
            user: None,
            token_id: Uuid::new_v4(),
            scopes: scopes.to_string(),
            outside: false,
        }
    }

    #[test]
    fn full_carries_everything_and_a_list_carries_its_scopes() {
        assert!(has(&authed("full"), "releases.read"));
        assert!(has(&authed("full"), "anything"));
        assert!(has(&authed("releases.read files.read"), "files.read"));
        assert!(!has(&authed("releases.read"), "files.read"));
        assert!(!has(&authed(""), "releases.read"));
        assert!(is_full(&authed("full")));
        assert!(is_full(&authed("full releases.read")), "a token holding full is unscoped");
        assert!(!is_full(&authed("releases.read")));
    }

    #[test]
    fn only_the_listed_routes_are_open_and_only_with_their_scope() {
        assert_eq!(required("GET", "/releases"), Some("releases.read"));
        assert_eq!(required("GET", "/releases/{revision_id}"), Some("releases.read"));
        assert_eq!(required("GET", "/releases/{revision_id}/bom"), Some("releases.read"));
        assert_eq!(required("GET", "/releases/{revision_id}/sync"), Some("releases.read"));
        assert_eq!(required("GET", "/versions/{version_id}/blob"), Some("files.read"));
        assert_eq!(required("PUT", "/items/{item_id}/properties/{key}"), Some("erp.write"));
        assert_eq!(required("DELETE", "/items/{item_id}/properties/{key}"), Some("erp.write"));
        assert_eq!(
            required("PUT", "/items/{item_id}/external-ids/{system}"),
            Some("erp.write")
        );
        assert_eq!(
            required("DELETE", "/items/{item_id}/external-ids/{system}"),
            Some("erp.write")
        );
        assert_eq!(
            required("PUT", "/releases/{revision_id}/sync/{system}"),
            Some("erp.write")
        );
        assert_eq!(required("POST", "/items/x/release"), None);
        assert_eq!(required("GET", "/items/{item_id}"), None);
        assert_eq!(required("DELETE", "/versions/{version_id}/blob"), None);
    }

    #[test]
    fn the_release_pdf_routes_need_their_read_scopes() {
        assert_eq!(
            required("GET", "/releases/{revision_id}/drawings"),
            Some("releases.read")
        );
        assert_eq!(
            required("GET", "/releases/{revision_id}/drawings/{output_id}"),
            Some("files.read")
        );
        assert_eq!(required("POST", "/releases/{revision_id}/drawings"), None);
    }

    #[test]
    fn the_service_token_scopes_cover_the_listed_read_routes() {
        for scope in SERVICE_SCOPES.split_whitespace() {
            assert!(
                SCOPED_ROUTES.iter().any(|(_, _, s)| *s == scope),
                "{scope} is issued but no route needs it"
            );
        }
        assert!(
            SERVICE_SCOPES.split_whitespace().any(|s| s == "erp.write"),
            "a service token writes the fields an ERP owns"
        );
    }

    #[test]
    fn release_message_routes_are_closed_to_scoped_tokens() {
        for (method, path) in [
            ("GET", "/release-messages/endpoints"),
            ("POST", "/release-messages/endpoints"),
            ("PATCH", "/release-messages/endpoints/{endpoint_id}"),
            ("DELETE", "/release-messages/endpoints/{endpoint_id}"),
            ("POST", "/release-messages/endpoints/{endpoint_id}/secret"),
            ("POST", "/release-messages/endpoints/{endpoint_id}/test"),
            ("GET", "/release-messages/deliveries"),
            ("POST", "/release-messages/deliveries/{delivery_id}/retry"),
        ] {
            assert_eq!(required(method, path), None, "{method} {path}");
        }
    }
}