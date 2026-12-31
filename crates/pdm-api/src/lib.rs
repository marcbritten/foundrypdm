//! PDM HTTP API (axum): auth, catalog, files/versions, locks, search, audit, portal.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]

use std::path::Path;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::middleware;
use axum::routing::{get, get_service};
use tower::Layer;
use tower_http::services::{ServeDir, ServeFile};
use tower_http::trace::TraceLayer;

mod auth;
mod blob_download;
mod blob_upload;
mod branding;
mod design_link;
mod error;
mod events;
mod erp_writeback;
mod handoff;
mod mail;
mod mail_oauth;
mod mail_oauth_routes;
mod menu;
mod onshape;
pub mod oidc_client;
pub mod oidc_config;
pub mod oidc_link;
pub mod oidc_routes;
mod outside;
mod portal;
mod project_image;
pub mod public_url;
mod reading_font;
mod release_approval;
mod release_bom_check;
mod release_drawing_pdf;
mod release_properties;
mod revision_scheme;
pub mod release_messages;
mod releases;
mod roles;
pub use roles::parse_hard_delete_role;
mod routes;
pub mod scim;
pub mod secrets;
mod security;
mod scopes;
mod session;
mod setup;
mod state;
mod units;

pub use auth::{Authed, auth_middleware};
pub use design_link::DesignLinks;
pub use error::AppError;
pub use mail::{SecretsAtStart, settle_mail_secrets};
pub use mail_oauth::{MailOAuthEnv, test_switch_guard};
pub use mail_oauth_routes::MailOAuthProviders;
pub use events::{EventHub, spawn_listener as spawn_event_listener};
pub use routes::version_info;
pub use security::AuthPolicy;
pub use session::SessionLimits;
pub use setup::announce_first_run;
pub use state::AppState;

/// Candidate portal static directories relative to a server executable path.
fn packaged_portal_candidates(exe_path: &Path) -> Vec<std::path::PathBuf> {
    let Some(exe_dir) = exe_path.parent() else {
        return Vec::new();
    };
    let mut candidates = vec![exe_dir.join("portal")];
    if let Some(prefix) = exe_dir.parent() {
        // Linux packages (.deb/.rpm): /usr/bin/pdm-server -> /usr/share/foundrypdm/portal
        candidates.push(prefix.join("share").join("foundrypdm").join("portal"));
        // macOS app bundle: FoundryPDM.app/Contents/MacOS/pdm-server -> ../Resources/portal
        candidates.push(prefix.join("Resources").join("portal"));
    }
    candidates
}

/// Resolve the portal static directory. Uses `PDM_PORTAL_DIR` if set, otherwise checks
/// standard packaged locations next to the executable, and finally falls back to the
/// `static/` directory next to this crate's source (development checkouts).
fn portal_dir() -> Option<std::path::PathBuf> {
    if let Ok(dir) = std::env::var("PDM_PORTAL_DIR") {
        let p = Path::new(&dir).to_path_buf();
        return if p.is_dir() { Some(p) } else { None };
    }
    if let Ok(exe) = std::env::current_exe() {
        for candidate in packaged_portal_candidates(&exe) {
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
    }
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("static");
    if p.is_dir() { Some(p) } else { None }
}

/// Build the full API router. The embedded single-file portal is always served at
/// `/`; if a `static/` directory is present it is mounted at `/static/*` and its
/// `index.html` (if any) takes precedence over the embedded one.
pub fn build_router(state: AppState) -> Router {
    // Every API route's least role, checked after routing (see `roles`). The portal page and the
    // static files added below are outside it, and public.
    // Outside accounts reach only `outside::ALLOWED`, in their own projects. The gate is the outer
    // layer, so it runs first and sees the matched route and the caller.
    // Tokens without the `full` scope reach only `scopes::SCOPED_ROUTES` (see `scopes`).
    let api = routes::api_router()
        .merge(branding::router())
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            scopes::scope_gate,
        ))
        .route_layer(middleware::from_fn(roles::role_middleware))
        .route_layer(middleware::from_fn_with_state(state.clone(), outside::outside_gate));

    let mut router: Router<AppState> = Router::new();
    router = router.merge(api);
    // Leaver sync (SCIM) has its own token. The role and outside layers above do not apply to it.
    // The gate checks the token before any handler or body read. The log layer is outermost, so
    // refused requests are logged too.
    let scim_routes = scim::scim_router()
        .route_layer(middleware::from_fn_with_state(state.clone(), scim::gate))
        .layer(middleware::from_fn(scim::log_request));
    router = router.merge(scim_routes);

    if let Some(dir) = portal_dir() {
        // `no-cache` makes browsers revalidate on every load so a redeployed
        // portal (new app.js / style.css) is not hidden behind a stale cache.
        let no_cache = || {
            tower_http::set_header::SetResponseHeaderLayer::if_not_present(
                axum::http::header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static("no-cache"),
            )
        };
        let index = dir.join("index.html");
        if index.is_file() {
            router = router.route("/", get_service(no_cache().layer(ServeFile::new(index))));
        } else {
            router = router.route("/", get(portal::default_index));
        }
        router = router.nest_service("/static", no_cache().layer(ServeDir::new(dir)));
    } else {
        router = router.route("/", get(portal::default_index));
    }

    // Axum's default request-body limit is 2 MiB; raise it to the configured
    // upload cap so large files are not rejected before the handlers run.
    let body_limit = usize::try_from(state.max_upload).unwrap_or(usize::MAX);
    router = router
        .layer(DefaultBodyLimit::max(body_limit))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        // Records the client address that the sign-in throttle counts (outside the auth check).
        .layer(middleware::from_fn_with_state(state.clone(), security::client_ip_layer))
        // The span holds the method and the path only. The default span also records the URI, and
        // the callback's query holds the provider's code and state.
        .layer(TraceLayer::new_for_http().make_span_with(|request: &axum::http::Request<axum::body::Body>| {
            tracing::debug_span!(
                "request",
                method = %request.method(),
                path = %request.uri().path(),
                version = ?request.version(),
            )
        }));

    router.with_state(state)
}

#[cfg(test)]
mod tests {
    use super::packaged_portal_candidates;
    use std::path::{Path, PathBuf};

    #[test]
    fn packaged_portal_candidates_cover_linux_macos_and_sibling_layouts() {
        let linux = packaged_portal_candidates(Path::new("/usr/bin/pdm-server"));
        assert!(linux.contains(&PathBuf::from("/usr/bin/portal")));
        assert!(linux.contains(&PathBuf::from("/usr/share/foundrypdm/portal")));

        let macos = packaged_portal_candidates(Path::new(
            "/Applications/FoundryPDM.app/Contents/MacOS/pdm-server",
        ));
        assert!(macos.contains(&PathBuf::from(
            "/Applications/FoundryPDM.app/Contents/Resources/portal"
        )));
    }
}
