//! Org settings of the required properties of a production release, and the check of one version.
//!
//! `release_required_properties`: for each design kind (part, assembly, drawing), a mode and a list
//! of property keys. A production release checks that each key has a value. `warn` releases and
//! lists the missing keys. `strict` refuses the release with 409 `properties_missing`. A check-in
//! never asks for a value. The default is off for every kind.
//!
//! Any member can read the settings and the check. Only admins change the settings.

use axum::Json;
use axum::extract::{Extension, Path, State};
use pdm_core::{DesignKind, KindRule, PdmError, RequiredPropertiesCheck};
use serde_json::Value;
use uuid::Uuid;

use crate::auth::Authed;
use crate::error::AppError;
use crate::routes::{require_admin, require_org};
use crate::state::AppState;

/// The settings answer: the three rules and the keys that the organization's items use.
async fn answer(state: &AppState, org: Uuid) -> Result<Json<Value>, AppError> {
    let rules = pdm_db::required_properties(&state.pool, org).await?;
    let used_keys = pdm_db::used_property_keys(&state.pool, org).await?;
    Ok(Json(serde_json::json!({
        "part": rules.part,
        "assembly": rules.assembly,
        "drawing": rules.drawing,
        "used_keys": used_keys,
    })))
}

/// GET /settings/release-properties: the rule of each kind (default off, no keys) and the keys
/// that the organization's items use.
pub async fn get_release_properties(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<Value>, AppError> {
    let org = require_org(&authed);
    answer(&state, org).await
}

/// PUT /settings/release-properties (admin): set the rule of each kind that the body names. An
/// absent kind keeps its rule. The body is an object with `part`, `assembly` or `drawing`, each
/// `{ "mode": "off" | "warn" | "strict", "keys": [...] }`. Nothing is stored when one kind is
/// refused. Answers as GET does. 422 for a body with no kind, a kind or a mode that is not known,
/// or a list that is refused (see `pdm_core::release_properties::clean_rule`).
pub async fn put_release_properties(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    require_admin(&authed)?;
    let org = require_org(&authed);
    let fields = body.as_object().ok_or_else(|| {
        AppError(PdmError::Validation(
            "send an object with part, assembly or drawing".into(),
        ))
    })?;
    let mut changes = std::collections::BTreeMap::new();
    for (word, value) in fields {
        let kind = DesignKind::parse(word).ok_or_else(|| {
            AppError(PdmError::Validation(format!(
                "{word} is not a kind. Use part, assembly or drawing."
            )))
        })?;
        let rule: KindRule = serde_json::from_value(value.clone()).map_err(|e| {
            AppError(PdmError::Validation(format!(
                "the {} rule is not valid: {e}. Send a mode (off, warn or strict) and a list of keys.",
                kind.as_str()
            )))
        })?;
        changes.insert(kind, pdm_core::release_properties::clean_rule(kind, &rule)?);
    }
    if changes.is_empty() {
        return Err(AppError(PdmError::Validation(
            "send part, assembly, drawing or a mix of them".into(),
        )));
    }
    pdm_db::set_required_properties(&state.pool, org, &changes).await?;
    answer(&state, org).await
}

/// The JSON of a check. It is the answer of the version route, and the `required_properties` of a
/// release answer.
pub fn check_json(version_id: Uuid, check: &RequiredPropertiesCheck) -> Value {
    serde_json::json!({
        "version_id": version_id,
        "kind": check.kind,
        "kind_assumed": check.kind_assumed,
        "mode": check.mode,
        "required": check.required,
        "missing": check.missing,
        "from_design": check.from_design,
    })
}

/// The check of one version for a release answer. Null when the version is not the
/// organization's, or is gone. `snapshot` is the stored snapshot of a release. None reads the
/// item's values now.
pub async fn check_for_answer(
    state: &AppState,
    org: Uuid,
    version_id: Uuid,
    snapshot: Option<&Value>,
) -> Result<Value, AppError> {
    let mut conn = state.pool.acquire().await.map_err(|e| AppError(PdmError::Db(e)))?;
    let check = pdm_db::check_release_properties(&mut conn, org, version_id, snapshot).await?;
    Ok(check.map_or(Value::Null, |c| check_json(version_id, &c)))
}

/// GET /versions/{version_id}/release-properties: the check of the version against the rules,
/// with the item's values now. 404 for an unknown version and for another organization's.
pub async fn get_version_release_properties(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(version_id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    let org = require_org(&authed);
    let mut conn = state.pool.acquire().await.map_err(|e| AppError(PdmError::Db(e)))?;
    let check = pdm_db::check_release_properties(&mut conn, org, version_id, None)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("version {version_id}"))))?;
    Ok(Json(check_json(version_id, &check)))
}
