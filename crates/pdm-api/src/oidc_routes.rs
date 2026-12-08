//! Company sign-in routes (OpenID Connect).
//!
//! The link rules are in `oidc_link`.
//! A refusal logs at info level with the reason and the user id when known. No log line and no
//! answer holds an email, a code, a token, the hand-off, the state, the nonce, the verifier or the
//! client secret.

use axum::body::Bytes;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use pdm_core::PdmError;
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use tracing::{info, warn};
use uuid::Uuid;

use crate::error::AppError;
use crate::oidc_client::{self, OidcError, OidcProvider};
use crate::oidc_config::OidcConfig;
use crate::oidc_link::{self, Candidate, IdentityFacts, LinkDecision};
use crate::security::{self, ClientIp};
use crate::state::AppState;

/// Unexpired sign-in flows allowed in total.
const FLOW_CAP_TOTAL: i64 = 5000;
/// Unexpired sign-in flows allowed from one client address.
const FLOW_CAP_PER_ADDR: i64 = 20;
/// The message for a start that the caps refuse.
const CAP_MESSAGE: &str = "Too many sign-ins are in progress. Try again in a few minutes.";
/// The wait the caps tell the caller to use. No fixed number is set: "a few minutes".
const CAP_RETRY_SECS: i64 = 300;
/// The answer for any failed collect.
const HANDOFF_FAILED: &str = "The sign-in did not finish. Start it again.";

/// The `#sso_error=` reasons that are not link reasons.
const REASON_PROVIDER: &str = "provider_error";
const REASON_FLOW: &str = "flow_invalid";
const REASON_TOKEN: &str = "token_invalid";
const REASON_NO_EMAIL: &str = "no_email";
const REASON_EMAIL_UNVERIFIED: &str = "email_unverified";
/// The reason of a failed collect. It is an answer code, not a fragment reason.
const REASON_HANDOFF: &str = "sso_handoff_invalid";

/// The company sign-in settings and the provider handle. `AppState::oidc` holds one when
/// `PDM_OIDC_ISSUER` is set.
pub struct OidcSetup {
    /// The settings from the host environment (`oidc_config`).
    pub config: OidcConfig,
    /// The provider handle: discovery and keys, fetched on first use.
    pub provider: OidcProvider,
}

impl OidcSetup {
    /// Checks the provider settings and builds the handle. It makes no network call.
    pub fn new(config: OidcConfig) -> Result<Self, OidcError> {
        let provider = OidcProvider::new(oidc_client::OidcConfig {
            issuer: config.issuer.clone(),
            client_id: config.client_id.clone(),
            client_secret: config.client_secret.clone(),
            redirect_uri: config.redirect_uri.clone(),
            allow_http: config.allow_http,
        })?;
        Ok(Self { config, provider })
    }
}

// ── Pure helpers (tested below) ──────────────────────────────────────────

/// True when `path` is a return path the portal may open: one `/`, no `//` or `/\`, no CR, LF or
/// backslash, at most 512 characters.
pub fn return_path_ok(path: &str) -> bool {
    path.starts_with('/')
        && !path.starts_with("//")
        && !path.starts_with("/\\")
        && !path.contains('\\')
        && !path.chars().any(|c| c.is_control())
        && path.chars().count() <= 512
}

/// True when `value` is 64 lower-case hex characters (a browser hash or secret).
pub fn browser_hash_ok(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// True when the browser secret is present and is 64 lower-case hex characters.
pub fn browser_secret_ok(value: Option<&str>) -> bool {
    value.is_some_and(browser_hash_ok)
}

/// The lower-case hex SHA-256 of the text as UTF-8.
pub fn sha256_hex(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// Compares two strings without an early return: the time does not show where they differ.
/// A length difference makes them unequal. The lengths of the hashes are fixed, so that leaks
/// nothing.
pub fn digests_match(a: &str, b: &str) -> bool {
    let mut diff: u8 = u8::from(a.len() != b.len());
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// The `#sso_error=` reason for a failed provider step. A token check failure is
/// `token_invalid`. Every other failure is `provider_error`, including a setting that cannot be
/// used at run time.
pub fn error_fragment_reason(err: &OidcError) -> &'static str {
    match err {
        OidcError::TokenInvalid(_) => REASON_TOKEN,
        OidcError::ProviderError(_) | OidcError::Config(_) => REASON_PROVIDER,
    }
}

// ── Answers and redirects ────────────────────────────────────────────────

/// The `{ "error": { code, reason, message } }` answer of the API.
fn answer(status: StatusCode, code: &str, reason: &str, message: &str) -> Response {
    let body = json!({ "error": { "code": code, "reason": reason, "message": message } });
    (status, Json(body)).into_response()
}

/// The answer when SSO is off: the routes do not exist.
fn sso_off() -> AppError {
    AppError(PdmError::NotFound("company sign-in is off on this server".into()))
}

/// The 303 to the public address with a fragment. The return path is never in it.
fn fragment_redirect(public_url: &str, fragment: &str) -> Response {
    let location = format!("{public_url}/#{fragment}");
    (StatusCode::SEE_OTHER, [(header::LOCATION, location)]).into_response()
}

/// Logs a refusal at info level and sends the browser to `#sso_error=<reason>`.
fn refused(config: &OidcConfig, reason: &'static str, user: Option<Uuid>) -> Response {
    log_refusal(reason, user);
    fragment_redirect(&config.public_url, &format!("sso_error={reason}"))
}

fn log_refusal(reason: &str, user: Option<Uuid>) {
    match user {
        Some(user) => info!(reason, user = %user, "company sign-in refused"),
        None => info!(reason, "company sign-in refused"),
    }
}

/// A random 32 bytes in base64url, from the system random source.
fn random_token() -> Result<String, AppError> {
    let mut buf = [0u8; 32];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| AppError(PdmError::Internal("the server could not make a random value".into())))?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

// ── GET /auth/oidc/config ────────────────────────────────────────────────

/// GET /auth/oidc/config: whether the sign-in button shows, and its text.
pub async fn config(State(state): State<AppState>) -> Json<serde_json::Value> {
    match state.oidc.as_ref() {
        None => Json(json!({ "enabled": false })),
        Some(setup) => Json(json!({
            "enabled": true,
            "button": setup.config.button,
            "public_url": setup.config.public_url,
        })),
    }
}

// ── POST /auth/oidc/start ────────────────────────────────────────────────

#[derive(Deserialize)]
struct StartReq {
    browser_hash: String,
    return_path: String,
}

/// POST /auth/oidc/start: makes a sign-in flow and answers the provider's URL.
pub async fn start(
    State(state): State<AppState>,
    Extension(ip): Extension<ClientIp>,
    body: Bytes,
) -> Result<Response, AppError> {
    let Some(setup) = state.oidc.clone() else {
        return Err(sso_off());
    };
    let req: StartReq = serde_json::from_slice(&body).map_err(|_| {
        AppError(PdmError::BadRequest("the body needs browser_hash and return_path".into()))
    })?;
    if !browser_hash_ok(&req.browser_hash) {
        return Err(AppError(PdmError::BadRequest(
            "browser_hash must be 64 lower-case hex characters".into(),
        )));
    }
    if !return_path_ok(&req.return_path) {
        return Err(AppError(PdmError::BadRequest(
            "return_path must start with one / and stay on this site".into(),
        )));
    }

    let client_addr = ip.0.clone().unwrap_or_default();
    pdm_db::delete_old_oidc_flows(&state.pool).await?;
    let counts = pdm_db::count_unexpired_oidc_flows(&state.pool, &client_addr).await?;
    if counts.total >= FLOW_CAP_TOTAL || counts.from_addr >= FLOW_CAP_PER_ADDR {
        return Err(AppError(PdmError::TooManyRequests {
            retry_after_secs: CAP_RETRY_SECS,
            message: CAP_MESSAGE.into(),
        }));
    }

    let secrets = match oidc_client::new_flow_secrets() {
        Ok(secrets) => secrets,
        Err(err) => {
            warn!(reason = err.reason(), "company sign-in: the start could not make its secrets");
            return Ok(provider_unreachable());
        }
    };
    // The URL first, so a provider that is down leaves no flow row behind.
    let url = match setup
        .provider
        .authorization_url(&secrets.state, &secrets.nonce, &secrets.pkce_verifier)
        .await
    {
        Ok(url) => url,
        Err(err) => {
            warn!(reason = err.reason(), "company sign-in: the provider did not give its address");
            return Ok(provider_unreachable());
        }
    };

    let state_hash = sha256_hex(&secrets.state);
    pdm_db::insert_oidc_flow(
        &state.pool,
        &pdm_db::NewOidcFlow {
            state_hash: &state_hash,
            nonce: &secrets.nonce,
            pkce_verifier: &secrets.pkce_verifier,
            browser_hash: &req.browser_hash,
            return_path: &req.return_path,
            client_addr: &client_addr,
        },
    )
    .await?;

    Ok(Json(json!({ "url": url })).into_response())
}

/// The answer when the provider cannot be reached at the start.
fn provider_unreachable() -> Response {
    answer(
        StatusCode::SERVICE_UNAVAILABLE,
        "provider_error",
        REASON_PROVIDER,
        "The company sign-in is not reachable now. Try again.",
    )
}

// ── GET /auth/oidc/callback ──────────────────────────────────────────────

/// The query the provider sends back. Every field is optional: a bad or missing query goes to
/// `#sso_error=` as well, never to a JSON error.
#[derive(Deserialize, Default)]
pub struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// GET /auth/oidc/callback: checks the provider's answer and makes the hand-off.
/// Every outcome is a 303 to the public address: a fragment with the hand-off, or with the reason.
pub async fn callback(
    State(state): State<AppState>,
    query: Result<Query<CallbackQuery>, QueryRejection>,
) -> Result<Response, AppError> {
    let Some(setup) = state.oidc.clone() else {
        return Err(sso_off());
    };
    let q = match query {
        Ok(Query(q)) => q,
        Err(_) => CallbackQuery::default(),
    };
    match callback_steps(&state, &setup, q).await {
        Ok(response) => Ok(response),
        Err(_) => {
            // The database failed. The error text is not logged: it may hold a query value.
            warn!("company sign-in: a database step failed at the callback");
            Ok(refused(&setup.config, REASON_PROVIDER, None))
        }
    }
}

async fn callback_steps(
    state: &AppState,
    setup: &OidcSetup,
    q: CallbackQuery,
) -> Result<Response, AppError> {
    let config = &setup.config;

    // The flow is used at once, also on a failure: one use only.
    let flow = match q.state.as_deref().filter(|s| !s.is_empty()) {
        Some(value) => pdm_db::take_oidc_flow_by_state(&state.pool, &sha256_hex(value)).await?,
        None => None,
    };
    let Some(flow) = flow else {
        return Ok(refused(config, REASON_FLOW, None));
    };
    if q.error.is_some() {
        return Ok(refused(config, REASON_PROVIDER, None));
    }
    let Some(code) = q.code.filter(|c| !c.is_empty()) else {
        return Ok(refused(config, REASON_PROVIDER, None));
    };

    let login = match setup
        .provider
        .exchange_and_verify(&code, &flow.pkce_verifier, &flow.nonce)
        .await
    {
        Ok(login) => login,
        Err(err) => return Ok(refused(config, error_fragment_reason(&err), None)),
    };
    let email = login.email.clone().unwrap_or_default();

    let Some(org_id) = pdm_db::find_org_id_by_name(&state.pool, &config.org_name).await? else {
        warn!("PDM_OIDC_ORG names no organization");
        return Ok(refused(config, REASON_PROVIDER, None));
    };

    // The identity for this provider account, and the facts of its user.
    let identity = match pdm_db::get_user_identity(&state.pool, &config.issuer, &login.subject).await? {
        None => None,
        Some(row) => {
            // The identity's user must belong to the organization named by PDM_OIDC_ORG now.
            let in_org = pdm_db::get_user_by_id(&state.pool, row.user_id)
                .await?
                .is_some_and(|user| user.org_id == org_id);
            let facts = if in_org {
                pdm_db::get_user_sso_facts(&state.pool, row.user_id).await?
            } else {
                None
            };
            match facts {
                Some(user) => Some((row, user)),
                None => return Ok(refused(config, oidc_link::REASON_NO_ACCOUNT, None)),
            }
        }
    };
    let identity_facts = identity.as_ref().map(|(row, user)| IdentityFacts {
        confirmed: row.confirmed_at.is_some(),
        user: user.clone(),
    });

    // The email matters only for a first link, which matches the email in PDM. A sign-in through an
    // existing identity does not look at the email.
    let mut candidates = Vec::new();
    if identity.is_none() {
        if email.trim().is_empty() {
            return Ok(refused(config, REASON_NO_EMAIL, None));
        }
        if login.email_verified != Some(true) {
            return Ok(refused(config, REASON_EMAIL_UNVERIFIED, None));
        }
    }
    // The candidates for a new link: the users of the organization with this email.
    for user in pdm_db::find_users_by_email_in_org(&state.pool, &config.org_name, &email).await? {
        let links = pdm_db::list_user_identities(&state.pool, user.id).await?;
        let has_identity_for_issuer = links.iter().any(|link| link.issuer == config.issuer);
        candidates.push(Candidate { user, has_identity_for_issuer });
    }
    let known_user = identity
        .as_ref()
        .map(|(_, user)| user.id)
        .or_else(|| (candidates.len() == 1).then(|| candidates[0].user.id));

    let user_id = match oidc_link::decide(identity_facts.as_ref(), &email, &candidates) {
        LinkDecision::Refuse(reason) => return Ok(refused(config, reason, known_user)),
        LinkDecision::SignIn(user_id) => user_id,
        LinkDecision::LinkAndSignIn(user_id) => {
            let stored = pdm_db::insert_user_identity(
                &state.pool,
                user_id,
                &config.issuer,
                &login.subject,
                &email,
                true,
            )
            .await?;
            if stored.is_none() {
                return Ok(refused(config, oidc_link::REASON_LINK_CONFLICT, Some(user_id)));
            }
            pdm_db::record_audit(
                &state.pool,
                org_id,
                Some(user_id),
                "",
                "user.sso_link",
                "user",
                Some(user_id),
                None,
            )
            .await?;
            crate::routes::scim_relink_after_change(state, org_id).await;
            user_id
        }
        LinkDecision::LinkPending(user_id) => {
            let stored = pdm_db::insert_user_identity(
                &state.pool,
                user_id,
                &config.issuer,
                &login.subject,
                &email,
                false,
            )
            .await?;
            if stored.is_none() {
                return Ok(refused(config, oidc_link::REASON_LINK_CONFLICT, Some(user_id)));
            }
            pdm_db::record_audit(
                &state.pool,
                org_id,
                Some(user_id),
                "",
                "user.sso_link_pending",
                "user",
                Some(user_id),
                None,
            )
            .await?;
            return Ok(refused(config, oidc_link::REASON_LINK_PENDING, Some(user_id)));
        }
    };

    // Signed in: the hand-off goes in the fragment. It is 60 seconds and one use.
    let handoff = random_token()?;
    if !pdm_db::set_oidc_flow_handoff(&state.pool, flow.id, &sha256_hex(&handoff), user_id).await? {
        return Ok(refused(config, REASON_FLOW, Some(user_id)));
    }
    Ok(fragment_redirect(&config.public_url, &format!("sso={handoff}")))
}

// ── POST /auth/oidc/collect ──────────────────────────────────────────────

#[derive(Deserialize, Default)]
struct CollectReq {
    handoff: Option<String>,
    browser_secret: Option<String>,
}

/// POST /auth/oidc/collect: trades the hand-off and the browser secret for a web sign-in token
///. Every attempt uses up the hand-off.
pub async fn collect(
    State(state): State<AppState>,
    Extension(ip): Extension<ClientIp>,
    body: Bytes,
) -> Result<Response, AppError> {
    if state.oidc.is_none() {
        return Err(sso_off());
    }
    // Collect failures count on their own address key, so they cannot lock password sign-in.
    let ip_key = security::sso_ip_key(&ip);
    let req: CollectReq = serde_json::from_slice(&body).unwrap_or_default();

    // A locked address gets the 429 before anything is taken, so it burns no hand-off.
    security::check_ip_locked(&state, ip_key.as_deref()).await?;
    let Some(handoff) = req.handoff.filter(|h| !h.is_empty()) else {
        return collect_failed(&state, ip_key.as_deref(), None, "no hand-off in the request").await;
    };
    // A missing or malformed browser secret fails before the hand-off is taken.
    if !browser_secret_ok(req.browser_secret.as_deref()) {
        return collect_failed(&state, ip_key.as_deref(), None, "browser secret is malformed").await;
    }
    // The take uses up the hand-off, also when the rest fails below.
    let taken = pdm_db::take_oidc_flow_by_handoff(&state.pool, &sha256_hex(&handoff)).await?;
    let Some(flow) = taken else {
        return collect_failed(&state, ip_key.as_deref(), None, "hand-off not found, used or expired")
            .await;
    };

    let browser_secret = req.browser_secret.unwrap_or_default();
    if !digests_match(&sha256_hex(&browser_secret), &flow.browser_hash) {
        return collect_failed(&state, ip_key.as_deref(), flow.user_id, "browser secret differs").await;
    }
    let Some(user_id) = flow.user_id else {
        return collect_failed(&state, ip_key.as_deref(), None, "the flow has no user").await;
    };
    let facts = pdm_db::get_user_sso_facts(&state.pool, user_id).await?;
    let usable = facts
        .as_ref()
        .is_some_and(|u| u.active && u.kind == "staff" && u.sign_in == "sso");
    if !usable {
        return collect_failed(&state, ip_key.as_deref(), Some(user_id), "user no longer may sign in")
            .await;
    }
    let Some(user) = pdm_db::get_user_by_id(&state.pool, user_id).await? else {
        return collect_failed(&state, ip_key.as_deref(), Some(user_id), "user not found").await;
    };
    let org = pdm_db::get_org_by_id(&state.pool, user.org_id)
        .await?
        .ok_or_else(|| AppError(PdmError::Internal("org not found".into())))?;

    // The same web sign-in token that POST /auth/login makes, so the same session limits apply.
    // No throttle counter is cleared here.
    let token_value = format!("pdm_{}", Uuid::new_v4());
    // Made only while the account still signs in with the company sign-in. A move to a password
    // that committed after the checks above refuses here, with the same answer as the other checks.
    if !pdm_db::create_web_session_token_if(
        &state.pool,
        user.org_id,
        user.id,
        &sha256_hex(&token_value),
        "sso",
    )
    .await?
    {
        return collect_failed(&state, ip_key.as_deref(), Some(user_id), "user no longer may sign in")
            .await;
    }
    pdm_db::record_audit(
        &state.pool,
        user.org_id,
        Some(user.id),
        "",
        "user.sign_in_sso",
        "user",
        Some(user.id),
        None,
    )
    .await?;

    Ok(Json(json!({
        "token": token_value,
        "user": user,
        "org": org,
        "return_path": flow.return_path,
        "password_min_length": state.auth.password.rules.min_chars,
    }))
    .into_response())
}

/// A failed collect: counts it against the address, logs the cause, and answers 400.
async fn collect_failed(
    state: &AppState,
    ip_key: Option<&str>,
    user: Option<Uuid>,
    cause: &'static str,
) -> Result<Response, AppError> {
    security::note_ip_failure(state, ip_key).await?;
    match user {
        Some(user) => info!(reason = REASON_HANDOFF, cause, user = %user, "company sign-in refused"),
        None => info!(reason = REASON_HANDOFF, cause, "company sign-in refused"),
    }
    Ok(answer(StatusCode::BAD_REQUEST, "bad_request", REASON_HANDOFF, HANDOFF_FAILED))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn return_paths_stay_on_this_site() {
        assert!(return_path_ok("/"));
        assert!(return_path_ok("/?device=ABCD-1234"));
        assert!(return_path_ok("/parts/12?tab=files"));
        assert!(!return_path_ok(""));
        assert!(!return_path_ok("parts"));
        assert!(!return_path_ok("//evil.example/"));
        assert!(!return_path_ok("/\\evil.example"));
        assert!(!return_path_ok("/a\\b"));
        assert!(!return_path_ok("/a\r\nSet-Cookie: x"));
        assert!(!return_path_ok("/a\nb"));
        assert!(!return_path_ok("/\t/evil.example.test"));
        assert!(!return_path_ok("/a\x00b"));
        assert!(!return_path_ok("/a\x7fb"));
        assert!(!return_path_ok("https://evil.example/"));
        let long = format!("/{}", "a".repeat(512));
        assert!(!return_path_ok(&long), "513 characters");
        assert!(return_path_ok(&long[..512]), "512 characters");
    }

    #[test]
    fn browser_hashes_are_64_lower_case_hex() {
        let good = "0123456789abcdef".repeat(4);
        assert!(browser_hash_ok(&good));
        assert!(!browser_hash_ok(&good[..63]));
        assert!(!browser_hash_ok(&format!("{good}0")));
        assert!(!browser_hash_ok(&good.to_uppercase()));
        assert!(!browser_hash_ok(&format!("{}g", &good[..63])));
    }

    #[test]
    fn a_browser_secret_must_be_present_and_64_lower_case_hex() {
        let good = "0123456789abcdef".repeat(4);
        assert!(browser_secret_ok(Some(&good)));
        assert!(!browser_secret_ok(None), "missing");
        assert!(!browser_secret_ok(Some("")), "empty");
        assert!(!browser_secret_ok(Some(&good[..63])), "63 characters");
        assert!(!browser_secret_ok(Some(&good.to_uppercase())), "upper case");
        assert!(!browser_secret_ok(Some(&format!("{good}0"))), "65 characters");
    }

    #[test]
    fn the_hash_is_sha256_of_the_text_as_sent() {
        // The SHA-256 of the empty text, a known value.
        assert_eq!(
            sha256_hex(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn digests_compare_equal_only_when_every_byte_matches() {
        let a = sha256_hex("secret one");
        let b = sha256_hex("secret one");
        let c = sha256_hex("secret two");
        assert!(digests_match(&a, &b));
        assert!(!digests_match(&a, &c));
        assert!(!digests_match(&a, &a[..63]), "a shorter value differs");
        assert!(!digests_match("", &a));
        let mut flipped = a.clone();
        flipped.replace_range(63..64, if a.ends_with('0') { "1" } else { "0" });
        assert!(!digests_match(&a, &flipped), "a difference in the last byte");
    }

    #[test]
    fn provider_errors_map_to_fragment_reasons() {
        assert_eq!(error_fragment_reason(&OidcError::TokenInvalid("x")), "token_invalid");
        assert_eq!(error_fragment_reason(&OidcError::ProviderError("x")), "provider_error");
        assert_eq!(error_fragment_reason(&OidcError::Config("x")), "provider_error");
    }

    #[test]
    fn the_fragments_use_the_reason_names_of_the_portal() {
        let config = OidcConfig {
            issuer: "https://auth.example.test/application/o/pdm/".into(),
            client_id: "pdm".into(),
            client_secret: "s".into(),
            org_name: "Org".into(),
            button: "Sign in".into(),
            allow_http: false,
            public_url: "https://pdm.example.test".into(),
            redirect_uri: "https://pdm.example.test/auth/oidc/callback".into(),
        };
        let response = refused(&config, oidc_link::REASON_NO_ACCOUNT, None);
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let location = response.headers().get(axum::http::header::LOCATION).unwrap();
        assert_eq!(location, "https://pdm.example.test/#sso_error=no_account");
    }
}
