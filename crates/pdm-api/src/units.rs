//! Organization default units and per-user overrides.
//!
//! `GET/PUT /settings/units` — the organization's defaults (`pdm_core::units::UnitSettings`):
//! the display, export/DXF and nesting units plus decimal places per unit. Any member reads
//! them: the portal shows lengths in these units. Only admins change them, and a change is
//! audited as `org.units_updated`.
//!
//! `GET/PUT /me/units` — the caller's own overrides of the display and export units
//! (`UserUnitPrefs`). A member may work in inches while the organization shows millimetres;
//! clearing an override (null) follows the organization again. The nesting unit and the
//! precision are not user-settable: the nesting unit is chosen per job in the panel, and the
//! precision belongs to the organization.
//!
//! Both reads answer `{ org, user, effective }`: the organization defaults, the caller's
//! overrides, and the units the caller actually gets (their overrides where set, the
//! organization default otherwise).

use axum::Json;
use axum::extract::{DefaultBodyLimit, Extension, State};
use axum::routing::{MethodRouter, get};
use bytes::Bytes;
use serde_json::Value;

use pdm_core::PdmError;
use pdm_core::units::{UnitSettings, UserUnitPrefs};

use crate::auth::{Authed, require_user};
use crate::error::AppError;
use crate::state::AppState;

/// A units body is a few dozen bytes; anything larger is refused before it is read.
const MAX_BODY_BYTES: usize = 4 * 1024;

/// The organization defaults' handlers, with the body limit.
pub fn method_router() -> MethodRouter<AppState> {
    get(get_units).put(put_units).layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
}

/// The caller's own overrides' handlers, with the body limit.
pub fn me_router() -> MethodRouter<AppState> {
    get(get_my_units).put(put_my_units).layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
}

/// The three views of the units: the organization defaults, the caller's overrides, and what
/// the caller gets. A caller without a user identity (a token with no user behind it) has no
/// overrides of its own; the organization defaults are what it gets.
fn units_json(
    org: &UnitSettings,
    user: Option<&UserUnitPrefs>,
) -> Json<Value> {
    let user = user.copied().unwrap_or_default();
    Json(serde_json::json!({
        "org": org.to_json(),
        "user": user.to_json(),
        "effective": org.with_user_overrides(&user).to_json(),
    }))
}

/// The caller's unit overrides, or none for a caller without a user.
async fn my_prefs(state: &AppState, authed: &Authed) -> Result<Option<UserUnitPrefs>, AppError> {
    match authed.user.as_ref() {
        Some(user) => Ok(Some(
            pdm_db::get_user_unit_prefs(&state.pool, user.id).await?,
        )),
        None => Ok(None),
    }
}

/// GET /settings/units → `{ org, user, effective }` (the org defaults until an admin changes
/// them: millimetres to display and export, inches for a fresh nest panel).
pub async fn get_units(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<Value>, AppError> {
    let org = pdm_db::get_org_units(&state.pool, authed.org_id).await?;
    Ok(units_json(&org, my_prefs(&state, &authed).await?.as_ref()))
}

/// PUT /settings/units (admin) — a partial update: only the fields the body carries change.
/// The role is checked before the body is parsed, so a member who is not an admin always gets
/// 403. Answers the stored organization defaults and the caller's effective units.
pub async fn put_units(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    body: Bytes,
) -> Result<Json<Value>, AppError> {
    let user = require_user(&authed)?;
    if user.role != "admin" {
        return Err(AppError(PdmError::Forbidden("admin only".into())));
    }
    let body: Value = serde_json::from_slice(&body)
        .map_err(|e| AppError(PdmError::BadRequest(format!("units: {e}"))))?;
    let org = pdm_db::update_org_units(&state.pool, authed.org_id, &body).await?;
    pdm_db::record_audit(
        &state.pool,
        authed.org_id,
        Some(user.id),
        "",
        "org.units_updated",
        "organization",
        Some(authed.org_id),
        Some(org.to_json()),
    )
    .await?;
    Ok(units_json(&org, my_prefs(&state, &authed).await?.as_ref()))
}

/// GET /me/units → `{ org, user, effective }` for the caller.
pub async fn get_my_units(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<Value>, AppError> {
    let org = pdm_db::get_org_units(&state.pool, authed.org_id).await?;
    Ok(units_json(&org, my_prefs(&state, &authed).await?.as_ref()))
}

/// PUT /me/units — the caller's own overrides: `{ "display": "mm" | "in" | null, "export": … }`.
/// A null (or a missing field) clears that override, so the caller follows the organization
/// again. Answers the stored overrides and the caller's effective units.
pub async fn put_my_units(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    body: Bytes,
) -> Result<Json<Value>, AppError> {
    let user = require_user(&authed)?;
    let body: Value = serde_json::from_slice(&body)
        .map_err(|e| AppError(PdmError::BadRequest(format!("units: {e}"))))?;
    let prefs = UserUnitPrefs::parse(&body)?;
    pdm_db::set_user_unit_prefs(&state.pool, user.id, &prefs).await?;
    let org = pdm_db::get_org_units(&state.pool, authed.org_id).await?;
    Ok(units_json(&org, Some(&prefs)))
}