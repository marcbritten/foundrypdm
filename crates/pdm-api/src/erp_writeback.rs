//! The ERP write-back routes (issue #156 part 3): the ERP writes only the fields it owns.
//!
//! - The external IDs of an item, one per outside system, the way projects carry them. A mapping
//!   record never uses a name: the ERP finds its item by its own ID.
//! - The sync status of a release in a system: `pending`, `synced` with the ERP reference, or
//!   `failed` with the reason. The portal shows it on the release.
//!
//! A write needs an editor user or an integration token with the `erp.write` scope (see
//! [`crate::scopes`]); the token has no user behind it, and the audit rows name no actor. The
//! `erp.*` item properties go through the property routes in `routes.rs`, which check the same
//! scope for the `erp.` prefix.

use crate::auth::Authed;
use crate::error::AppError;
use crate::routes::require_org;
use crate::scopes;
use crate::state::AppState;
use axum::Json;
use axum::extract::{Extension, Path, State};
use pdm_core::PdmError;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

/// The writer of a write-back field: the editor user behind a full token, or `None` for an
/// integration token, which must carry `erp.write`. The scope gate refuses a scoped token on a
/// write-back route without the scope; this checks it here too, so the handlers are safe on
/// their own.
pub(crate) fn require_writer(authed: &Authed) -> Result<Option<Uuid>, AppError> {
    if scopes::is_full(authed) {
        Ok(Some(crate::routes::require_role(authed, "editor")?.id))
    } else if scopes::has(authed, "erp.write") {
        Ok(None)
    } else {
        Err(AppError(PdmError::Forbidden(
            "this token needs the erp.write scope".into(),
        )))
    }
}

async fn owned_item(state: &AppState, org: Uuid, item_id: Uuid) -> Result<pdm_core::Item, AppError> {
    pdm_db::get_item(&state.pool, item_id, org)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("item {item_id}"))))
}

fn external_ids_json(ids: &[pdm_core::ItemExternalId]) -> Value {
    json!({ "external_ids": ids })
}

/// GET /items/{item_id}/external-ids — the item's external IDs, ordered by system. Any member
/// who can open the item can read them.
pub async fn list_item_external_ids(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    let org = require_org(&authed);
    owned_item(&state, org, item_id).await?;
    let ids = pdm_db::list_item_external_ids(&state.pool, org, item_id).await?;
    Ok(Json(external_ids_json(&ids)))
}

/// Body for `PUT /items/{item_id}/external-ids/{system}`.
#[derive(Deserialize)]
pub struct SetItemExternalIdReq {
    pub external_id: String,
}

/// PUT /items/{item_id}/external-ids/{system} sets the item's ID for an outside system,
/// replacing the ID it had for that system. An editor user or an integration token with
/// `erp.write`. 409 when another item of the organization already has the same system and ID.
/// Audited as `item.external_id_set` when the value changes.
pub async fn set_item_external_id(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path((item_id, system)): Path<(Uuid, String)>,
    Json(body): Json<SetItemExternalIdReq>,
) -> Result<Json<Value>, AppError> {
    let org = require_org(&authed);
    let writer = require_writer(&authed)?;
    let system = pdm_core::normalize_external_system(&system)?;
    let external_id = pdm_core::normalize_external_id(&body.external_id)?;
    owned_item(&state, org, item_id).await?;
    let previous =
        pdm_db::set_item_external_id(&state.pool, org, item_id, &system, &external_id, writer)
            .await?;
    if previous.as_deref() != Some(external_id.as_str()) {
        pdm_db::record_audit(
            &state.pool,
            org,
            writer,
            "",
            "item.external_id_set",
            "item",
            Some(item_id),
            Some(json!({
                "system": system,
                "external_id": external_id,
                "previous": previous,
            })),
        )
        .await?;
    }
    let ids = pdm_db::list_item_external_ids(&state.pool, org, item_id).await?;
    Ok(Json(external_ids_json(&ids)))
}

/// DELETE /items/{item_id}/external-ids/{system} removes the item's ID for an outside system.
/// An editor user or an integration token with `erp.write`. 404 when the item has no ID for that
/// system. Audited as `item.external_id_deleted`.
pub async fn remove_item_external_id(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path((item_id, system)): Path<(Uuid, String)>,
) -> Result<Json<Value>, AppError> {
    let org = require_org(&authed);
    let writer = require_writer(&authed)?;
    let system = pdm_core::normalize_external_system(&system)?;
    owned_item(&state, org, item_id).await?;
    let removed =
        pdm_db::remove_item_external_id(&state.pool, org, item_id, &system).await?;
    let Some(external_id) = removed else {
        return Err(AppError(PdmError::NotFound(
            format!("this item has no {system} ID"),
        )));
    };
    pdm_db::record_audit(
        &state.pool,
        org,
        writer,
        "",
        "item.external_id_deleted",
        "item",
        Some(item_id),
        Some(json!({ "system": system, "external_id": external_id })),
    )
    .await?;
    let ids = pdm_db::list_item_external_ids(&state.pool, org, item_id).await?;
    Ok(Json(external_ids_json(&ids)))
}

fn sync_json(rows: &[pdm_core::ReleaseSyncStatus]) -> Value {
    json!({ "sync": rows })
}

/// GET /releases/{revision_id}/sync — the sync statuses recorded for the release, ordered by
/// system. Empty when none was recorded. Reachable with the `releases.read` scope and by members
/// who can open the release. 404 for another organization's release.
pub async fn list_release_sync(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(revision_id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    let org = require_org(&authed);
    if pdm_db::get_release_feed(&state.pool, org, revision_id)
        .await?
        .is_none()
    {
        return Err(AppError(PdmError::NotFound(format!(
            "release {revision_id}"
        ))));
    }
    let rows = pdm_db::list_release_sync_statuses(&state.pool, org, revision_id).await?;
    Ok(Json(sync_json(&rows)))
}

/// Body for `PUT /releases/{revision_id}/sync/{system}`.
#[derive(Deserialize)]
pub struct SetReleaseSyncReq {
    pub status: String,
    /// The ERP's own reference for the release. Required with `status: synced`.
    pub erp_reference: Option<String>,
    /// Why the sync failed. Required with `status: failed`.
    pub reason: Option<String>,
}

/// PUT /releases/{revision_id}/sync/{system} records the sync status of the release in a system.
/// An editor user or an integration token with `erp.write`. `synced` needs `erp_reference`,
/// `failed` needs `reason`; `pending` carries neither. Audited as `release.sync_status_set`.
/// 404 for another organization's release.
pub async fn set_release_sync(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path((revision_id, system)): Path<(Uuid, String)>,
    Json(body): Json<SetReleaseSyncReq>,
) -> Result<Json<Value>, AppError> {
    let org = require_org(&authed);
    let writer = require_writer(&authed)?;
    let system = pdm_core::normalize_external_system(&system)?;
    let status = body.status.trim();
    if status != "pending" && status != "synced" && status != "failed" {
        return Err(AppError(PdmError::BadRequest(
            "status must be pending, synced or failed".into(),
        )));
    }
    let reference = body
        .erp_reference
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let reason = body.reason.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if status == "synced" && reference.is_none() {
        return Err(AppError(PdmError::BadRequest(
            "a synced status needs the ERP reference".into(),
        )));
    }
    if status == "failed" && reason.is_none() {
        return Err(AppError(PdmError::BadRequest(
            "a failed status needs the reason".into(),
        )));
    }
    pdm_db::set_release_sync_status(
        &state.pool,
        org,
        revision_id,
        &system,
        status,
        reference,
        reason,
        writer,
    )
    .await?;
    let rows = pdm_db::list_release_sync_statuses(&state.pool, org, revision_id).await?;
    Ok(Json(sync_json(&rows)))
}
