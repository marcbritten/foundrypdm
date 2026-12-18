//! Bearer-token authentication middleware.
//!
//! Every non-public request must carry `Authorization: Bearer <token>`. The token is
//! SHA-256-hashed and looked up in `api_tokens`; the owning user and organization are
//! resolved and injected as an `Authed` extension for the handler.
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use chrono::Utc;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use pdm_core::User;

use crate::error::AppError;
use crate::state::AppState;

/// Authenticated caller, injected into request extensions by [`auth_middleware`].
#[derive(Clone)]
pub struct Authed {
    pub org_id: Uuid,
    pub user: Option<User>,
    pub token_id: Uuid,
    pub scopes: String,
    /// An outside account. It reaches only the routes in `outside::ALLOWED`, and only in the
    /// projects it is a member of. The kind is read from the database on every request, so a
    /// change applies at once. False for a token with no user behind it.
    pub outside: bool,
}

impl Authed {
    pub fn user_id(&self) -> Option<Uuid> {
        self.user.as_ref().map(|u| u.id)
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex::encode(h.finalize())
}

/// Public paths that skip authentication.
fn is_public(path: &str) -> bool {
    path == "/healthz"
        || path == "/readyz"
        || path == "/version"
        || path == "/capabilities"
        || path == "/"
        || path == "/auth/login"
        // Company sign-in: the config, the start, the provider's return and the collect. Exact paths only.
        || path == "/auth/oidc/config"
        || path == "/auth/oidc/start"
        || path == "/auth/oidc/callback"
        || path == "/auth/oidc/collect"
        // The mailbox connect callback: the provider's return. Exact path only.
        || path == "/auth/oauth/mail/callback"
        // A one-time password link is used before any sign-in (see routes::password_link_use).
        || path == "/auth/password-link/check"
        || path == "/auth/password-link"
        // First-run setup: the server has no accounts yet, so nobody can be signed in (see setup.rs).
        || path == "/setup"
        || path == "/setup/status"
        // Desktop client sign-in: starting a request and collecting its token. Exact paths only.
        // Approving and refusing need a signed-in user.
        || path == "/auth/device/start"
        || path == "/auth/device/token"
        || path.starts_with("/static/")
        // The bundled SolidCraft web editor's design-link fetch sends no token; the link
        // carries an expiry and a signature instead (see public_design_download).
        || path.starts_with("/public/design/")
        // The sign-in page's branding (see branding.rs): exact paths only.
        || path == "/public/branding"
        || path == "/public/branding.css"
        || path == "/public/branding/logo"
        // Leaver sync: the identity provider's SCIM calls carry the SCIM token, not a user token.
        // The scim module checks that token on every route.
        || path == "/scim/v2"
        || path.starts_with("/scim/v2/")
}

/// Axum middleware: validate the Bearer token, inject `Authed`.
pub async fn auth_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, AppError> {
    let path = req.uri().path().to_string();
    if is_public(&path) {
        return Ok(next.run(req).await);
    }

    let header = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let Some(header) = header else {
        return Err(AppError(pdm_core::PdmError::AuthFailed));
    };
    let Some(token) = header.strip_prefix("Bearer ") else {
        return Err(AppError(pdm_core::PdmError::AuthFailed));
    };

    let hash = sha256_hex(token.as_bytes());
    let Some((tok, user)) = pdm_db::get_token_by_hash(&state.pool, &hash).await? else {
        return Err(AppError(pdm_core::PdmError::AuthFailed));
    };
    if tok.expires_at.is_some_and(|exp| exp < Utc::now()) {
        return Err(AppError(pdm_core::PdmError::AuthFailed));
    }
    // A web sign-in ends when idle too long or at its lifetime; API tokens never do. An ended
    // sign-in is deleted when it is presented, so it stays refused even if the limits are raised
    // later. A failed check refuses the request, and so does a token deleted since the lookup.
    let limits = state.sessions;
    if limits.any() {
        let ended = pdm_db::session_expired(
            &state.pool,
            tok.id,
            limits.idle_minutes,
            limits.lifetime_minutes,
        )
        .await?;
        match ended {
            None => return Err(AppError(pdm_core::PdmError::AuthFailed)),
            Some(true) => {
                pdm_db::delete_token(&state.pool, tok.id).await?;
                return Err(AppError(pdm_core::PdmError::SessionExpired));
            }
            Some(false) => {}
        }
    }
    let user = match user {
        Some(u) => {
            if !u.active {
                return Err(AppError(pdm_core::PdmError::Forbidden(
                    "user is inactive".into(),
                )));
            }
            Some(u)
        }
        None => None,
    };

    // The account's kind. Any kind other than "staff" counts as outside. A failed read refuses the
    // request, so an outside account is never taken for staff.
    let outside = match &user {
        Some(u) => pdm_db::user_kind(&state.pool, u.id).await?.is_none_or(|k| k != "staff"),
        None => false,
    };

    // Fire-and-forget last-used update; do not fail the request on it. Opening the live-updates
    // stream is not use: a page left open must not keep an idle sign-in alive by reconnecting.
    if path != "/events/stream" {
        let pool = state.pool.clone();
        let id = tok.id;
        tokio::spawn(async move {
            let _ = pdm_db::touch_token(&pool, id).await;
        });
    }

    let authed = Authed {
        org_id: tok.org_id,
        user,
        token_id: tok.id,
        scopes: tok.scopes,
        outside,
    };
    let mut req = req;
    req.extensions_mut().insert(authed);
    Ok(next.run(req).await)
}

/// Return the authenticated user or a forbidden error (for endpoints that need a real user).
pub fn require_user(authed: &Authed) -> Result<&User, AppError> {
    authed.user.as_ref().ok_or_else(|| {
        AppError(pdm_core::PdmError::Forbidden(
            "a user identity is required".into(),
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::is_public;

    #[test]
    fn public_paths_are_exact() {
        for path in [
            "/healthz",
            "/readyz",
            "/version",
            "/capabilities",
            "/",
            "/auth/login",
            "/auth/password-link",
            "/auth/password-link/check",
            "/setup",
            "/setup/status",
            "/auth/device/start",
            "/auth/device/token",
            "/static/app.js",
            "/public/design/v/f.solvecraft",
            "/public/branding",
            "/public/branding.css",
            "/public/branding/logo",
            "/scim/v2",
            "/scim/v2/Users",
            "/scim/v2/Users/1b4e28ba-2fa1-11d2-883f-0016d3cca427",
        ] {
            assert!(is_public(path), "{path} should be public");
        }
        for path in [
            "/settings/branding",
            "/settings/branding/logo",
            "/public/brandingx",
            "/public/branding/logo/x",
            "/public/branding.css/x",
            "/public/",
            "/public",
            "/me",
            "/auth/logout",
            "/setupx",
            "/setup/status/x",
            "/auth/password-link/checkx",
            "/auth/password-linkx",
            "/auth/device/start/x",
            "/auth/device/tokens",
            "/me/tokens",
            "/me/tokens/1b4e28ba-2fa1-11d2-883f-0016d3cca427",
            "/users/u1/password-link",
            "/scim/v2x",
            "/scim/v20/Users",
            "/scim/status",
        ] {
            assert!(!is_public(path), "{path} should need a token");
        }
    }
}
