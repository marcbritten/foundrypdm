//! Mail through a connected mailbox: the connect routes, the provider cache and the access token
//! for a send.
//!
//! The token store and the refresh are in `mail_oauth`. This module holds the HTTP side. A refusal
//! logs its reason only. No log line and no answer holds a token, a code, the hand-off, the state,
//! the nonce, the verifier or the client secret.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use pdm_core::PdmError;
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};
use uuid::Uuid;

use crate::auth::Authed;
use crate::error::AppError;
use crate::mail::{self, MailEnv, MailSettings, SendableMail};
use crate::mail_oauth::{self, MailOAuthEnv, MailOAuthError};
use crate::oidc_client::{self, OidcError, OidcProvider};
use crate::oidc_routes::{browser_hash_ok, browser_secret_ok, digests_match, sha256_hex};
use crate::routes::{require_admin, require_org};
use crate::secrets::{self, Purpose, SettingsKey};
use crate::security::{self, ClientIp};
use crate::state::AppState;

/// Unexpired connect flows allowed in total.
const FLOW_CAP_TOTAL: i64 = 500;
/// Unexpired connect flows allowed for one admin.
const FLOW_CAP_PER_ADMIN: i64 = 20;
/// The message for a start that the caps refuse.
const CAP_MESSAGE: &str = "Too many mailbox connections are in progress. Try again in a few minutes.";
/// The wait the caps tell the caller to use.
const CAP_RETRY_SECS: i64 = 300;
/// The reasons of `#mailconnect_error=`.
const REASON_PROVIDER: &str = "provider_error";
const REASON_FLOW: &str = "flow_invalid";
const REASON_TOKEN: &str = "token_invalid";
const REASON_NO_EMAIL: &str = "no_email";
const REASON_NO_REFRESH: &str = "no_refresh_token";
/// The fragment reason when the settings changed since the connect started.
const REASON_SETTINGS: &str = "mail_settings_changed";
/// The reason of a failed collect. It is an answer code, not a fragment reason.
const REASON_HANDOFF: &str = "mail_handoff_invalid";
const HANDOFF_FAILED: &str = "The mailbox connection did not finish. Connect the mailbox again.";
/// The refusal when the settings changed while the mailbox was being connected.
const SETTINGS_CHANGED_COLLECT: &str =
    "The mail settings changed while the mailbox was being connected. Connect the mailbox again.";
const PUBLIC_URL_MESSAGE: &str =
    "Set PDM_PUBLIC_URL on the server, then restart it. The mailbox sign-in returns to that address.";

// ── Provider cache ───────────────────────────────────────────────────────

/// One provider handle per org connection. The handle keeps its discovery and key cache, so it is
/// kept between calls. A change to the issuer, the client ID, the client secret or the callback
/// address makes a new handle. The key is a hash, so no secret sits in it.
#[derive(Default)]
pub struct MailOAuthProviders {
    entries: Mutex<HashMap<Uuid, (String, Arc<OidcProvider>)>>,
}

impl MailOAuthProviders {
    /// The handle for the org's settings, made when the settings differ from the cached ones.
    pub fn get(&self, org: Uuid, config: oidc_client::OidcConfig) -> Result<Arc<OidcProvider>, OidcError> {
        let fingerprint = sha256_hex(&format!(
            "{}\n{}\n{}\n{}\n{}",
            config.issuer, config.client_id, config.client_secret, config.redirect_uri, config.allow_http
        ));
        if let Ok(map) = self.entries.lock()
            && let Some((cached, provider)) = map.get(&org)
            && *cached == fingerprint
        {
            return Ok(provider.clone());
        }
        let provider = Arc::new(OidcProvider::new(config)?);
        if let Ok(mut map) = self.entries.lock() {
            map.insert(org, (fingerprint, provider.clone()));
        }
        Ok(provider)
    }
}

// ── Pure helpers (tested below) ──────────────────────────────────────────

/// True when the From address's mailbox equals the signed-in account's email. The comparison
/// ignores case. A From address with a display name counts by its address.
pub fn email_matches_from(email: &str, from: &str) -> bool {
    match from.trim().parse::<lettre::message::Mailbox>() {
        Ok(mailbox) => mailbox.email.to_string().eq_ignore_ascii_case(email.trim()),
        Err(_) => false,
    }
}

/// True when the callback's `iss` is absent, or equals the flow's issuer (RFC 9207). Pure, so tests
/// can call it.
pub fn iss_matches(iss: Option<&str>, issuer: &str) -> bool {
    iss.is_none_or(|value| value == issuer)
}

/// The message for an account that differs from the From address.
pub fn mismatch_message(email: &str, from: &str) -> String {
    format!(
        "The Google account is {email}, but the From address is {}. Sign in as the From address, or change the From address.",
        from.trim()
    )
}

/// The refusal for a mail sign-in error: the fixed reason and message of `mail_oauth`.
pub fn refusal(error: MailOAuthError) -> AppError {
    AppError(PdmError::conflict_because(error.reason(), error.message()))
}

fn refusal_text(reason: &'static str, message: &'static str) -> AppError {
    AppError(PdmError::conflict_because(reason, message))
}

fn key_refusal(key: &SettingsKey) -> AppError {
    match key {
        SettingsKey::Broken(_) => refusal(MailOAuthError::SettingsKeyBroken),
        _ => refusal(MailOAuthError::SettingsKeyNotSet),
    }
}

/// What a connect flow needs from the saved settings: the kind (`google` or `oidc`), the issuer, the
/// client, the scopes and the extra authorization parameters. Its client secret is plain text in
/// memory only. It has no Debug output.
pub struct ConnectPlan {
    kind: &'static str,
    issuer: String,
    client_id: String,
    /// The JMAP session address (JMAP `oidc` only. Empty for Google.).
    session_url: String,
    client_secret: String,
    scopes: Vec<String>,
    extra: Vec<(&'static str, &'static str)>,
}

/// The plan for the saved mode. The Google preset is fixed in code.
pub fn plan_for(env: &MailOAuthEnv, mail: &MailSettings, key: &SettingsKey, org: Uuid) -> Result<ConnectPlan, AppError> {
    let (kind, issuer, scopes, extra): (&'static str, String, Vec<String>, Vec<(&'static str, &'static str)>) =
        match (mail.mode.as_str(), mail.jmap_auth.as_str()) {
            ("gmail_signed_in", _) => {
                let preset = mail_oauth::google_preset(env);
                let scopes = preset.scopes.iter().map(|s| s.to_string()).collect();
                ("google", preset.issuer, scopes, preset.extra.to_vec())
            }
            ("jmap", "oidc") => {
                let scopes: Vec<String> = mail.oauth_scopes.split_whitespace().map(str::to_string).collect();
                ("oidc", mail.oauth_issuer.clone(), scopes, Vec::new())
            }
            _ => {
                return Err(refusal_text(
                    "mail_oauth_mode",
                    "Choose the signed-in Google account, or JMAP with OpenID Connect, then save the settings.",
                ));
            }
        };
    if mail.oauth_client_id.is_empty() || issuer.is_empty() {
        return Err(refusal_text(
            "mail_oauth_settings_missing",
            "Enter the client ID (and the issuer for JMAP), then save the settings.",
        ));
    }
    let client_secret = mail::oauth_client_secret_for_send(key, org, &mail.oauth_client_secret_sealed)?;
    Ok(ConnectPlan {
        kind,
        issuer,
        client_id: mail.oauth_client_id.clone(),
        session_url: if kind == "oidc" { mail.jmap_session_url.clone() } else { String::new() },
        client_secret,
        scopes,
        extra,
    })
}

/// The kind, issuer and client ID that a connection made with these settings must keep. None when
/// the mode has no connection.
pub fn expected_binding(env: &MailOAuthEnv, mail: &MailSettings) -> Option<(&'static str, String, String)> {
    match (mail.mode.as_str(), mail.jmap_auth.as_str()) {
        ("gmail_signed_in", _) => Some(("google", mail_oauth::google_preset(env).issuer, mail.oauth_client_id.clone())),
        ("jmap", "oidc") => Some(("oidc", mail.oauth_issuer.clone(), mail.oauth_client_id.clone())),
        _ => None,
    }
}

/// True when a stored connection still matches the settings: same kind, issuer and client ID, and
/// for Google the From address is the connected account (case-insensitive).
pub fn binding_matches(conn: &pdm_db::MailOAuthConnection, mail: &MailSettings, env: &MailOAuthEnv) -> bool {
    match expected_binding(env, mail) {
        Some((kind, issuer, client_id)) => {
            conn.kind == kind
                && conn.issuer == issuer
                && conn.client_id == client_id
                && (kind != "google" || email_matches_from(&conn.account_email, &mail.from))
                && (kind != "oidc" || conn.jmap_session_url == mail.jmap_session_url)
        }
        None => false,
    }
}

/// True when a flow (or a stored binding) still matches the settings: kind, issuer and client ID,
/// and for JMAP the session address.
pub fn flow_matches_settings(
    kind: &str,
    issuer: &str,
    client_id: &str,
    session_url: &str,
    mail: &MailSettings,
    env: &MailOAuthEnv,
) -> bool {
    expected_binding(env, mail).is_some_and(|(k, i, c)| k == kind && i == issuer && c == client_id)
        && (kind != "oidc" || mail.jmap_session_url == session_url)
}

/// The Google check after a connect: the account email must be verified, then it must be the From
/// address. The message is the one the portal shows.
pub fn google_account_check(email: &str, verified: bool, from: &str) -> Result<(), String> {
    if !verified {
        return Err("The Google account's email is not verified.".into());
    }
    if email_matches_from(email, from) {
        Ok(())
    } else {
        Err(mismatch_message(email, from))
    }
}

/// The provider handle for a plan, from the cache (see `MailOAuthProviders`).
fn provider_for(state: &AppState, org: Uuid, plan: &ConnectPlan) -> Result<Arc<OidcProvider>, AppError> {
    let public = state
        .public_url
        .as_deref()
        .ok_or_else(|| refusal_text("mail_public_url_missing", PUBLIC_URL_MESSAGE))?;
    let config = oidc_client::OidcConfig {
        issuer: plan.issuer.clone(),
        client_id: plan.client_id.clone(),
        client_secret: plan.client_secret.clone(),
        redirect_uri: mail_oauth::callback_url(public),
        // Only the mail test switch allows http:// here.
        allow_http: state.mail_oauth.allow_http(),
    };
    state
        .mail_oauth_providers
        .get(org, config)
        .map_err(|_| refusal_text("mail_oauth_settings_invalid", "The sign-in settings are not valid. Check them in Settings, Mail."))
}

/// The settings for one send. A connected mailbox takes its access token here. The refusals of
/// `mail_oauth` come back with their reason. Call it before any row is created.
pub async fn sendable(state: &AppState, org: Uuid, mail: &MailSettings) -> Result<SendableMail, AppError> {
    let mut out = mail.for_sending(&state.settings_key, org)?;
    if !mail.uses_oauth() {
        return Ok(out);
    }
    // The binding is checked before any refresh or send: a changed mode, issuer, client or From
    // address sends no token anywhere.
    match pdm_db::get_mail_oauth_connection(&state.pool, org).await? {
        Some(conn) if binding_matches(&conn, mail, &state.mail_oauth) => {}
        Some(_) => return Err(refusal(MailOAuthError::SettingsChanged)),
        None => return Err(refusal(MailOAuthError::NotConnected)),
    }
    let (kind, issuer, client_id) =
        expected_binding(&state.mail_oauth, mail).ok_or_else(|| refusal(MailOAuthError::NotConnected))?;
    // The same binding is checked again on the locked row inside access_token.
    let session_url = if kind == "oidc" { mail.jmap_session_url.clone() } else { String::new() };
    let expected = mail_oauth::ExpectedBinding {
        kind,
        issuer,
        client_id,
        from: mail.from.clone(),
        session_url,
    };
    let plan = plan_for(&state.mail_oauth, mail, &state.settings_key, org)?;
    let provider = provider_for(state, org, &plan)?;
    let token = mail_oauth::access_token(&state.pool, &state.settings_key, org, &provider, &expected)
        .await
        .map_err(refusal)?;
    out.use_oauth_token(token);
    Ok(out)
}

/// The OAuth part of the settings view. A connection whose binding no longer matches the settings
/// shows status `reconnect` and `mismatch: true`.
fn oauth_json(conn: Option<&pdm_db::MailOAuthConnection>, public_url: Option<&str>, bound: bool) -> Value {
    json!({
        "connected": conn.is_some(),
        "kind": conn.map(|c| c.kind.as_str()),
        "account_email": conn.map(|c| c.account_email.as_str()),
        "status": conn.map(|c| if bound { c.status.as_str() } else { "reconnect" }),
        "mismatch": conn.is_some() && !bound,
        "connected_at": conn.map(|c| c.connected_at.to_rfc3339()),
        "callback_url": public_url.map(mail_oauth::callback_url),
    })
}

/// The mail settings as the portal reads them (GET /settings/mail). It holds no token and no
/// secret. Collect and disconnect answer with the same shape.
pub async fn settings_view(state: &AppState, org: Uuid) -> Result<Value, AppError> {
    let raw = pdm_db::get_mail_settings(&state.pool, org).await?;
    let mail = MailSettings::from_json(&raw);
    let mut v = mail.public(org, &state.settings_key);
    let conn = pdm_db::get_mail_oauth_connection(&state.pool, org).await?;
    let bound = conn.as_ref().is_none_or(|c| binding_matches(c, &mail, &state.mail_oauth));
    if let Some(o) = v.as_object_mut() {
        o.insert("oauth".into(), oauth_json(conn.as_ref(), state.public_url.as_deref(), bound));
    }
    Ok(v)
}

/// The error answer of the API: `{ "error": { code, reason, message } }`.
fn answer(status: StatusCode, code: &str, reason: &str, message: &str) -> Response {
    let body = json!({ "error": { "code": code, "reason": reason, "message": message } });
    (status, Json(body)).into_response()
}

/// The 303 to the public address with a fragment. The fragment holds the hand-off or a reason only.
fn fragment_redirect(public_url: &str, fragment: &str) -> Response {
    let location = format!("{}/#{fragment}", public_url.trim_end_matches('/'));
    (StatusCode::SEE_OTHER, [(header::LOCATION, location)]).into_response()
}

/// 32 random bytes in base64url, from the system random source.
fn random_handoff() -> Result<String, AppError> {
    let mut buf = [0u8; 32];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| AppError(PdmError::Internal("the server could not make a random value".into())))?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

// ── POST /settings/mail/oauth/start (admin) ──────────────────────────────

#[derive(Deserialize)]
pub struct StartReq {
    browser_hash: String,
}

/// POST /settings/mail/oauth/start: makes a connect flow and answers the provider's address.
pub async fn start(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    body: Bytes,
) -> Result<Response, AppError> {
    let admin = require_admin(&authed)?;
    let org = require_org(&authed);
    let req: StartReq = serde_json::from_slice(&body)
        .map_err(|_| AppError(PdmError::BadRequest("the body needs browser_hash".into())))?;
    if !browser_hash_ok(&req.browser_hash) {
        return Err(AppError(PdmError::BadRequest(
            "browser_hash must be 64 lower-case hex characters".into(),
        )));
    }
    if state.public_url.is_none() {
        return Err(refusal_text("mail_public_url_missing", PUBLIC_URL_MESSAGE));
    }
    if state.settings_key.ready().is_none() {
        return Err(key_refusal(&state.settings_key));
    }
    let raw = pdm_db::get_mail_settings(&state.pool, org).await?;
    let mail = MailSettings::from_json(&raw);
    let plan = plan_for(&state.mail_oauth, &mail, &state.settings_key, org)?;
    let provider = provider_for(&state, org, &plan)?;

    pdm_db::delete_old_mail_oauth_flows(&state.pool).await?;
    let counts = pdm_db::count_mail_oauth_flows(&state.pool, admin.id).await?;
    if counts.total >= FLOW_CAP_TOTAL || counts.per_admin >= FLOW_CAP_PER_ADMIN {
        return Err(AppError(PdmError::TooManyRequests {
            retry_after_secs: CAP_RETRY_SECS,
            message: CAP_MESSAGE.into(),
        }));
    }

    let flow = oidc_client::new_flow_secrets()
        .map_err(|_| AppError(PdmError::Internal("the server could not make random values".into())))?;
    let scopes: Vec<&str> = plan.scopes.iter().map(String::as_str).collect();
    // The URL first, so a provider that is down leaves no flow row behind.
    let url = provider
        .authorization_url_with(&flow.state, &flow.nonce, &flow.pkce_verifier, &scopes, &plan.extra)
        .await
        .map_err(|_| refusal(MailOAuthError::ProviderUnreachable))?;
    pdm_db::insert_mail_oauth_flow(
        &state.pool,
        &pdm_db::NewMailOAuthFlow {
            org_id: org,
            admin_user_id: admin.id,
            state_hash: &sha256_hex(&flow.state),
            nonce: &flow.nonce,
            pkce_verifier: &flow.pkce_verifier,
            browser_hash: &req.browser_hash,
            kind: plan.kind,
            issuer: &plan.issuer,
            client_id: &plan.client_id,
            jmap_session_url: &plan.session_url,
        },
    )
    .await?;
    Ok(Json(json!({ "url": url })).into_response())
}

// ── GET /auth/oauth/mail/callback (public) ───────────────────────────────

/// The query the provider sends back. Every field is optional.
#[derive(Deserialize, Default)]
pub struct MailCallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    /// The issuer that the provider names (RFC 9207). When present it must equal the flow's issuer.
    iss: Option<String>,
}

enum CallbackOutcome {
    Handoff(String),
    Refused(&'static str),
}

/// GET /auth/oauth/mail/callback: checks the provider's answer and seals the result into the flow.
/// Every outcome is a 303 to the public address, with a hand-off or a reason.
pub async fn callback(
    State(state): State<AppState>,
    Extension(ip): Extension<ClientIp>,
    query: Result<Query<MailCallbackQuery>, QueryRejection>,
) -> Result<Response, AppError> {
    let ip_key = security::mail_oauth_ip_key(&ip);
    security::check_ip_locked(&state, ip_key.as_deref()).await?;
    let public = state
        .public_url
        .clone()
        .ok_or_else(|| refusal_text("mail_public_url_missing", PUBLIC_URL_MESSAGE))?;
    let q = match query {
        Ok(Query(q)) => q,
        Err(_) => MailCallbackQuery::default(),
    };
    pdm_db::delete_old_mail_oauth_flows(&state.pool).await?;
    let outcome = match callback_steps(&state, q).await {
        Ok(outcome) => outcome,
        Err(_) => {
            // The database failed. The error text is not logged: it may hold a query value.
            warn!("mail connect: a database step failed at the callback");
            CallbackOutcome::Refused(REASON_PROVIDER)
        }
    };
    match outcome {
        CallbackOutcome::Handoff(handoff) => Ok(fragment_redirect(&public, &format!("mailconnect={handoff}"))),
        CallbackOutcome::Refused(reason) => {
            info!(reason, "mail connect refused");
            security::note_ip_failure(&state, ip_key.as_deref()).await?;
            Ok(fragment_redirect(&public, &format!("mailconnect_error={reason}")))
        }
    }
}

async fn callback_steps(state: &AppState, q: MailCallbackQuery) -> Result<CallbackOutcome, AppError> {
    // The flow is used at once, also on a failure: one use only.
    let flow = match q.state.as_deref().filter(|s| !s.is_empty()) {
        Some(value) => pdm_db::take_mail_oauth_flow_by_state(&state.pool, &sha256_hex(value)).await?,
        None => None,
    };
    let Some(flow) = flow else {
        return Ok(CallbackOutcome::Refused(REASON_FLOW));
    };
    // A callback from another issuer is refused like a bad state (RFC 9207).
    if !iss_matches(q.iss.as_deref(), &flow.issuer) {
        return Ok(CallbackOutcome::Refused(REASON_FLOW));
    }
    if q.error.is_some() {
        return Ok(CallbackOutcome::Refused(REASON_PROVIDER));
    }
    let Some(code) = q.code.filter(|c| !c.is_empty()) else {
        return Ok(CallbackOutcome::Refused(REASON_PROVIDER));
    };

    // The settings of the org now: the same provider handle that the start used.
    let mail = MailSettings::from_json(&pdm_db::get_mail_settings(&state.pool, flow.org_id).await?);
    let Ok(mut plan) = plan_for(&state.mail_oauth, &mail, &state.settings_key, flow.org_id) else {
        return Ok(CallbackOutcome::Refused(REASON_PROVIDER));
    };
    // The exchange uses the flow's own binding, never the settings of this moment. A changed
    // binding refuses. Only the client secret comes from the settings.
    if !flow_matches_settings(&flow.kind, &flow.issuer, &flow.client_id, &flow.jmap_session_url, &mail, &state.mail_oauth) {
        return Ok(CallbackOutcome::Refused(REASON_SETTINGS));
    }
    plan.issuer = flow.issuer.clone();
    plan.client_id = flow.client_id.clone();
    plan.session_url = flow.jmap_session_url.clone();
    let Ok(provider) = provider_for(state, flow.org_id, &plan) else {
        return Ok(CallbackOutcome::Refused(REASON_PROVIDER));
    };
    let (login, tokens) = match provider
        .exchange_and_verify_with_tokens(&code, &flow.pkce_verifier, &flow.nonce)
        .await
    {
        Ok(found) => found,
        Err(OidcError::TokenInvalid(_)) => return Ok(CallbackOutcome::Refused(REASON_TOKEN)),
        Err(_) => return Ok(CallbackOutcome::Refused(REASON_PROVIDER)),
    };
    let Some(email) = login.email.filter(|e| !e.trim().is_empty()) else {
        return Ok(CallbackOutcome::Refused(REASON_NO_EMAIL));
    };
    let Some(refresh) = tokens.refresh_token.clone() else {
        return Ok(CallbackOutcome::Refused(REASON_NO_REFRESH));
    };
    let expires_at = tokens
        .expires_in
        .and_then(|s| i64::try_from(s).ok())
        .map(|s| Utc::now().timestamp() + s);
    let result = json!({
        "kind": plan.kind,
        "account_email": email,
        "refresh_token": refresh,
        "access_token": tokens.access_token,
        "expires_at": expires_at,
        "email_verified": login.email_verified == Some(true),
    });
    let Some(ready) = state.settings_key.ready() else {
        return Ok(CallbackOutcome::Refused(REASON_PROVIDER));
    };
    let Ok(sealed) = secrets::seal(ready, Purpose::MailOAuthFlowResult, flow.org_id, &result.to_string()) else {
        return Ok(CallbackOutcome::Refused(REASON_PROVIDER));
    };

    // Signed in: the hand-off goes in the fragment. It is 60 seconds and one use.
    let handoff = random_handoff()?;
    if !pdm_db::set_mail_oauth_flow_handoff(&state.pool, flow.id, &sha256_hex(&handoff), &sealed).await? {
        return Ok(CallbackOutcome::Refused(REASON_FLOW));
    }
    Ok(CallbackOutcome::Handoff(handoff))
}

// ── POST /settings/mail/oauth/collect (admin) ────────────────────────────

#[derive(Deserialize, Default)]
pub struct CollectReq {
    handoff: Option<String>,
    browser_secret: Option<String>,
}

/// POST /settings/mail/oauth/collect: stores the connection. Every attempt uses up the hand-off.
pub async fn collect(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Extension(ip): Extension<ClientIp>,
    body: Bytes,
) -> Result<Response, AppError> {
    let admin = require_admin(&authed)?;
    let org = require_org(&authed);
    let ip_key = security::mail_oauth_ip_key(&ip);
    let req: CollectReq = serde_json::from_slice(&body).unwrap_or_default();

    // A locked address gets the 429 before anything is taken, so it burns no hand-off.
    security::check_ip_locked(&state, ip_key.as_deref()).await?;
    let Some(handoff) = req.handoff.clone().filter(|h| !h.is_empty()) else {
        return collect_failed(&state, ip_key.as_deref(), "no hand-off in the request").await;
    };
    if !browser_secret_ok(req.browser_secret.as_deref()) {
        return collect_failed(&state, ip_key.as_deref(), "browser secret is malformed").await;
    }
    // The take uses up the hand-off, also when the rest fails below.
    let Some(flow) = pdm_db::take_mail_oauth_flow_by_handoff(&state.pool, &sha256_hex(&handoff)).await? else {
        return collect_failed(&state, ip_key.as_deref(), "hand-off not found, used or expired").await;
    };
    let browser_secret = req.browser_secret.unwrap_or_default();
    if !digests_match(&sha256_hex(&browser_secret), &flow.browser_hash) {
        return collect_failed(&state, ip_key.as_deref(), "browser secret differs").await;
    }
    if flow.org_id != org || flow.admin_user_id != admin.id {
        return collect_failed(&state, ip_key.as_deref(), "another admin or org started the flow").await;
    }
    let Some(sealed) = flow.result_sealed.clone() else {
        return collect_failed(&state, ip_key.as_deref(), "the flow has no result").await;
    };
    let key = state.settings_key.ready().ok_or_else(|| key_refusal(&state.settings_key))?;
    let Some(result) = secrets::open(key, Purpose::MailOAuthFlowResult, org, &sealed)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    else {
        return collect_failed(&state, ip_key.as_deref(), "the flow result does not open").await;
    };
    let kind: &'static str = match flow.kind.as_str() {
        "google" => "google",
        "oidc" => "oidc",
        _ => return collect_failed(&state, ip_key.as_deref(), "the flow has no kind").await,
    };
    let email = result["account_email"].as_str().unwrap_or("").to_string();
    let refresh = result["refresh_token"].as_str().unwrap_or("").to_string();
    let access = result["access_token"].as_str().unwrap_or("").to_string();
    let expires_at = result["expires_at"].as_i64().and_then(|s| DateTime::from_timestamp(s, 0));
    if email.is_empty() || refresh.is_empty() || access.is_empty() {
        return collect_failed(&state, ip_key.as_deref(), "the flow result is incomplete").await;
    }

    let raw = pdm_db::get_mail_settings(&state.pool, org).await?;
    let mail = MailSettings::from_json(&raw);
    // The connection keeps the settings it was started with: any change refuses.
    if !flow_matches_settings(kind, &flow.issuer, &flow.client_id, &flow.jmap_session_url, &mail, &state.mail_oauth) {
        return Err(refusal_text("mail_settings_changed", SETTINGS_CHANGED_COLLECT));
    }
    match kind {
        "google" if mail.mode == "gmail_signed_in" => {
            let verified = result["email_verified"].as_bool().unwrap_or(false);
            if let Err(message) = google_account_check(&email, verified, &mail.from) {
                return Err(AppError(PdmError::conflict_because("mail_account_mismatch", message)));
            }
        }
        "oidc" if mail.mode == "jmap" && mail.jmap_auth == "oidc" => {
            mail::check_jmap_identity(&mail, &MailEnv::from_env(), &access).await?;
        }
        _ => {
            return Err(refusal_text(
                "mail_settings_changed",
                "The mail settings changed after the sign-in started. Connect the mailbox again.",
            ));
        }
    }

    let seal = |purpose, plain: &str| {
        secrets::seal(key, purpose, org, plain)
            .map_err(|_| AppError(PdmError::Internal("the mail sign-in could not be sealed".into())))
    };
    let refresh_sealed = seal(Purpose::MailOAuthRefreshToken, &refresh)?;
    let access_sealed = seal(Purpose::MailOAuthAccessToken, &access)?;
    // The settings are read again with the org row locked, and the write runs in the same
    // transaction, so a settings save cannot change the binding between the check and the write.
    let mut tx = state.pool.begin().await.map_err(PdmError::Db)?;
    let locked = MailSettings::from_json(&pdm_db::get_mail_settings_locked(&mut tx, org).await?);
    if !flow_matches_settings(kind, &flow.issuer, &flow.client_id, &flow.jmap_session_url, &locked, &state.mail_oauth) {
        return Err(refusal_text("mail_settings_changed", SETTINGS_CHANGED_COLLECT));
    }
    // The From address is checked again on the locked settings (Google only).
    if kind == "google" && !email_matches_from(&email, &locked.from) {
        return Err(AppError(PdmError::conflict_because(
            "mail_account_mismatch",
            mismatch_message(&email, &locked.from),
        )));
    }
    pdm_db::upsert_mail_oauth_connection(
        &mut *tx,
        &pdm_db::NewMailOAuthConnection {
            org_id: org,
            kind,
            issuer: &flow.issuer,
            client_id: &flow.client_id,
            account_email: &email,
            refresh_token_sealed: &refresh_sealed,
            access_token_sealed: Some(&access_sealed),
            access_expires_at: expires_at,
            jmap_session_url: &flow.jmap_session_url,
            connected_by: Some(admin.id),
        },
    )
    .await?;
    tx.commit().await.map_err(PdmError::Db)?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(admin.id),
        "mail_oauth",
        "mail.oauth_connected",
        "mail_connection",
        None,
        Some(json!({ "kind": kind, "account_email": email })),
    )
    .await?;
    Ok(Json(settings_view(&state, org).await?).into_response())
}

/// A failed collect: counts it against the address, logs the cause, and answers 400.
async fn collect_failed(state: &AppState, ip_key: Option<&str>, cause: &'static str) -> Result<Response, AppError> {
    security::note_ip_failure(state, ip_key).await?;
    info!(reason = REASON_HANDOFF, cause, "mail connect refused");
    Ok(answer(StatusCode::BAD_REQUEST, "bad_request", REASON_HANDOFF, HANDOFF_FAILED))
}

// ── DELETE /settings/mail/oauth (admin) ──────────────────────────────────

/// Asks the provider to revoke the stored refresh token before the row goes. This is best effort.
/// The answer is `None` when no connection is stored, `Some(true)` when the provider revoked it, and
/// `Some(false)` when it did not. No token is logged or returned.
async fn revoke_stored_grant(state: &AppState, org: Uuid) -> Option<bool> {
    let Ok(Some(conn)) = pdm_db::get_mail_oauth_connection(&state.pool, org).await else {
        return None;
    };
    let Some(key) = state.settings_key.ready() else {
        return Some(false);
    };
    let Ok(refresh) = secrets::open(key, Purpose::MailOAuthRefreshToken, org, &conn.refresh_token_sealed) else {
        return Some(false);
    };
    let Ok(raw) = pdm_db::get_mail_settings(&state.pool, org).await else {
        return Some(false);
    };
    let mail = MailSettings::from_json(&raw);
    let Ok(plan) = plan_for(&state.mail_oauth, &mail, &state.settings_key, org) else {
        return Some(false);
    };
    // Only the provider that issued the grant gets the revoke.
    if plan.issuer != conn.issuer || plan.client_id != conn.client_id {
        return Some(false);
    }
    let Ok(provider) = provider_for(state, org, &plan) else {
        return Some(false);
    };
    Some(provider.revoke_refresh_token(&refresh).await.is_ok())
}

/// DELETE /settings/mail/oauth: revokes the refresh token at the provider when it can, then removes
/// the connection. A failed revoke does not stop the removal. The answer says whether it worked
/// (`revoked`: true, false, or null when no connection was stored).
pub async fn disconnect(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<Value>, AppError> {
    let admin = require_admin(&authed)?;
    let org = require_org(&authed);
    let revoked = revoke_stored_grant(&state, org).await;
    if pdm_db::delete_mail_oauth_connection(&state.pool, org).await? {
        pdm_db::record_audit(
            &state.pool,
            org,
            Some(admin.id),
            "mail_oauth",
            "mail.oauth_disconnected",
            "mail_connection",
            None,
            None,
        )
        .await?;
    }
    let mut view = settings_view(&state, org).await?;
    view["revoked"] = json!(revoked);
    Ok(Json(view))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use ring::aead::{AES_256_GCM, LessSafeKey, UnboundKey};

    fn org() -> Uuid {
        Uuid::from_u128(0x5e)
    }

    fn ready_key() -> SettingsKey {
        let unbound = UnboundKey::new(&AES_256_GCM, &[0x42; 32]).expect("key");
        SettingsKey::Ready(Arc::new(LessSafeKey::new(unbound)))
    }

    fn oidc_settings(extra: Value) -> MailSettings {
        let mut base = json!({
            "mode": "jmap", "jmap_auth": "oidc", "from": "pdm@example.test",
            "jmap_session_url": "https://mail.example.test/jmap/session",
            "oauth_issuer": "https://auth.example.test/application/o/pdm/", "oauth_client_id": "pdm-mail",
        });
        if let (Some(b), Some(e)) = (base.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                b.insert(k.clone(), v.clone());
            }
        }
        MailSettings::from_json(&base)
    }

    fn no_key_env() -> MailEnv {
        MailEnv {
            gmail_key_file: None,
            gmail_api_url: String::new(),
            allow_http: false,
        }
    }

    #[test]
    fn the_from_address_must_be_the_signed_in_account() {
        assert!(email_matches_from("PDM@example.test", "pdm@example.test"));
        assert!(email_matches_from("pdm@example.test", "Foundry PDM <pdm@example.test>"));
        assert!(!email_matches_from("other@example.test", "pdm@example.test"));
        assert!(!email_matches_from("pdm@example.test", "not an address"));
        let message = mismatch_message("other@example.test", "pdm@example.test");
        assert!(message.contains("other@example.test") && message.contains("pdm@example.test"));
    }

    #[test]
    fn a_mail_sign_in_refusal_keeps_its_reason_and_is_a_conflict() {
        let err = refusal(MailOAuthError::ReconnectNeeded);
        assert_eq!(err.0.reason(), Some("mail_reconnect_needed"));
        let err = refusal(MailOAuthError::SettingsKeyBroken);
        assert_eq!(err.0.reason(), Some("settings_key_broken"));
    }

    #[test]
    fn the_fields_parse_with_their_defaults() {
        let plain = MailSettings::from_json(&json!({ "mode": "smtp" }));
        assert_eq!(plain.jmap_auth, "token");
        assert_eq!(plain.oauth_scopes, "openid email offline_access");
        let signed = MailSettings::from_json(&json!({ "mode": "gmail_signed_in", "oauth_scopes": "openid email" }));
        assert_eq!(signed.oauth_scopes, "openid email");
        assert!(signed.uses_oauth());
        assert!(!plain.uses_oauth());
    }

    #[test]
    fn the_client_secret_is_saved_sealed_and_never_plain() {
        let key = ready_key();
        let sealed = mail::oauth_client_secret_for_save(&key, org(), Some("client-secret-value"), "").expect("saved");
        assert!(sealed.starts_with("sealed:v1:"));
        let mut settings = oidc_settings(json!({}));
        settings.oauth_client_secret_sealed = sealed.clone();
        let stored = settings.to_stored_json();
        assert!(stored.get("oauth_client_secret_sealed").is_some());
        assert!(!stored.to_string().contains("client-secret-value"));
        let shown = settings.public(org(), &key);
        assert_eq!(shown["oauth_client_secret_set"], true);
        assert_eq!(shown["oauth_client_secret_state"], "sealed");
        assert!(!shown.to_string().contains("client-secret-value"));
    }

    #[test]
    fn a_new_client_secret_needs_a_ready_key() {
        let refused = mail::oauth_client_secret_for_save(&SettingsKey::NotSet, org(), Some("x"), "");
        assert_eq!(refused.err().and_then(|e| e.reason()), Some("settings_key_not_set"));
        let broken = mail::oauth_client_secret_for_save(&SettingsKey::Broken("file missing"), org(), Some("x"), "");
        assert_eq!(broken.err().and_then(|e| e.reason()), Some("settings_key_broken"));
    }

    #[test]
    fn a_connected_jmap_account_needs_no_static_token() {
        let settings = oidc_settings(json!({}));
        assert!(settings.configured_with(&no_key_env()));
        let mut without_issuer = oidc_settings(json!({ "oauth_issuer": "" }));
        without_issuer.oauth_issuer.clear();
        assert!(!without_issuer.configured_with(&no_key_env()));
    }

    #[test]
    fn the_access_token_is_hidden_in_debug_output() {
        let mut out = SendableMail::for_test(oidc_settings(json!({})));
        out.use_oauth_token("access-token-value".into());
        assert_eq!(out.as_settings().jmap_token, "access-token-value");
        let shown = format!("{out:?}");
        assert!(!shown.contains("access-token-value"), "{shown}");
        let settings_shown = format!("{:?}", out.as_settings());
        assert!(!settings_shown.contains("access-token-value"), "{settings_shown}");
        assert!(settings_shown.contains("oauth_access_token: \"<set>\""), "{settings_shown}");
    }

    #[test]
    fn the_plan_needs_a_client_and_an_issuer() {
        let env = MailOAuthEnv::from_values(None, None, None);
        let missing = oidc_settings(json!({ "oauth_client_id": "" }));
        let err = plan_for(&env, &missing, &ready_key(), org()).err().expect("refused");
        assert_eq!(err.0.reason(), Some("mail_oauth_settings_missing"));
        let plain = MailSettings::from_json(&json!({ "mode": "smtp", "from": "pdm@example.test" }));
        let err = plan_for(&env, &plain, &ready_key(), org()).err().expect("refused");
        assert_eq!(err.0.reason(), Some("mail_oauth_mode"));
        let google = MailSettings::from_json(&json!({ "mode": "gmail_signed_in", "oauth_client_id": "g-id" }));
        let plan = plan_for(&env, &google, &ready_key(), org()).expect("plan");
        assert_eq!(plan.kind, "google");
        assert!(plan.extra.contains(&("access_type", "offline")));
    }

    #[test]
    fn the_provider_cache_keeps_a_handle_until_a_setting_changes() {
        let config = |id: &str| oidc_client::OidcConfig {
            issuer: "https://auth.example.test/application/o/pdm/".into(),
            client_id: id.into(),
            client_secret: "s".into(),
            redirect_uri: "https://pdm.example.test/auth/oauth/mail/callback".into(),
            allow_http: false,
        };
        let cache = MailOAuthProviders::default();
        let first = cache.get(org(), config("a")).expect("provider");
        let again = cache.get(org(), config("a")).expect("provider");
        assert!(Arc::ptr_eq(&first, &again));
        let changed = cache.get(org(), config("b")).expect("provider");
        assert!(!Arc::ptr_eq(&first, &changed));
    }

    fn connection(kind: &str, issuer: &str, client_id: &str, email: &str) -> pdm_db::MailOAuthConnection {
        pdm_db::MailOAuthConnection {
            org_id: org(),
            kind: kind.into(),
            issuer: issuer.into(),
            client_id: client_id.into(),
            account_email: email.into(),
            jmap_session_url: "https://mail.example.test/jmap/session".into(),
            refresh_token_sealed: String::new(),
            access_token_sealed: None,
            access_expires_at: None,
            status: "ok".into(),
            last_error: None,
            connected_by: None,
            connected_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn a_connection_matches_only_the_settings_it_was_made_with() {
        let env = MailOAuthEnv::from_values(None, None, None);
        let google = MailSettings::from_json(&json!({
            "mode": "gmail_signed_in", "from": "pdm@example.test", "oauth_client_id": "g-id"
        }));
        let issuer = mail_oauth::GOOGLE_ISSUER;
        assert!(binding_matches(&connection("google", issuer, "g-id", "PDM@example.test"), &google, &env));
        assert!(!binding_matches(&connection("google", issuer, "other-id", "pdm@example.test"), &google, &env), "client changed");
        assert!(!binding_matches(&connection("google", issuer, "g-id", "boss@example.test"), &google, &env), "account is not the From address");
        assert!(!binding_matches(&connection("oidc", issuer, "g-id", "pdm@example.test"), &google, &env), "kind changed");
        let oidc = oidc_settings(json!({}));
        let oidc_issuer = "https://auth.example.test/application/o/pdm/";
        assert!(binding_matches(&connection("oidc", oidc_issuer, "pdm-mail", "pdm@example.test"), &oidc, &env));
        assert!(!binding_matches(&connection("oidc", "https://other.example.test/", "pdm-mail", "pdm@example.test"), &oidc, &env), "issuer changed");
        let smtp = MailSettings::from_json(&json!({ "mode": "smtp", "from": "pdm@example.test" }));
        assert!(!binding_matches(&connection("google", issuer, "g-id", "pdm@example.test"), &smtp, &env), "no connection mode");
    }

    #[test]
    fn a_flow_binding_breaks_when_the_jmap_session_address_changes() {
        let env = MailOAuthEnv::from_values(None, None, None);
        let oidc = oidc_settings(json!({}));
        let issuer = "https://auth.example.test/application/o/pdm/";
        assert!(flow_matches_settings("oidc", issuer, "pdm-mail", "https://mail.example.test/jmap/session", &oidc, &env));
        assert!(!flow_matches_settings("oidc", issuer, "pdm-mail", "https://old.example.test/jmap/session", &oidc, &env), "session changed");
        assert!(!flow_matches_settings("oidc", issuer, "other", "https://mail.example.test/jmap/session", &oidc, &env), "client changed");
    }

    #[test]
    fn a_callback_from_another_issuer_is_refused_like_a_bad_state() {
        let issuer = "https://auth.example.test/application/o/pdm/";
        assert!(iss_matches(None, issuer), "a callback without iss is allowed (RFC 9207 makes it optional)");
        assert!(iss_matches(Some(issuer), issuer));
        assert!(!iss_matches(Some("https://evil.example.test/"), issuer));
        assert!(!iss_matches(Some(""), issuer));
    }

    #[test]
    fn a_google_account_must_be_verified_and_be_the_from_address() {
        let unverified = google_account_check("pdm@example.test", false, "pdm@example.test").expect_err("refused");
        assert_eq!(unverified, "The Google account's email is not verified.");
        let other = google_account_check("boss@example.test", true, "pdm@example.test").expect_err("refused");
        assert!(other.contains("boss@example.test"));
        assert!(google_account_check("pdm@example.test", true, "PDM@example.test").is_ok());
    }
}
