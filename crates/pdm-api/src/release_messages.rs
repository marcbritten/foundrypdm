//! The release message endpoints and deliveries (issue #156 part 2): the org admin routes, the
//! endpoint secret, and the opener the worker uses to read a stored secret.
//!
//! A secret is shown once, when it is made. It is stored sealed with the settings key when the key
//! is ready, and in plain text when no key is set, as the SMTP password is.

use crate::auth::Authed;
use crate::error::AppError;
use crate::routes::{require_admin, require_org};
use crate::secrets::{self, Purpose, SettingsKey};
use crate::state::AppState;
use axum::Json;
use axum::extract::{Extension, Path, Query, State};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::Utc;
use pdm_core::PdmError;
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Deserialize)]
pub struct CreateEndpointReq {
    pub url: String,
    pub kinds: Vec<String>,
    pub enabled: Option<bool>,
}

#[derive(Deserialize)]
pub struct UpdateEndpointReq {
    pub url: Option<String>,
    pub kinds: Option<Vec<String>>,
    pub enabled: Option<bool>,
}

#[derive(Deserialize)]
pub struct DeliveriesQuery {
    pub endpoint_id: Option<Uuid>,
    pub status: Option<String>,
    pub limit: Option<i64>,
}

/// A new endpoint secret: "whsec_" and the standard base64 (padded) of 32 random bytes.
pub fn new_secret() -> Result<String, PdmError> {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| PdmError::Internal("the endpoint secret could not be made".into()))?;
    Ok(format!("whsec_{}", STANDARD.encode(bytes)))
}

/// The value to store for a new secret, by the state of the settings key. A ready key seals the
/// secret. With no key, the plain secret is stored unless the key is required. A broken key
/// refuses the new secret.
pub fn store_secret(
    key: &SettingsKey,
    require_key: bool,
    org_id: Uuid,
    plain: &str,
) -> Result<String, PdmError> {
    if let Some(ready) = key.ready() {
        return secrets::seal(ready, Purpose::ReleaseEndpointSecret, org_id, plain)
            .map_err(|_| PdmError::Internal("the endpoint secret could not be sealed".into()));
    }
    match key {
        SettingsKey::Broken(_) => Err(PdmError::conflict_because(
            "settings_key_broken",
            "The settings key file cannot be used. Fix PDM_SETTINGS_KEY_FILE, then try again.",
        )),
        SettingsKey::NotSet if require_key => Err(PdmError::conflict_because(
            "settings_key_not_set",
            "A settings key is required for an endpoint secret. Set PDM_SETTINGS_KEY_FILE, then try again.",
        )),
        _ => Ok(plain.to_string()),
    }
}

/// The plain secret from a stored value. A plain value comes back as it is. A sealed value opens
/// with the ready key.
pub fn open_endpoint_secret(
    key: &SettingsKey,
    org_id: Uuid,
    stored: &str,
) -> Result<String, String> {
    if !secrets::is_sealed(stored) {
        return Ok(stored.to_string());
    }
    let ready = key
        .ready()
        .ok_or_else(|| "no settings key is ready".to_string())?;
    secrets::open(ready, Purpose::ReleaseEndpointSecret, org_id, stored)
        .map_err(|_| "the secret does not open with this settings key".to_string())
}

/// "sealed", "plain" or "unreadable", as the contract names them.
fn secret_state(key: &SettingsKey, org_id: Uuid, stored: &str) -> &'static str {
    if !secrets::is_sealed(stored) {
        return "plain";
    }
    match open_endpoint_secret(key, org_id, stored) {
        Ok(_) => "sealed",
        Err(_) => "unreadable",
    }
}

/// The kinds of a request, each one a known kind, with no duplicates, in `MESSAGE_KINDS` order.
fn clean_kinds(kinds: &[String]) -> Result<Vec<String>, PdmError> {
    if kinds.is_empty() {
        return Err(PdmError::BadRequest(
            "choose at least one message kind".into(),
        ));
    }
    if let Some(unknown) = kinds
        .iter()
        .find(|kind| !pdm_erp::MESSAGE_KINDS.contains(&kind.as_str()))
    {
        return Err(PdmError::BadRequest(format!(
            "unknown message kind: {unknown}"
        )));
    }
    Ok(pdm_erp::MESSAGE_KINDS
        .iter()
        .filter(|known| kinds.iter().any(|kind| kind == *known))
        .map(|known| known.to_string())
        .collect())
}

/// The endpoint URL, checked and trimmed.
fn clean_url(url: &str, allow_http: bool) -> Result<String, PdmError> {
    pdm_erp::check_url(url, allow_http).map_err(PdmError::BadRequest)
}

/// One endpoint as the API answers it. The secret is never in it.
fn endpoint_json(e: &pdm_db::ReleaseEndpoint, key: &SettingsKey) -> Value {
    json!({
        "id": e.id,
        "url": e.url,
        "kinds": e.kinds,
        "enabled": e.enabled,
        "secret_state": secret_state(key, e.org_id, &e.secret),
        "created_at": e.created_at,
        "updated_at": e.updated_at,
    })
}

/// One delivery as the API answers it. The body is never in it.
fn delivery_json(d: &pdm_db::ReleaseDelivery) -> Value {
    json!({
        "id": d.id,
        "outbox_id": d.outbox_id,
        "endpoint_id": d.endpoint_id,
        "kind": d.kind,
        "status": d.status,
        "attempts": d.attempts,
        "next_try_at": d.next_try_at,
        "last_status": d.last_status,
        "last_error": d.last_error,
        "created_at": d.created_at,
        "updated_at": d.updated_at,
        "delivered_at": d.delivered_at,
    })
}

fn endpoint_not_found(endpoint_id: Uuid) -> AppError {
    AppError(PdmError::NotFound(format!(
        "release endpoint {endpoint_id}"
    )))
}

fn delivery_not_found(delivery_id: Uuid) -> AppError {
    AppError(PdmError::NotFound(format!(
        "release delivery {delivery_id}"
    )))
}

fn not_failed() -> AppError {
    AppError(PdmError::conflict_because(
        "delivery_not_failed",
        "Only a failed delivery can be tried again.",
    ))
}

/// GET /release-messages/endpoints: the organization's endpoints, oldest first. Org admin.
pub async fn list_endpoints(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<Value>, AppError> {
    require_admin(&authed)?;
    let org = require_org(&authed);
    let endpoints = pdm_db::list_release_endpoints(&state.pool, org).await?;
    Ok(Json(json!({
        "endpoints": endpoints
            .iter()
            .map(|e| endpoint_json(e, &state.settings_key))
            .collect::<Vec<_>>(),
    })))
}

/// POST /release-messages/endpoints: add an endpoint. The answer holds the secret, once. Org admin.
/// Audited as `release_endpoint.created`.
pub async fn create_endpoint(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<CreateEndpointReq>,
) -> Result<Json<Value>, AppError> {
    let admin = require_admin(&authed)?;
    let org = require_org(&authed);
    let url = clean_url(&body.url, state.release_messages.allow_http)?;
    let kinds = clean_kinds(&body.kinds)?;
    let enabled = body.enabled.unwrap_or(true);
    let secret = new_secret()?;
    let stored = store_secret(
        &state.settings_key,
        state.settings_key_required,
        org,
        &secret,
    )?;
    let endpoint = pdm_db::create_release_endpoint(
        &state.pool,
        org,
        &url,
        &kinds,
        enabled,
        &stored,
        Some(admin.id),
    )
    .await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(admin.id),
        "",
        "release_endpoint.created",
        "release_endpoint",
        Some(endpoint.id),
        Some(json!({ "url": pdm_erp::url_for_audit(&url), "kinds": kinds, "enabled": enabled })),
    )
    .await?;
    Ok(Json(json!({
        "endpoint": endpoint_json(&endpoint, &state.settings_key),
        "secret": secret,
    })))
}

/// PATCH /release-messages/endpoints/{endpoint_id}: change the URL, the kinds or the switch. Org
/// admin. Audited as `release_endpoint.updated`.
pub async fn update_endpoint(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(endpoint_id): Path<Uuid>,
    Json(body): Json<UpdateEndpointReq>,
) -> Result<Json<Value>, AppError> {
    let admin = require_admin(&authed)?;
    let org = require_org(&authed);
    if body.url.is_none() && body.kinds.is_none() && body.enabled.is_none() {
        return Err(AppError(PdmError::BadRequest("nothing to change".into())));
    }
    let url = body
        .url
        .as_deref()
        .map(|url| clean_url(url, state.release_messages.allow_http))
        .transpose()?;
    let kinds = body.kinds.as_deref().map(clean_kinds).transpose()?;
    let endpoint = pdm_db::update_release_endpoint(
        &state.pool,
        org,
        endpoint_id,
        url.as_deref(),
        kinds.as_deref(),
        body.enabled,
    )
    .await?
    .ok_or_else(|| endpoint_not_found(endpoint_id))?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(admin.id),
        "",
        "release_endpoint.updated",
        "release_endpoint",
        Some(endpoint.id),
        Some(json!({
            "url": pdm_erp::url_for_audit(&endpoint.url),
            "kinds": endpoint.kinds,
            "enabled": endpoint.enabled,
        })),
    )
    .await?;
    Ok(Json(
        json!({ "endpoint": endpoint_json(&endpoint, &state.settings_key) }),
    ))
}

/// DELETE /release-messages/endpoints/{endpoint_id}: delete an endpoint and its deliveries. Org
/// admin. Audited as `release_endpoint.deleted`.
pub async fn delete_endpoint(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(endpoint_id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    let admin = require_admin(&authed)?;
    let org = require_org(&authed);
    let endpoint = pdm_db::get_release_endpoint(&state.pool, org, endpoint_id)
        .await?
        .ok_or_else(|| endpoint_not_found(endpoint_id))?;
    if !pdm_db::delete_release_endpoint(&state.pool, org, endpoint_id).await? {
        return Err(endpoint_not_found(endpoint_id));
    }
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(admin.id),
        "",
        "release_endpoint.deleted",
        "release_endpoint",
        Some(endpoint_id),
        Some(json!({ "url": pdm_erp::url_for_audit(&endpoint.url) })),
    )
    .await?;
    Ok(Json(json!({ "ok": true })))
}

/// POST /release-messages/endpoints/{endpoint_id}/secret: make a new secret. The answer holds it,
/// once. The old secret stops working. Org admin. Audited as `release_endpoint.secret_changed`.
pub async fn new_endpoint_secret(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(endpoint_id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    let admin = require_admin(&authed)?;
    let org = require_org(&authed);
    let current = pdm_db::get_release_endpoint(&state.pool, org, endpoint_id)
        .await?
        .ok_or_else(|| endpoint_not_found(endpoint_id))?;
    let secret = new_secret()?;
    let stored = store_secret(
        &state.settings_key,
        state.settings_key_required,
        org,
        &secret,
    )?;
    let endpoint = pdm_db::set_release_endpoint_secret(&state.pool, org, endpoint_id, &stored)
        .await?
        .ok_or_else(|| endpoint_not_found(endpoint_id))?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(admin.id),
        "",
        "release_endpoint.secret_changed",
        "release_endpoint",
        Some(endpoint_id),
        Some(json!({ "url": pdm_erp::url_for_audit(&current.url) })),
    )
    .await?;
    Ok(Json(json!({
        "endpoint": endpoint_json(&endpoint, &state.settings_key),
        "secret": secret,
    })))
}

/// POST /release-messages/endpoints/{endpoint_id}/test: send a test message to the endpoint, even
/// when it is off. Nothing is stored. Org admin. Audited as `release_endpoint.tested`.
pub async fn test_endpoint(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(endpoint_id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    let admin = require_admin(&authed)?;
    let org = require_org(&authed);
    let endpoint = pdm_db::get_release_endpoint(&state.pool, org, endpoint_id)
        .await?
        .ok_or_else(|| endpoint_not_found(endpoint_id))?;
    let plain = open_endpoint_secret(&state.settings_key, org, &endpoint.secret).map_err(|_| {
        PdmError::conflict_because(
            "settings_secret_unreadable",
            "The endpoint secret cannot be read. Check the settings key, or make a new secret.",
        )
    })?;
    let id = Uuid::new_v4();
    let body = pdm_erp::message_body(
        id,
        pdm_erp::TEST_MESSAGE_TYPE,
        Utc::now(),
        json!({ "endpoint_id": endpoint.id }),
    );
    let sender = pdm_erp::Sender::new(state.release_messages.allow_http)?;
    let answer = sender
        .send(
            &endpoint.url,
            &plain,
            &pdm_erp::Outgoing {
                message_id: id,
                kind: pdm_erp::TEST_MESSAGE_TYPE,
                delivery_id: Uuid::new_v4(),
                body: &body,
            },
        )
        .await;
    let delivered = matches!(answer, pdm_erp::Answer::Status(s) if (200..300).contains(&s));
    let status = pdm_erp::status_code(&answer);
    let error = pdm_erp::error_text(&answer);
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(admin.id),
        "",
        "release_endpoint.tested",
        "release_endpoint",
        Some(endpoint_id),
        Some(json!({
            "url": pdm_erp::url_for_audit(&endpoint.url),
            "delivered": delivered,
            "status": status,
        })),
    )
    .await?;
    Ok(Json(json!({
        "delivered": delivered,
        "status": status,
        "error": error,
    })))
}

/// GET /release-messages/deliveries: the newest deliveries, with the optional endpoint and status
/// filters. Org admin.
pub async fn list_deliveries(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Query(q): Query<DeliveriesQuery>,
) -> Result<Json<Value>, AppError> {
    require_admin(&authed)?;
    let org = require_org(&authed);
    let status = match q.status.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(s @ ("pending" | "delivered" | "failed")) => Some(s),
        Some(_) => {
            return Err(AppError(PdmError::BadRequest(
                "status must be pending, delivered or failed".into(),
            )));
        }
    };
    if let Some(endpoint_id) = q.endpoint_id {
        let found = pdm_db::get_release_endpoint(&state.pool, org, endpoint_id).await?;
        if found.is_none() {
            return Err(endpoint_not_found(endpoint_id));
        }
    }
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let deliveries =
        pdm_db::list_release_deliveries(&state.pool, org, q.endpoint_id, status, limit).await?;
    Ok(Json(json!({
        "deliveries": deliveries.iter().map(delivery_json).collect::<Vec<_>>(),
    })))
}

/// POST /release-messages/deliveries/{delivery_id}/retry: set a failed delivery to pending again.
/// Org admin. Audited as `release_delivery.retried`.
pub async fn retry_delivery(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(delivery_id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    let admin = require_admin(&authed)?;
    let org = require_org(&authed);
    let delivery = pdm_db::get_release_delivery(&state.pool, org, delivery_id)
        .await?
        .ok_or_else(|| delivery_not_found(delivery_id))?;
    if delivery.status != "failed" {
        return Err(not_failed());
    }
    let Some(retried) = pdm_db::retry_release_delivery(&state.pool, org, delivery_id).await? else {
        return Err(not_failed());
    };
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(admin.id),
        "",
        "release_delivery.retried",
        "release_delivery",
        Some(delivery_id),
        Some(json!({
            "endpoint_id": retried.endpoint_id,
            "outbox_id": retried.outbox_id,
            "kind": retried.kind,
        })),
    )
    .await?;
    Ok(Json(json!({ "delivery": delivery_json(&retried) })))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn org_a() -> Uuid {
        Uuid::from_u128(7)
    }

    fn org_b() -> Uuid {
        Uuid::from_u128(8)
    }

    /// A ready settings key, read from a temp key file that is removed at once.
    fn ready_key() -> SettingsKey {
        let path =
            std::env::temp_dir().join(format!("pdm-release-key-test-{}.key", Uuid::new_v4()));
        std::fs::write(&path, "2a".repeat(32)).unwrap();
        let key = secrets::from_env_value(path.to_str());
        let _ = std::fs::remove_file(&path);
        assert!(matches!(key, SettingsKey::Ready(_)));
        key
    }

    #[test]
    fn new_secret_is_whsec_and_32_random_bytes() {
        let a = new_secret().unwrap();
        let b = new_secret().unwrap();
        let rest = a.strip_prefix("whsec_").expect("the whsec_ prefix");
        assert_eq!(STANDARD.decode(rest).expect("standard base64").len(), 32);
        assert_ne!(a, b);
        assert!(pdm_erp::sign(&a, "msg_1", 1_614_265_330, "{}").is_ok());
    }

    #[test]
    fn a_secret_is_sealed_with_a_ready_key_and_opens_for_its_org_only() {
        let key = ready_key();
        let plain = new_secret().unwrap();
        let stored = store_secret(&key, false, org_a(), &plain).unwrap();
        assert!(stored.starts_with("sealed:v1:"));
        assert_eq!(open_endpoint_secret(&key, org_a(), &stored).unwrap(), plain);
        assert_eq!(secret_state(&key, org_a(), &stored), "sealed");
        assert!(open_endpoint_secret(&key, org_b(), &stored).is_err());
    }

    #[test]
    fn without_a_ready_key_a_secret_is_plain_or_refused() {
        let plain = "whsec_abc";
        assert_eq!(
            store_secret(&SettingsKey::NotSet, false, org_a(), plain).unwrap(),
            plain
        );
        assert_eq!(secret_state(&SettingsKey::NotSet, org_a(), plain), "plain");

        let e = store_secret(&SettingsKey::NotSet, true, org_a(), plain).expect_err("refused");
        assert_eq!(e.reason(), Some("settings_key_not_set"));

        let broken = SettingsKey::Broken("file missing");
        let e = store_secret(&broken, false, org_a(), plain).expect_err("refused");
        assert_eq!(e.reason(), Some("settings_key_broken"));
    }

    #[test]
    fn a_sealed_secret_with_no_ready_key_is_unreadable() {
        let key = ready_key();
        let stored = store_secret(&key, false, org_a(), "whsec_abc").unwrap();
        assert!(open_endpoint_secret(&SettingsKey::NotSet, org_a(), &stored).is_err());
        assert_eq!(
            secret_state(&SettingsKey::NotSet, org_a(), &stored),
            "unreadable"
        );
    }

    #[test]
    fn clean_kinds_keeps_known_kinds_once_in_order() {
        assert!(matches!(
            clean_kinds(&[]),
            Err(PdmError::BadRequest(ref m)) if m == "choose at least one message kind"
        ));
        let got = clean_kinds(&[
            "item.obsoleted".into(),
            "release.published".into(),
            "release.published".into(),
        ])
        .unwrap();
        assert_eq!(
            got,
            vec![
                "release.published".to_string(),
                "item.obsoleted".to_string()
            ]
        );
        assert!(matches!(
            clean_kinds(&["release.created".into()]),
            Err(PdmError::BadRequest(ref m)) if m == "unknown message kind: release.created"
        ));
    }

    #[test]
    fn endpoint_json_holds_no_secret() {
        let now = Utc::now();
        let e = pdm_db::ReleaseEndpoint {
            id: Uuid::new_v4(),
            org_id: org_a(),
            url: "https://erp.example.com/hook".into(),
            kinds: vec!["release.published".into()],
            enabled: true,
            secret: "whsec_abc".into(),
            created_by: None,
            created_at: now,
            updated_at: now,
        };
        let v = endpoint_json(&e, &SettingsKey::NotSet);
        assert!(v.get("secret").is_none());
        assert_eq!(v["secret_state"], "plain");
        assert!(!v.to_string().contains("whsec_abc"));
    }
}
