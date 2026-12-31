//! Org settings of the release BOM check.
//!
//! `release_bom_check`: what a production release does with parts that are not released. `warn`
//! (the default) releases as before, and the release answer lists the warnings. `strict` refuses a
//! production release when a `model` or `assembly` line of the version has no release, has only a
//! preliminary release, or is a name the PDM does not hold.
//!
//! `release_bom_skip_purchased` (default false): a purchased part needs no production release. With
//! it on, such a line gives no warning and does not refuse a release. A purchased name that the PDM
//! does not hold still warns and refuses.
//!
//! Any member can read the settings. Only admins change them.

use axum::Json;
use axum::extract::{Extension, State};
use pdm_core::PdmError;
use serde::Deserialize;

use crate::auth::Authed;
use crate::error::AppError;
use crate::routes::{require_admin, require_org};
use crate::state::AppState;

/// The body of `PUT /settings/release-bom`. Each field is optional. An absent field keeps its
/// value. A body with neither field is refused.
#[derive(Deserialize)]
pub struct ReleaseBomCheckReq {
    pub release_bom_check: Option<String>,
    pub release_bom_skip_purchased: Option<bool>,
}

/// The stored values of both settings, with their defaults.
async fn answer(state: &AppState, org: uuid::Uuid) -> Result<Json<serde_json::Value>, AppError> {
    let check = pdm_db::org_setting_text(&state.pool, org, pdm_db::RELEASE_BOM_CHECK_KEY)
        .await?
        .unwrap_or_else(|| "warn".to_string());
    let skip_purchased =
        pdm_db::org_setting_bool(&state.pool, org, pdm_db::RELEASE_BOM_SKIP_PURCHASED_KEY).await?;
    Ok(Json(serde_json::json!({
        "release_bom_check": check,
        "release_bom_skip_purchased": skip_purchased,
    })))
}

/// GET /settings/release-bom: the check (`warn` or `strict`, default `warn`) and the purchased
/// setting (default false).
pub async fn get_release_bom_check(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    answer(&state, org).await
}

/// PUT /settings/release-bom: set either or both settings (admin). Answers with the values the
/// release route will now read. 422 when the check is not `warn` or `strict`, or when the body
/// names neither setting.
pub async fn put_release_bom_check(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<ReleaseBomCheckReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_admin(&authed)?;
    let org = require_org(&authed);
    if body.release_bom_check.is_none() && body.release_bom_skip_purchased.is_none() {
        return Err(AppError(PdmError::Validation(
            "send release_bom_check, release_bom_skip_purchased or both".into(),
        )));
    }
    if let Some(check) = &body.release_bom_check
        && check != "warn"
        && check != "strict"
    {
        return Err(AppError(PdmError::Validation(
            "release_bom_check must be warn or strict".into(),
        )));
    }
    if let Some(check) = &body.release_bom_check {
        pdm_db::set_org_setting_text(&state.pool, org, pdm_db::RELEASE_BOM_CHECK_KEY, check).await?;
    }
    if let Some(skip) = body.release_bom_skip_purchased {
        pdm_db::set_org_setting_bool(
            &state.pool,
            org,
            pdm_db::RELEASE_BOM_SKIP_PURCHASED_KEY,
            skip,
        )
        .await?;
    }
    answer(&state, org).await
}
