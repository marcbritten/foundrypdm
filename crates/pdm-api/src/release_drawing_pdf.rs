//! Org setting: each release queues a PDF of its drawings.
//!
//! With `release_drawing_pdf` on, each release (direct, preliminary, or made by an approval
//! decision) queues one `drawing.pdf` job that makes a fixed PDF of each drawing of the
//! release. Any member can read the setting. Only admins change it. Default off.

use axum::Json;
use axum::extract::{Extension, State};
use serde::Deserialize;

use crate::auth::Authed;
use crate::error::AppError;
use crate::routes::{require_admin, require_org};
use crate::state::AppState;

/// The key in the organization's `settings` that the release transaction reads.
pub(crate) const KEY: &str = pdm_db::RELEASE_DRAWING_PDF_KEY;

#[derive(Deserialize)]
pub struct ReleaseDrawingPdfReq {
    pub release_drawing_pdf: bool,
}

fn answer(on: bool) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "release_drawing_pdf": on }))
}

/// GET /settings/release-drawing-pdf: whether each release queues the drawing PDFs (default off).
pub async fn get_release_drawing_pdf(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    Ok(answer(
        pdm_db::org_setting_bool(&state.pool, org, KEY).await?,
    ))
}

/// PUT /settings/release-drawing-pdf: turn the drawing PDFs at release on or off (admin).
/// Answers with the value the release reads next.
pub async fn put_release_drawing_pdf(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<ReleaseDrawingPdfReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_admin(&authed)?;
    let org = require_org(&authed);
    pdm_db::set_org_setting_bool(&state.pool, org, KEY, body.release_drawing_pdf).await?;
    Ok(answer(
        pdm_db::org_setting_bool(&state.pool, org, KEY).await?,
    ))
}
