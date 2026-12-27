//! Org setting: what a production release does with parts that are not released.
//!
//! `warn` (the default) releases as before, and the release answer lists the warnings. `strict`
//! refuses a production release when a `model` or `assembly` line of the version has no release,
//! has only a preliminary release, or is a name the PDM does not hold. Any member can read the
//! setting. Only admins change it.

use axum::Json;
use axum::extract::{Extension, State};
use pdm_core::PdmError;
use serde::Deserialize;

use crate::auth::Authed;
use crate::error::AppError;
use crate::routes::{require_admin, require_org};
use crate::state::AppState;

#[derive(Deserialize)]
pub struct ReleaseBomCheckReq {
    pub release_bom_check: String,
}

fn answer(value: &str) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "release_bom_check": value }))
}

/// The stored value, or `warn` when the organization has none.
async fn stored_value(state: &AppState, org: uuid::Uuid) -> Result<String, AppError> {
    let value = pdm_db::org_setting_text(&state.pool, org, pdm_db::RELEASE_BOM_CHECK_KEY).await?;
    Ok(value.unwrap_or_else(|| "warn".to_string()))
}

/// GET /settings/release-bom: `warn` or `strict`. The default is `warn`.
pub async fn get_release_bom_check(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    Ok(answer(&stored_value(&state, org).await?))
}

/// PUT /settings/release-bom: set the check to `warn` or `strict` (admin).
/// Answers with the value the release route will now read.
pub async fn put_release_bom_check(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<ReleaseBomCheckReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_admin(&authed)?;
    let org = require_org(&authed);
    if body.release_bom_check != "warn" && body.release_bom_check != "strict" {
        return Err(AppError(PdmError::Validation(
            "release_bom_check must be warn or strict".into(),
        )));
    }
    pdm_db::set_org_setting_text(
        &state.pool,
        org,
        pdm_db::RELEASE_BOM_CHECK_KEY,
        &body.release_bom_check,
    )
    .await?;
    Ok(answer(&stored_value(&state, org).await?))
}
