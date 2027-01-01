use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use uuid::Uuid;

use pdm_core::{PdmError, User};
use tokio::process::Command;

use crate::auth::{Authed, require_user};
use crate::design_link;
use crate::erp_writeback;
use crate::error::AppError;
use crate::handoff;
use crate::oidc_routes;
use crate::release_messages;
use crate::releases;
use crate::state::AppState;

// ── Request body types ──────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct CreateProjectReq {
    pub name: String,
    pub description: Option<String>,
    /// The project's external IDs, by system name. A retry with an ID that already names a
    /// project returns that project.
    #[serde(default)]
    pub external_ids: Option<std::collections::BTreeMap<String, String>>,
}

#[derive(Deserialize)]
pub struct UpdateProjectReq {
    pub name: String,
    pub description: Option<String>,
    pub image_data: Option<String>,
}

/// Body for `PUT /projects/{id}/main-assembly`. `item_id` of `null` clears the
/// project's main assembly.
#[derive(Deserialize)]
pub struct SetMainAssemblyReq {
    pub item_id: Option<Uuid>,
}

#[derive(Deserialize)]
pub struct CreateItemReq {
    pub part_number: Option<String>,
    pub description: Option<String>,
    pub classification: Option<String>,
    pub folder_id: Option<Uuid>,
}

#[derive(Deserialize)]
pub struct CreateFolderReq {
    pub name: String,
    pub parent_id: Option<Uuid>,
}

#[derive(Deserialize)]
pub struct PartNumberPrefixReq {
    pub category: String,
    pub prefix: String,
}

#[derive(Deserialize)]
pub struct CheckoutReq {
    /// The workstation that takes the lease. A missing one is the empty string.
    pub workstation: Option<String>,
    /// An optional session id. Two sessions of one user on one workstation are two holders.
    pub session: Option<String>,
}

/// DELETE /items/{item_id}/checkout?workstation=..&session=..&force=true&reason=..
#[derive(Deserialize)]
pub struct UndoCheckoutQuery {
    pub workstation: Option<String>,
    pub session: Option<String>,
    /// Release a lease held on another workstation or session: the same user's lease from any
    /// workstation, or anyone's lease for an admin.
    #[serde(default)]
    pub force: Option<bool>,
    /// Why the lease is being released. Required when an admin releases another user's lease, so
    /// the audit log records the reason.
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Deserialize)]
pub struct CheckinReq {
    pub sha256: String,
    pub commit_message: Option<String>,
    pub base_version: Option<i32>,
    pub filename: Option<String>,
    pub mime_type: Option<String>,
    /// Check in as a new *major* version (V2 - R1 instead of V1 - R2+).
    /// Default `false`: the save is a new revision of the current version.
    #[serde(default)]
    pub new_version: Option<bool>,
    /// The workstation that holds the lease. A request that names one must come from the holder.
    /// A request with none checks the user only, as older clients expect.
    #[serde(default)]
    pub workstation: Option<String>,
    /// The session id of the holder (see `CheckoutReq`).
    #[serde(default)]
    pub session: Option<String>,
    /// Keep the lease after the check-in, renewed, with the new version as its base.
    #[serde(default)]
    pub keep_lease: Option<bool>,
    /// The versions this version uses. Each one must be an existing version of the organization.
    #[serde(default)]
    pub references: Option<Vec<ReferenceReq>>,
    /// The files this version uses that the PDM does not hold. Their names are not checked against
    /// the PDM.
    #[serde(default)]
    pub unresolved_references: Option<Vec<UnresolvedReferenceReq>>,
    /// The design of this version has bodies of its own, besides the versions it links. Unset
    /// when the client does not say.
    #[serde(default)]
    pub own_bodies: Option<bool>,
}

/// One file that a check-in uses but the PDM does not hold (`unresolved_references`).
#[derive(Deserialize)]
pub struct UnresolvedReferenceReq {
    /// The reference as the file holds it, 1 to 1024 characters.
    pub name: String,
    /// How many times the file is used. Default 1, at most 1000000.
    pub occurrences: Option<i32>,
    /// `model` (the default), `assembly` or `drawing`.
    pub kind: Option<String>,
    /// The uses of each BOM type other than `normal`, as a map of type word to count. A use that
    /// the map does not name is `normal`.
    #[serde(default)]
    pub bom_types: Option<std::collections::BTreeMap<String, i32>>,
}

/// One version that a check-in uses (`references`).
#[derive(Deserialize)]
pub struct ReferenceReq {
    pub version_id: Uuid,
    /// How many times the version is used. Default 1, at most 1000000.
    pub occurrences: Option<i32>,
    /// `model` (the default), `assembly` or `drawing`.
    pub kind: Option<String>,
    /// The uses of each BOM type other than `normal`, as a map of type word to count. A use that
    /// the map does not name is `normal`.
    #[serde(default)]
    pub bom_types: Option<std::collections::BTreeMap<String, i32>>,
}

/// The `offset` and `limit` of a reference list. `offset` defaults to 0, and `limit` to 100 and
/// is at most 1000.
#[derive(Deserialize)]
pub struct ReferencePageQuery {
    pub offset: Option<i64>,
    pub limit: Option<i64>,
}

#[derive(Deserialize)]
pub struct PreviewStyleReq {
    pub preview_style: String,
}

pub async fn get_preview_style(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    Ok(Json(
        serde_json::json!({"preview_style":pdm_db::get_preview_style(&state.pool, authed.org_id).await?}),
    ))
}

pub async fn put_preview_style(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<PreviewStyleReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "admin")?;
    Ok(Json(
        serde_json::json!({"preview_style":pdm_db::set_preview_style(&state.pool, authed.org_id, &body.preview_style).await?}),
    ))
}

/// Query params on the listing routes: opt in to archived rows with
/// `?include_archived=true`.
#[derive(Deserialize)]
pub struct ListQuery {
    pub include_archived: Option<bool>,
}

fn include_archived_flag(v: Option<bool>) -> bool {
    v.unwrap_or(false)
}

/// The last line of `out` that is not empty once trimmed (and trimmed).
fn last_nonempty_line(out: &str) -> Option<&str> {
    out.lines().map(str::trim).rfind(|l| !l.is_empty())
}

#[derive(Deserialize)]
pub struct SetPropertyReq {
    pub value: serde_json::Value,
    pub value_type: Option<String>,
}

#[derive(Deserialize)]
pub struct ReleaseReq {
    /// The version the caller means to release. It must still be the newest
    /// (409 otherwise). Default: the newest version.
    pub version_id: Option<Uuid>,
    pub label: Option<String>,
    pub note: Option<String>,
    /// Explicit assignees for the approval request when release is gated on
    /// approval: active users of the org only. Empty/default routes to the
    /// org's active editors/admins.
    pub assignee_ids: Option<Vec<Uuid>>,
    /// "production" (the default) or "preliminary". A preliminary release gets a label P1, P2 and so on,
    /// and does not mark the item released.
    pub kind: Option<String>,
}

/// The release kind that a request names. No kind, or an empty one, is a production release, so
/// clients that send no kind keep today's behavior. 400 for any other text.
fn release_kind(text: Option<&str>) -> Result<pdm_core::revision::ReleaseKind, AppError> {
    let Some(text) = text.map(str::trim).filter(|t| !t.is_empty()) else {
        return Ok(pdm_core::revision::ReleaseKind::Production);
    };
    pdm_core::revision::ReleaseKind::parse(text).ok_or_else(|| {
        AppError(PdmError::BadRequest(
            "kind must be 'production' or 'preliminary'".into(),
        ))
    })
}

/// Pagination + server-side filters shared by `GET /items`, `GET
/// /projects/{id}/items` and `GET /search`.
#[derive(Deserialize)]
pub struct ListParams {
    pub page: Option<u32>,
    pub limit: Option<u32>,
    pub include_archived: Option<bool>,
    pub classification: Option<String>,
    pub state: Option<String>,
    pub kind: Option<String>,
    pub owner: Option<Uuid>,
    pub folder: Option<Uuid>,
    pub q: Option<String>,
    /// `true` = only items with a sheet-metal spec; `false` = only items
    /// without one; omitted = no sheet-metal filtering.
    pub sheet_metal: Option<bool>,
    pub sort: Option<String>,
    pub dir: Option<String>,
}

#[derive(Deserialize)]
pub struct FlatPatternExportQuery {
    pub items: String,
}

#[derive(Deserialize)]
pub struct SearchQuery {
    /// Full text over part number, description and the full-text index. Empty (or omitted)
    /// runs the filters alone.
    #[serde(default)]
    pub q: String,
    pub project: Option<Uuid>,
    pub include_archived: Option<bool>,
    pub classification: Option<String>,
    pub state: Option<String>,
    pub kind: Option<String>,
    pub owner: Option<Uuid>,
    pub folder: Option<Uuid>,
    pub sheet_metal: Option<bool>,
    pub sort: Option<String>,
    pub dir: Option<String>,
    /// Only items with a property of this key; with `property_value`, the value must match
    /// it (a JSON literal when it parses, else text).
    pub property_key: Option<String>,
    pub property_value: Option<String>,
    /// ISO 8601 date or date-time bounds on the item's creation, inclusive.
    pub created_from: Option<String>,
    pub created_to: Option<String>,
    /// The same bounds on the head version's commit time (a summary's `modified_at`).
    pub modified_from: Option<String>,
    pub modified_to: Option<String>,
    /// The author of the head version (a summary's `modified_by`).
    pub modified_by: Option<Uuid>,
    /// Only items that a version of the named item references (its parts).
    pub used_in: Option<Uuid>,
    /// Only items that reference a version of the named item (its assemblies).
    pub uses: Option<Uuid>,
    pub page: Option<u32>,
    pub limit: Option<u32>,
}

/// A search date bound: an RFC 3339 date-time, or a plain date (midnight UTC).
/// A search date bound. A date-time is taken as it is; a plain date is the start of that day
/// (UTC) for a lower bound and its last microsecond for an upper bound (`end_of_day`), so
/// "created_to=2026-01-31" keeps the items of the 31st: the bounds are inclusive.
fn parse_search_time(
    what: &str,
    raw: &str,
    end_of_day: bool,
) -> Result<chrono::DateTime<chrono::Utc>, AppError> {
    let bad = || {
        AppError(PdmError::Validation(format!(
            "{what} must be an ISO 8601 date or date-time (2026-01-31 or 2026-01-31T12:00:00Z)"
        )))
    };
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Ok(d.with_timezone(&chrono::Utc));
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        let t = if end_of_day { d.and_hms_micro_opt(23, 59, 59, 999_999) } else { d.and_hms_opt(0, 0, 0) };
        if let Some(t) = t {
            return Ok(chrono::DateTime::from_naive_utc_and_offset(t, chrono::Utc));
        }
    }
    Err(bad())
}

#[derive(Deserialize)]
pub struct ApprovalListQuery {
    pub status: Option<String>,
    pub mine: Option<bool>,
    pub page: Option<u32>,
    pub limit: Option<u32>,
}

#[derive(Deserialize)]
pub struct LifecycleTransitionReq {
    pub state: String,
}

#[derive(Deserialize)]
pub struct ApprovalDecideReq {
    pub decision: String,
    pub note: Option<String>,
}

#[derive(Deserialize)]
pub struct ApprovalCreateReq {
    pub item_id: Uuid,
    pub assignee_ids: Option<Vec<Uuid>>,
    pub note: Option<String>,
}

/// Item metadata update. `None` field = leave unchanged; `Some(null)` = clear.
#[derive(Deserialize)]
pub struct UpdateItemReq {
    pub description: Option<String>,
    /// The new part number (a rename). Omitted: unchanged. Trimmed; blank refused.
    pub part_number: Option<String>,
    pub folder_id: Option<Option<Uuid>>,
    pub owner_id: Option<Option<Uuid>>,
}

#[derive(Deserialize)]
pub struct CommentReq {
    pub body: String,
}

#[derive(Deserialize)]
pub struct SetPasswordReq {
    pub password: String,
}

#[derive(Deserialize)]
pub struct ChangePasswordReq {
    pub current: String,
    pub new: String,
}

// ── Helpers ─────────────────────────────────────────────────────────────

pub(crate) fn require_org(authed: &Authed) -> Uuid {
    authed.org_id
}

/// 404 unless the project is the caller's organization's and, when one is given, the folder is in
/// that project. The foreign keys alone accept any organization's ids.
async fn require_project_and_folder(
    state: &AppState,
    org: Uuid,
    project_id: Uuid,
    folder_id: Option<Uuid>,
) -> Result<(), AppError> {
    if pdm_db::get_project(&state.pool, project_id, org)
        .await?
        .is_none()
    {
        return Err(AppError(PdmError::NotFound(format!(
            "project {project_id}"
        ))));
    }
    if let Some(folder_id) = folder_id
        && !pdm_db::folder_in_project(&state.pool, folder_id, org, project_id).await?
    {
        return Err(AppError(PdmError::NotFound(format!(
            "folder {folder_id} in project {project_id}"
        ))));
    }
    Ok(())
}

/// 404 unless the item is the caller's organization's.
async fn require_item_in_org(state: &AppState, org: Uuid, item_id: Uuid) -> Result<(), AppError> {
    if pdm_db::get_item(&state.pool, item_id, org).await?.is_none() {
        return Err(AppError(PdmError::NotFound(format!("item {item_id}"))));
    }
    Ok(())
}

/// The external IDs of a request, normalized, in system order. A system named twice (once the
/// names are lowercased, so "CRM" and "crm" count as one) is refused, and so is a map of more
/// IDs than a project can hold.
fn normalize_external_ids(
    map: &std::collections::BTreeMap<String, String>,
) -> Result<Vec<(String, String)>, AppError> {
    if map.len() > pdm_core::MAX_EXTERNAL_IDS_PER_PROJECT {
        return Err(AppError(PdmError::Validation(
            "a project can have at most 20 external IDs".to_string(),
        )));
    }
    let mut ids: Vec<(String, String)> = Vec::with_capacity(map.len());
    for (system, external_id) in map {
        let system = pdm_core::normalize_external_system(system)?;
        let external_id = pdm_core::normalize_external_id(external_id)?;
        if ids.iter().any(|(s, _)| *s == system) {
            return Err(AppError(PdmError::Validation(format!(
                "the system {system} is named twice"
            ))));
        }
        ids.push((system, external_id));
    }
    Ok(ids)
}

/// A project as the API sends it: the stored fields plus `external_ids`, the project's IDs by
/// system name (an empty object when it has none). `ids` may hold other projects' IDs too.
fn project_json(
    project: &pdm_core::Project,
    ids: &[pdm_core::ProjectExternalId],
) -> serde_json::Value {
    let mut value = serde_json::to_value(project).unwrap_or(serde_json::Value::Null);
    let external_ids: serde_json::Map<String, serde_json::Value> = ids
        .iter()
        .filter(|id| id.project_id == project.id)
        .map(|id| {
            (
                id.system.clone(),
                serde_json::Value::String(id.external_id.clone()),
            )
        })
        .collect();
    if let serde_json::Value::Object(fields) = &mut value {
        fields.insert(
            "external_ids".to_string(),
            serde_json::Value::Object(external_ids),
        );
    }
    value
}

// ── Handlers ────────────────────────────────────────────────────────────

/// GET /healthz
pub async fn healthz() -> &'static str {
    "ok"
}

/// GET /readyz — checks DB connectivity.
pub async fn readyz(State(state): State<AppState>) -> Result<Json<serde_json::Value>, AppError> {
    let db_ok = sqlx::query("SELECT 1").execute(&state.pool).await.is_ok();
    Ok(serde_json::json!({ "ready": db_ok, "db": db_ok }).into())
}

/// What build is running: name, package version, the test-build tag
/// (`PDM_BUILD_TAG`, e.g. "V.01-01" — null when unset), git commit ("unknown"
/// outside a checkout) and the build date. Served by `GET /version` and logged
/// at startup.
pub fn version_info() -> serde_json::Value {
    serde_json::json!({
        "name": "solidcraft-pdm",
        "version": env!("CARGO_PKG_VERSION"),
        "build": std::env::var("PDM_BUILD_TAG").ok().filter(|s| !s.is_empty()),
        "commit": option_env!("PDM_API_COMMIT"),
        "built_at": option_env!("PDM_API_BUILD_DATE")
    })
}

/// GET /version — what build of the PDM server is running (public, no auth).
/// `latest` (null until the boot-time release check has run) and
/// `update_available` are additive: old clients that deserialize the
/// original five fields keep working.
pub async fn version(State(state): State<AppState>) -> Json<serde_json::Value> {
    let mut info = version_info();
    let update = state.update.read().await;
    info["latest"] = serde_json::json!(update.latest);
    info["update_available"] = serde_json::json!(update.update_available);
    Json(info)
}

/// The API version that `GET /capabilities` reports. Raise it only for a change that breaks
/// existing clients. A new feature does not raise it. It adds a name to `features` instead.
pub const API_VERSION: u32 = 1;

/// The optional features this server has now, sorted and without duplicates. `company_sign_in`
/// is listed only when company sign-in (OIDC) is configured.
pub fn capability_features(company_sign_in: bool) -> Vec<&'static str> {
    let mut features = vec![
        "agent_jobs",
        "bom_types",
        "device_sign_in",
        "events_stream",
        "item_impact",
        "item_paths",
        "item_relink",
        "laser_nests",
        "lease_holders",
        "nc_programs",
        "part_documents",
        "preliminary_release",
        "preview_model",
        "property_delete",
        "references_reported",
        "release_bom",
        "release_bom_check",
        "release_bom_compare",
        "release_bom_flat",
        "release_drawing_pdf",
        "release_messages",
        "release_required_properties",
        "restore_as_of_date",
        "unresolved_references",
        "version_compare",
        "version_references",
        "version_retention",
        "where_used_releases",
    ];
    if company_sign_in {
        features.push("company_sign_in");
    }
    features.sort_unstable();
    features
}

/// GET /capabilities: the API version and the optional features of this server (public, no
/// auth). A client reads `features` to find out which features are there now, and keeps its old
/// behavior for a feature that is missing. `tools` lists each bundled tool's state (the Install
/// switch and whether its files are on this host), so the desktop agent and integrations can
/// hide what the server does not offer.
pub async fn capabilities(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "api": API_VERSION,
        "version": env!("CARGO_PKG_VERSION"),
        "features": capability_features(state.oidc.is_some()),
        "tools": tool_states(&state).await,
    }))
}

/// Each bundled tool's state: whether it is turned on in Settings › System
/// (a host admin's Install switch; an unreadable setting reads as on) and
/// whether its files are on this host.
async fn tool_states(state: &AppState) -> serde_json::Value {
    let mut tools = serde_json::Map::new();
    for tool in pdm_db::ToolKey::ALL {
        let enabled = pdm_db::host_tool_setting(&state.pool, tool)
            .await
            .map(|s| s.enabled)
            .unwrap_or(true);
        let installed = match tool {
            pdm_db::ToolKey::CadCli => std::path::Path::new(
                &std::env::var("PDM_SOLVECRAFT_CLI")
                    .unwrap_or_else(|_| pdm_update::CAD_CLI_DEFAULT_PATH.to_string()),
            )
            .exists(),
            pdm_db::ToolKey::Dutchman => {
                std::path::Path::new(&pdm_update::dutchman_cli_path()).exists()
            }
            pdm_db::ToolKey::SolidcraftWeb => solidcraft_web_dir().is_some(),
            pdm_db::ToolKey::Pdfcraft | pdm_db::ToolKey::Cadcraft => artcraft_editor_dirs()
                .iter()
                .any(|(app, dir)| app == tool.api_name() && dir.is_dir()),
        };
        tools.insert(
            tool.api_name().into(),
            serde_json::json!({ "enabled": enabled, "installed": installed }),
        );
    }
    serde_json::Value::Object(tools)
}

/// GET /system-info — what the web UI "System" panel shows. Every signed-in user gets the
/// PDM build, whether the SolidCraft CAD CLI is there and its version, the GPU policy and their
/// own organization's counts. Host admins also get what describes the whole server: the
/// infrastructure (PostgreSQL, object storage), uptime, server-wide organization and user
/// counts, the CLI path and errors, and the GPU survey (which runs the CLI on the host).
/// `host_details` says which of the two the caller got.
pub async fn system_info(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let host = caller_is_host_admin(&authed);

    // Bundled SolidCraft CAD CLI — the engine the PDM worker drives for analysis,
    // previews and CAD restatement. Report its path and `--version`.
    let cli_path = std::env::var("PDM_SOLVECRAFT_CLI")
        .unwrap_or_else(|_| "/usr/local/bin/solvecraft-cli".into());
    let mut cli = serde_json::json!({ "path": cli_path, "present": false, "version": null });
    if std::path::Path::new(&cli_path).exists() {
        cli["present"] = serde_json::json!(true);
        match Command::new(&cli_path).arg("--version").output().await {
            Ok(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                // `solvecraft-cli --version` prints a deprecation note then "solidcraft-cli X.Y.Z";
                // take the last non-empty stdout line, falling back to stderr.
                let has_digit = |s: &str| s.bytes().any(|b| b.is_ascii_digit());
                let mut version: Option<String> = last_nonempty_line(&stdout).map(str::to_string);
                if version.as_deref().is_none_or(|v| !has_digit(v)) {
                    version = last_nonempty_line(&stderr).map(str::to_string);
                }
                cli["version"] = serde_json::json!(version);
            }
            Err(e) => cli["error"] = serde_json::json!(format!("failed to run CLI --version: {e}")),
        }
    }

    let projects =
        sqlx::query_scalar::<_, i64>("SELECT count(*)::bigint FROM projects WHERE org_id = $1")
            .bind(org)
            .fetch_one(&state.pool)
            .await
            .unwrap_or(0);
    let items = sqlx::query_scalar::<_, i64>(
        "SELECT count(*)::bigint FROM items
          WHERE org_id = $1 AND archived_at IS NULL AND document_of IS NULL",
    )
    .bind(org)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(0);
    let files =
        sqlx::query_scalar::<_, i64>("SELECT count(*)::bigint FROM files WHERE org_id = $1")
            .bind(org)
            .fetch_one(&state.pool)
            .await
            .unwrap_or(0);
    let revisions = sqlx::query_scalar::<_, i64>(
        "SELECT count(*)::bigint FROM file_revisions WHERE org_id = $1",
    )
    .bind(org)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(0);

    // The release-check result, so the System panel's Update row can link out.
    let pdm = {
        let update = state.update.read().await;
        let mut pdm = version_info();
        pdm["latest"] = serde_json::json!(update.latest);
        pdm["update_available"] = serde_json::json!(update.update_available);
        if host {
            pdm["releases_url"] =
                serde_json::json!(pdm_update::releases_page_url_for(&update.effective_repo()));
            pdm["repo_override"] = serde_json::json!(update.repo_override);
            pdm["default_repo"] = serde_json::json!(pdm_update::repo());
        }
        pdm
    };

    let gpu_policy = pdm_db::get_gpu_policy(&state.pool, org)
        .await
        .unwrap_or_else(|_| "auto".into());

    if !host {
        let version = cli["version"].as_str().and_then(plain_version);
        return Ok(serde_json::json!({
            "host_details": false,
            "pdm": pdm,
            "solidcraft_cli": { "present": cli["present"], "version": version },
            "gpu": { "policy": gpu_policy },
            "counts": {
                "projects": projects, "items": items, "files": files, "revisions": revisions
            }
        })
        .into());
    }

    // PostgreSQL version (e.g. "PostgreSQL 16.3 (Debian …)" → "PostgreSQL 16.3").
    let pg_raw = sqlx::query_scalar::<_, String>("SELECT version()")
        .fetch_one(&state.pool)
        .await
        .ok();
    let pg_version = pg_raw
        .as_deref()
        .map(|v| v.split_whitespace().take(2).collect::<Vec<_>>().join(" "));

    // Object storage backend (MinIO/S3 or local dir) from env.
    let storage_local = std::env::var("PDM_STORAGE_LOCAL").ok();
    let storage_kind = if storage_local.is_some() {
        "local"
    } else {
        "minio/s3"
    };
    let storage_endpoint = std::env::var("PDM_S3_ENDPOINT").ok();
    let storage_bucket = std::env::var("PDM_S3_BUCKET").ok();
    // The latest validation of the admin-provided vault folder (see `host_vault_check`).
    let vault_check = state.vault_check.read().await.clone();

    // Server-wide counts.
    let orgs = sqlx::query_scalar::<_, i64>("SELECT count(*)::bigint FROM organizations")
        .fetch_one(&state.pool)
        .await
        .unwrap_or(0);
    let users = sqlx::query_scalar::<_, i64>("SELECT count(*)::bigint FROM users")
        .fetch_one(&state.pool)
        .await
        .unwrap_or(0);

    let mut gpu = serde_json::json!({ "policy": gpu_policy, "survey": serde_json::Value::Null });
    if std::path::Path::new(&cli_path).exists() {
        match Command::new(&cli_path)
            .arg("gpu")
            .arg("--policy")
            .arg(&gpu_policy)
            .output()
            .await
        {
            Ok(out) if out.status.success() => {
                if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                    gpu["survey"] = v;
                } else {
                    gpu["error"] = serde_json::json!(String::from_utf8_lossy(&out.stderr));
                }
            }
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr);
                gpu["error"] = serde_json::json!(
                    last_nonempty_line(&err)
                        .unwrap_or("CLI gpu failed")
                        .to_string()
                );
            }
            Err(e) => gpu["error"] = serde_json::json!(format!("failed to run CLI gpu: {e}")),
        }
    }

    // The worker registry (issue #135): which worker processes claim jobs —
    // including ones on another server or container — what kinds each claims
    // and how many jobs it holds. A worker beats every 20 s, so a beat older
    // than a minute means it is not running (the same minute after which the
    // workers put its jobs back in the queue).
    let workers = match pdm_db::list_workers(&state.pool).await {
        Ok(list) => {
            let running =
                pdm_db::running_job_counts(&state.pool).await.unwrap_or_default();
            let now = chrono::Utc::now();
            list.iter()
                .map(|w| {
                    serde_json::json!({
                        "name": w.name,
                        "kinds": w.kinds,
                        "build": w.build,
                        "host": w.host,
                        "last_seen": w.last_seen.to_rfc3339(),
                        "online": (now - w.last_seen).num_seconds()
                            < pdm_db::STALE_WORKER_AFTER_SECS.into(),
                        "running": running.get(&w.name).copied().unwrap_or(0),
                    })
                })
                .collect::<Vec<_>>()
        }
        Err(e) => {
            tracing::warn!(error = %e, "worker registry not read");
            vec![]
        }
    };

    Ok(serde_json::json!({
        "host_details": true,
        "pdm": pdm,
        "solidcraft_cli": cli,
        "gpu": gpu,
        "postgres": { "version": pg_version, "ok": pg_raw.is_some() },
        "storage": {
            "kind": storage_kind,
            "endpoint": storage_endpoint,
            "bucket": storage_bucket,
            "local_path": storage_local,
            "vault_check": vault_check
        },
        "workers": workers,
        "uptime_seconds": state.started_at.elapsed().as_secs(),
        "counts": {
            "organizations": orgs, "users": users,
            "projects": projects, "items": items, "files": files, "revisions": revisions
        }
    })
    .into())
}

/// How long a vault-folder re-check may run before the request gives up on it. The probes
/// are blocking fs I/O; a hung NFS or SMB mount must not hold the request (or a runtime
/// thread) forever. The abandoned blocking task is not cancelable: it finishes on its own
/// and removes its probe files, and a later re-check simply runs the probes again.
const VAULT_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// POST /host/vault-check — re-run the validation of the admin-provided vault folder.
///
/// The folder is the one the server stores blobs in (`PDM_STORAGE_LOCAL`). The report replaces
/// the one from the start (System › Infrastructure shows it); a report without failures lifts
/// the write block a failed check put on the store, a report with failures puts it back. The
/// probes write and remove their own files, so the check is safe to run at any time.
///
/// Re-checks run one at a time (the second waits for the first), off the async runtime via
/// `spawn_blocking`, and the request gives up after [`VAULT_CHECK_TIMEOUT`]: a folder that
/// does not answer (a hung mount) answers `502` and leaves the stored report and any write
/// block untouched.
pub async fn host_vault_check(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_host_admin(&authed)?;
    let Some(dir) = std::env::var("PDM_STORAGE_LOCAL").ok() else {
        return Err(AppError(PdmError::BadRequest(
            "no local vault folder is configured (PDM_STORAGE_LOCAL); storage is S3/MinIO".into(),
        )));
    };
    // One check at a time: a second click waits for the first instead of interleaving its
    // probes and reports. The lock covers the timeout too, so a timed-out check does not
    // let a second one start beside it.
    let _serialized = state.vault_check_lock.lock().await;
    let dir_for_check = dir.clone();
    let checked = tokio::time::timeout(
        VAULT_CHECK_TIMEOUT,
        tokio::task::spawn_blocking(move || {
            pdm_storage::vault_check::validate_vault_dir(std::path::Path::new(&dir_for_check))
        }),
    )
    .await;
    let report = match checked {
        Err(_elapsed) => {
            tracing::error!(
                path = %dir,
                timeout_secs = VAULT_CHECK_TIMEOUT.as_secs(),
                "vault folder check timed out; the folder may be on an unresponsive mount"
            );
            return Err(AppError(PdmError::Storage(format!(
                "the vault folder check timed out after {} s — the folder may be on an unresponsive mount; fix the mount and re-check (a write block from an earlier check stays until a check completes)",
                VAULT_CHECK_TIMEOUT.as_secs()
            ))));
        }
        Ok(Err(e)) => {
            return Err(AppError(PdmError::Internal(format!(
                "the vault folder check could not be run: {e}"
            ))));
        }
        Ok(Ok(report)) => report,
    };
    if report.ok {
        state.store.allow_writes();
        tracing::info!(path = %dir, "vault folder re-check passed");
    } else {
        state.store.block_writes(report.summary());
        tracing::error!(
            path = %dir,
            summary = %report.summary(),
            "vault folder re-check failed; blob writes are blocked"
        );
    }
    *state.vault_check.write().await = Some(report.clone());
    let value =
        serde_json::to_value(&report).map_err(|e| AppError(PdmError::Internal(e.to_string())))?;
    Ok(Json(value))
}

/// GET /me
pub async fn me(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = authed.user.clone();
    // "staff" or "outside". Null for a token with no user.
    let kind = user.as_ref().map(|_| if authed.outside { "outside" } else { "staff" });
    let host_admin = user.as_ref().is_some_and(is_host_admin);
    // How the account signs in: "password" or "sso"; null for a token with no user.
    let sign_in = match user.as_ref() {
        Some(u) => Some(pdm_db::get_user_sign_in(&state.pool, u.id).await?.unwrap_or_else(|| "password".into())),
        None => None,
    };
    Ok(serde_json::json!({
        "org_id": authed.org_id,
        "user": user,
        "kind": kind,
        "sign_in": sign_in,
        "host_admin": host_admin,
        "scopes": authed.scopes,
        "password_min_length": state.auth.password.rules.min_chars,
        "hard_delete_role": state.hard_delete_role
    })
    .into())
}

// ── Client settings (per-user app preferences, e.g. SolidCraft's Prefs) ─

#[derive(Deserialize)]
pub struct PutClientSettingsReq {
    pub payload: serde_json::Value,
}

/// GET /me/settings — this account's client settings (`payload` null: never stored).
pub async fn client_settings_get(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_user(&authed)?.clone();
    let payload = pdm_db::get_client_settings(&state.pool, user.id).await?;
    Ok(serde_json::json!({ "payload": payload }).into())
}

/// PUT /me/settings — store this account's client settings (last write wins).
pub async fn client_settings_put(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<PutClientSettingsReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_user(&authed)?.clone();
    pdm_db::put_client_settings(&state.pool, user.id, &body.payload).await?;
    Ok(serde_json::json!({ "ok": true }).into())
}

/// POST /me/password — change the caller's own password; verifies the current
/// one first. Unlike the admin reset (`/users/{id}/password`), this requires
/// the user to know their existing password.
pub async fn change_own_password(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<ChangePasswordReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_user(&authed)?.clone();
    let org = require_org(&authed);
    // An account on the company sign-in has no password to change.
    if pdm_db::get_user_sign_in(&state.pool, user.id).await?.as_deref() == Some("sso") {
        return Err(sso_account_refusal());
    }
    // Wrong guesses at the current password use the account's slot, as a sign-in does (see `security`).
    let key = pdm_db::sign_in_key(&user.email, Some(org));
    crate::security::take_slot(&state, &key).await?;
    let stored = match &user.password_hash {
        Some(h) if !h.is_empty() => h,
        _ => return Err(AppError(PdmError::BadCredentials)),
    };
    // A current password over the limit is wrong, and is not hashed (as in a sign-in).
    if body.current.chars().nth(pdm_db::MAX_PASSWORD_CHARS).is_some() {
        return Err(AppError(PdmError::BadCredentials));
    }
    if !pdm_db::verify_password(&body.current, stored)? {
        return Err(AppError(PdmError::BadCredentials));
    }
    // The current password is right, so the count starts again now. A refused new password
    // below then leaves no count behind.
    pdm_db::clear_sign_in_failures_for_user(&state.pool, org, &user.email).await?;
    if body.new.chars().nth(pdm_db::MAX_PASSWORD_CHARS).is_some() {
        return Err(AppError(PdmError::BadRequest("a password has at most 1024 characters".into())));
    }
    if let Some(problem) = pdm_core::password_problem(&body.new, &state.auth.password.rules, &user.email) {
        return Err(AppError(PdmError::Validation(problem)));
    }
    let hash = pdm_db::hash_password(&body.new)?;
    if !pdm_db::set_user_password(&state.pool, user.id, &hash).await? {
        return Err(sso_account_refusal());
    }
    // A new password voids the links sent before it.
    pdm_db::void_password_links(&state.pool, user.id).await?;
    // The caller's own session stays. The account's other web sign-ins end, when the setting is on.
    let web_sessions_ended = if state.auth.password.ends_sessions {
        Some(pdm_db::delete_web_sessions(&state.pool, user.id, Some(authed.token_id)).await?)
    } else {
        None
    };
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "user.password_changed",
        "user",
        Some(user.id),
        web_sessions_ended.map(|n| serde_json::json!({ "web_sessions_ended": n })),
    )
    .await?;
    Ok(with_web_sessions_ended(serde_json::json!({ "ok": true }), web_sessions_ended).into())
}

// ── Settings: part-number prefixes ─────────────────────────────────────

/// Org-admin only. Returns a forbidden error when the caller isn't an admin.
pub(crate) fn require_admin(authed: &Authed) -> Result<&User, AppError> {
    let user = require_user(authed)?;
    if user.role != "admin" {
        return Err(AppError(PdmError::Forbidden("admin only".into())));
    }
    Ok(user)
}

/// A host admin: an active admin with `is_host_admin` (see `pdm_db::set_host_admin`).
fn is_host_admin(user: &User) -> bool {
    user.is_host_admin && user.active && user.role == "admin"
}

/// Whether the caller is a host admin (service accounts are not).
fn caller_is_host_admin(authed: &Authed) -> bool {
    authed.user.as_ref().is_some_and(is_host_admin)
}

/// Where a binary or build lives on the host is shown to host admins only.
fn host_path(authed: &Authed, path: String) -> Option<String> {
    caller_is_host_admin(authed).then_some(path)
}

/// A version line as everyone may see it ("solidcraft-cli 0.27.1"); anything else, such as a
/// loader error naming paths on the host, is left out.
fn plain_version(line: &str) -> Option<String> {
    let line = line.trim();
    let ok = (1..=64).contains(&line.len())
        && line.bytes().any(|b| b.is_ascii_digit())
        && line
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._+-()".contains(&b));
    ok.then(|| line.to_string())
}

/// Host-admin only: for what the whole server shares (the CAD CLI and web editor builds on
/// this host, the Dutchman release channel, the preview GPU policy), which org admins of one
/// organization must not change for every other one.
fn require_host_admin(authed: &Authed) -> Result<&User, AppError> {
    let user = require_user(authed)?;
    if !is_host_admin(user) {
        return Err(AppError(PdmError::Forbidden(
            "only a host admin can change this: it applies to the whole server, not just this \
             organization — ask a host admin"
                .into(),
        )));
    }
    Ok(user)
}

/// Only a host admin may act on a host admin's account (password, tokens, profile): an org
/// admin who could reset it could sign in as them and become a host admin.
fn require_may_manage(actor: &User, target: &User) -> Result<(), AppError> {
    if target.is_host_admin && !is_host_admin(actor) {
        return Err(AppError(PdmError::Forbidden(
            "only a host admin can change a host admin's account".into(),
        )));
    }
    Ok(())
}

/// GET /settings/part-number-prefixes — list the org's configured part-number prefixes.
pub async fn list_part_number_prefixes(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let prefixes = pdm_db::list_part_number_prefixes(&state.pool, org).await?;
    Ok(serde_json::json!({ "prefixes": prefixes }).into())
}

/// POST /settings/part-number-prefixes — create or update a prefix (admin).
pub async fn upsert_part_number_prefix(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<PartNumberPrefixReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_admin(&authed)?;
    let org = require_org(&authed);
    let category = body.category.trim();
    let prefix = body.prefix.trim();
    if category.is_empty() || prefix.is_empty() {
        return Err(AppError(PdmError::Validation(
            "category and prefix are required".into(),
        )));
    }
    let p = pdm_db::upsert_part_number_prefix(&state.pool, org, category, prefix).await?;
    Ok(serde_json::json!({ "prefix": p }).into())
}

#[derive(Deserialize)]
pub struct GpuPolicyReq {
    pub gpu_policy: String,
}

/// GET /settings/gpu-policy — how preview snapshots are rendered.
pub async fn get_gpu_policy(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let gpu_policy = pdm_db::get_gpu_policy(&state.pool, org).await?;
    Ok(serde_json::json!({ "gpu_policy": gpu_policy }).into())
}

#[derive(Deserialize)]
pub struct MailSettingsReq {
    pub mode: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub from: Option<String>,
    pub tls: Option<String>,
    pub login_url: Option<String>,
    pub jmap_session_url: Option<String>,
    pub jmap_token: Option<String>,
    pub jmap_auth: Option<String>,
    pub oauth_issuer: Option<String>,
    pub oauth_client_id: Option<String>,
    pub oauth_client_secret: Option<String>,
    pub oauth_scopes: Option<String>,
}

/// GET /settings/mail — org SMTP settings (password never returned).
pub async fn get_mail_settings(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_admin(&authed)?;
    let org = require_org(&authed);
    Ok(crate::mail_oauth_routes::settings_view(&state, org).await?.into())
}

/// PUT /settings/mail — save org mail settings (admin). An empty password or JMAP token keeps the
/// current one. The token is write-only: the answer reports only whether it is set.
pub async fn put_mail_settings(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<MailSettingsReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_admin(&authed)?;
    let org = require_org(&authed);
    let current =
        crate::mail::MailSettings::from_json(&pdm_db::get_mail_settings(&state.pool, org).await?);
    let was_signed_in = current.uses_oauth();
    let mode = body.mode.map(|m| m.trim().to_string()).unwrap_or(current.mode);
    if !crate::mail::MODES.contains(&mode.as_str()) {
        return Err(AppError(PdmError::BadRequest(
            "mode must be smtp, gmail_api, gmail_signed_in or jmap".into(),
        )));
    }
    let jmap_auth = body.jmap_auth.map(|a| a.trim().to_string()).unwrap_or(current.jmap_auth);
    if !matches!(jmap_auth.as_str(), "token" | "oidc") {
        return Err(AppError(PdmError::BadRequest(
            "jmap_auth must be token or oidc".into(),
        )));
    }
    let jmap_session_url = body
        .jmap_session_url
        .map(|u| u.trim().to_string())
        .unwrap_or(current.jmap_session_url);
    if mode == "jmap" || !jmap_session_url.is_empty() {
        crate::mail::check_https_url(
            &jmap_session_url,
            "the JMAP session address",
            crate::mail::MailEnv::from_env().allow_http,
        )
            .map_err(AppError)?;
    }
    let tls = body.tls.unwrap_or(current.tls);
    if !matches!(tls.as_str(), "starttls" | "tls" | "none") {
        return Err(AppError(PdmError::BadRequest(
            "tls must be starttls, tls or none".into(),
        )));
    }
    // A new secret needs a ready key (409 otherwise). A blank one keeps the stored value.
    let (password, password_sealed) = crate::mail::secret_for_save(
        &state.settings_key,
        crate::secrets::Purpose::MailPassword,
        org,
        body.password.as_deref(),
        &current.password,
        &current.password_sealed,
        state.settings_key_required,
    )?;
    let (jmap_token, jmap_token_sealed) = crate::mail::secret_for_save(
        &state.settings_key,
        crate::secrets::Purpose::MailJmapToken,
        org,
        body.jmap_token.as_deref(),
        &current.jmap_token,
        &current.jmap_token_sealed,
        state.settings_key_required,
    )?;
    let oauth_client_secret_sealed = crate::mail::oauth_client_secret_for_save(
        &state.settings_key,
        org,
        body.oauth_client_secret.as_deref(),
        &current.oauth_client_secret_sealed,
    )?;
    let saved = crate::mail::MailSettings {
        mode,
        host: body.host.unwrap_or(current.host),
        port: body.port.unwrap_or(current.port),
        username: body.username.unwrap_or(current.username),
        password,
        password_sealed,
        from: body.from.unwrap_or(current.from),
        tls,
        login_url: body.login_url.unwrap_or(current.login_url),
        jmap_session_url,
        jmap_token,
        jmap_token_sealed,
        jmap_auth,
        oauth_issuer: body.oauth_issuer.map(|i| i.trim().to_string()).unwrap_or(current.oauth_issuer),
        oauth_client_id: body.oauth_client_id.map(|c| c.trim().to_string()).unwrap_or(current.oauth_client_id),
        oauth_client_secret_sealed,
        oauth_scopes: body.oauth_scopes.map(|s| s.trim().to_string()).unwrap_or(current.oauth_scopes),
        oauth_access_token: String::new(),
    };
    pdm_db::set_mail_settings(&state.pool, org, &saved.to_stored_json()).await?;
    // A mode that no longer signs in drops its mailbox connection in the same request, so the
    // answer shows the mailbox as not connected.
    if was_signed_in && !saved.uses_oauth() {
        pdm_db::delete_mail_oauth_connection(&state.pool, org).await?;
    }
    Ok(crate::mail_oauth_routes::settings_view(&state, org).await?.into())
}

/// POST /settings/mail/test — send a test message to the signed-in admin.
pub async fn test_mail_settings(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let admin = require_admin(&authed)?;
    let org = require_org(&authed);
    let settings = crate::mail::MailSettings::from_json(&pdm_db::get_mail_settings(&state.pool, org).await?);
    let mail = crate::mail_oauth_routes::sendable(&state, org, &settings).await?;
    crate::mail::send_mail(
        &mail,
        &admin.email,
        "Foundry PDM mail test",
        "This is a test message from Foundry PDM. Mail is working.\n",
    )
    .await?;
    Ok(serde_json::json!({ "ok": true, "to": admin.email }).into())
}

#[derive(Deserialize)]
pub struct OnshapeSettingsReq {
    pub base_url: Option<String>,
    pub access_key: Option<String>,
    pub secret: Option<String>,
    pub default_project_id: Option<Uuid>,
    pub folder_sync_enabled: Option<bool>,
    pub folder_sync_router: Option<bool>,
}

/// GET /settings/onshape — org Onshape API keys (secret never returned).
pub async fn get_onshape_settings(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_admin(&authed)?;
    let org = require_org(&authed);
    let raw = pdm_db::get_onshape_settings(&state.pool, org).await?;
    Ok(crate::onshape::OnshapeSettings::from_json(&raw)
        .public()
        .into())
}

/// PUT /settings/onshape — save Onshape API keys (admin). Empty secret keeps the current one.
pub async fn put_onshape_settings(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<OnshapeSettingsReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_admin(&authed)?;
    let org = require_org(&authed);
    if let Some(project_id) = body.default_project_id
        && pdm_db::get_project(&state.pool, project_id, org)
            .await?
            .is_none()
    {
        return Err(AppError(PdmError::NotFound(format!(
            "project {project_id}"
        ))));
    }
    let current = crate::onshape::OnshapeSettings::from_json(
        &pdm_db::get_onshape_settings(&state.pool, org).await?,
    );
    let secret = match body.secret.as_deref().map(str::trim) {
        Some("") | None => current.secret,
        Some(s) => s.to_string(),
    };
    let saved = crate::onshape::OnshapeSettings {
        base_url: body
            .base_url
            .unwrap_or(current.base_url)
            .trim()
            .trim_end_matches('/')
            .to_string(),
        access_key: body.access_key.unwrap_or(current.access_key),
        secret,
        default_project_id: body.default_project_id.or(current.default_project_id),
        folder_sync_enabled: body
            .folder_sync_enabled
            .unwrap_or(current.folder_sync_enabled),
        folder_sync_router: body
            .folder_sync_router
            .unwrap_or(current.folder_sync_router),
    };
    pdm_db::set_onshape_settings(
        &state.pool,
        org,
        &serde_json::json!({
            "base_url": saved.base_url,
            "access_key": saved.access_key,
            "secret": saved.secret,
            "default_project_id": saved.default_project_id,
            "folder_sync_enabled": saved.folder_sync_enabled,
            "folder_sync_router": saved.folder_sync_router,
        }),
    )
    .await?;
    Ok(saved.public().into())
}

#[derive(Deserialize)]
pub struct OnshapeSendReq {
    pub document_id: String,
    pub workspace_id: String,
    pub element_id: String,
    pub element_type: Option<String>,
    pub project_id: Option<Uuid>,
    pub item_id: Option<Uuid>,
    pub part_number: Option<String>,
    pub description: Option<String>,
    pub format: Option<String>,
    pub part_id: Option<String>,
    pub part_name: Option<String>,
    pub source_element_id: Option<String>,
    pub source_document_id: Option<String>,
    pub source_workspace_id: Option<String>,
    pub source_workspace_type: Option<String>,
    pub source_configuration: Option<String>,
    /// "Send as router part": also queue the SolidCraft conversion → flat-pattern
    /// DXF chain (see [`crate::onshape::SendReq::router`]).
    pub router: Option<bool>,
}

/// POST /integrations/onshape/send — export the Onshape element and check it into PDM.
pub async fn onshape_send(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<OnshapeSendReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "editor")?.clone();
    let org = require_org(&authed);
    if body.document_id.trim().is_empty() || body.element_id.trim().is_empty() {
        return Err(AppError(PdmError::Validation(
            "document_id and element_id are required".into(),
        )));
    }
    let settings = crate::onshape::OnshapeSettings::from_json(
        &pdm_db::get_onshape_settings(&state.pool, org).await?,
    );
    let result = crate::onshape::send_to_pdm(
        &state,
        org,
        user.id,
        &settings,
        crate::onshape::SendReq {
            document_id: body.document_id.trim().to_string(),
            workspace_id: body.workspace_id.trim().to_string(),
            element_id: body.element_id.trim().to_string(),
            element_type: body.element_type.unwrap_or_else(|| "partstudio".into()),
            project_id: body.project_id.or(settings.default_project_id),
            item_id: body.item_id,
            part_number: body.part_number.or_else(|| body.part_name.clone()),
            description: body.description.or_else(|| body.part_name.clone()),
            format: body.format.unwrap_or_else(|| "STEP".into()),
            part_id: body.part_id,
            part_name: body.part_name,
            source_element_id: body.source_element_id,
            source_document_id: body.source_document_id,
            source_workspace_id: body.source_workspace_id,
            source_workspace_type: body.source_workspace_type,
            source_configuration: body.source_configuration,
            router: body.router.unwrap_or(false),
        },
    )
    .await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "onshape.send",
        "item",
        result
            .get("item_id")
            .and_then(|v| v.as_str().and_then(|s| Uuid::parse_str(s).ok())),
        Some(result.clone()),
    )
    .await?;
    Ok(result.into())
}

#[derive(serde::Deserialize)]
pub struct OnshapeImportReq {
    pub url: String,
    pub name: Option<String>,
    pub part_number: Option<String>,
}

/// One Onshape Part Studio link, in the shapes Onshape share links and the PDM
/// picker produce:
/// `https://cad.onshape.com/documents/<doc>/w/<ws>/e/<element>` or the
/// immutable `.../v/<version>/e/<element>` variant. Returns
/// `(document_id, "w" or "v", workspace or version id, element_id)`.
fn parse_onshape_part_studio_url(url: &str) -> Result<(String, String, String, String), PdmError> {
    fn is_onshape_id(s: &str) -> bool {
        s.len() == 24 && s.bytes().all(|b| b.is_ascii_hexdigit())
    }
    let rest = url
        .trim()
        .strip_prefix("https://")
        .ok_or_else(|| PdmError::BadRequest("Onshape URL must start with https://".into()))?;
    let seg: Vec<&str> = rest.split('/').collect();
    let host_ok = seg
        .first()
        .is_some_and(|h| matches!(*h, "cad.onshape.com" | "onshape.com"));
    let valid = match seg.as_slice() {
        [_, "documents", doc, "w", ws, "e", el, ..]
            if host_ok && is_onshape_id(doc) && is_onshape_id(ws) && is_onshape_id(el) =>
        {
            Some((doc.to_string(), "w".to_string(), ws.to_string(), el.to_string()))
        }
        [_, "documents", doc, "v", ver, "e", el, ..]
            if host_ok && is_onshape_id(doc) && is_onshape_id(ver) && is_onshape_id(el) =>
        {
            Some((doc.to_string(), "v".to_string(), ver.to_string(), el.to_string()))
        }
        _ => None,
    };
    valid.ok_or_else(|| {
        PdmError::BadRequest("use a Part Studio link like https://cad.onshape.com/documents/<id>/w/<workspace>/e/<element>".into())
    })
}

/// POST /projects/{project_id}/onshape-import — import one Onshape Part Studio
/// into the project: the worker's `onshape.import` job fetches the offline
/// `.onshape-bundle` (Dutchman's Onshape reader, the org's channel must
/// reference a build that carries it) and checks it in as a version; the usual
/// `cad.solidcraft` conversion then follows. Re-imports land on the item
/// already tied to that document element.
pub async fn onshape_import_request(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(project_id): Path<Uuid>,
    Json(body): Json<OnshapeImportReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_user(&authed)?.clone();
    let org = require_org(&authed);
    require_role(&authed, "editor")?;
    // A tool turned off in Settings › System refuses the import first: the
    // server never downloads Dutchman for it, and the bundle reader lives in
    // it. (Checked before the Onshape keys and URL: it is the server's state,
    // not the request's.)
    let tool = pdm_db::host_tool_setting(&state.pool, pdm_db::ToolKey::Dutchman).await?;
    if !tool.enabled {
        return Err(AppError(PdmError::BadRequest(
            "Dutchman is turned off in Settings › System — the Onshape bundle import needs it"
                .into(),
        )));
    }
    let (doc, ws_seg, ws, element) = parse_onshape_part_studio_url(&body.url).map_err(AppError)?;
    let settings = crate::onshape::OnshapeSettings::from_json(
        &pdm_db::get_onshape_settings(&state.pool, org).await?,
    );
    if !settings.configured() {
        return Err(AppError(PdmError::BadRequest(
            "Onshape API keys are not configured — set them in Settings".into(),
        )));
    }
    let has_dutchman = std::env::var(pdm_update::DUTCHMAN_CLI_ENV)
        .is_ok_and(|p| !p.trim().is_empty())
        || !pdm_update::dutchman_update_disabled();
    if !has_dutchman {
        return Err(AppError(PdmError::BadRequest(
            "Dutchman is not available (no PDM_DUTCHMAN_CLI set, and PDM_DUTCHMAN_UPDATE=0)".into(),
        )));
    }
    // A tool turned off in Settings › System refuses the import: the server
    // never downloads Dutchman for it, and the bundle reader lives in it.
    let tool = pdm_db::host_tool_setting(&state.pool, pdm_db::ToolKey::Dutchman).await?;
    if !tool.enabled {
        return Err(AppError(PdmError::BadRequest(
            "Dutchman is turned off in Settings › System — the Onshape bundle import needs it"
                .into(),
        )));
    }
    pdm_db::get_project(&state.pool, project_id, org)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("project {project_id}"))))?;
    // A Part Studio with several parts imports each part as its own item
    // through the per-part STEP route, not as one bundle item.
    if ws_seg == "w"
        && let Ok(picker) = crate::onshape::picker(&state, org, &doc, &ws).await
        && let Some(parts) = picker
            .get("elements")
            .and_then(serde_json::Value::as_array)
            .and_then(|els| {
                els.iter()
                    .find(|el| el.get("id").and_then(serde_json::Value::as_str) == Some(element.as_str()))
                    .and_then(|el| el.get("parts"))
                    .and_then(serde_json::Value::as_array)
            })
        && parts.len() > 1
    {
        let mut imported = Vec::new();
        let mut errors = Vec::new();
        for part in parts {
            let (Some(part_id), Some(part_name)) = (
                part.get("id").and_then(serde_json::Value::as_str),
                part.get("name").and_then(serde_json::Value::as_str),
            ) else {
                continue;
            };
            let existing = pdm_db::find_item_by_onshape(
                &state.pool,
                org,
                &doc,
                &element,
                Some(part_id),
            )
            .await
            .ok()
            .flatten();
            if existing.as_ref().is_some_and(|e| e.project_id != project_id) {
                errors.push(format!(
                    "{part_name}: already in another project"
                ));
                continue;
            }
            let req = crate::onshape::SendReq {
                document_id: doc.clone(),
                workspace_id: ws.clone(),
                element_id: element.clone(),
                element_type: "partstudio".into(),
                project_id: Some(project_id),
                item_id: existing.map(|i| i.id),
                part_number: None,
                description: Some(part_name.to_string()),
                format: "STEP".into(),
                part_id: Some(part_id.to_string()),
                part_name: None,
                source_element_id: None,
                source_document_id: None,
                source_workspace_id: None,
                source_workspace_type: None,
                source_configuration: None,
                router: false,
            };
            match crate::onshape::send_to_pdm(&state, org, user.id, &settings, req).await {
                Ok(_) => imported.push(part_name.to_string()),
                Err(e) => errors.push(format!("{part_name}: {e}")),
            }
        }
        return Ok(serde_json::json!({
            "split": true,
            "imported": imported,
            "errors": errors,
        })
        .into());
    }
    let name = body
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let item = match pdm_db::find_item_by_onshape(&state.pool, org, &doc, &element, None).await? {
        Some(existing) => {
            if existing.project_id != project_id {
                return Err(AppError(PdmError::Conflict(
                    "This Onshape Part Studio is already linked to an item in another project"
                        .into(),
                )));
            }
            existing
        }
        None => {
            let classification = "BE";
            let prefixes = pdm_db::list_part_number_prefixes(&state.pool, org).await?;
            let prefix = pdm_core::prefix_for_category(&prefixes, classification);
            let part_number = body
                .part_number
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or(name.clone())
                .unwrap_or_else(|| {
                    // The auto part number is filled in below; a placeholder
                    // cannot be returned from this sync arm.
                    String::new()
                });
            let part_number = if part_number.is_empty() {
                let seq = pdm_db::next_part_number(&state.pool, org, &prefix).await?;
                pdm_core::generate_part_number(&prefix, seq)
            } else {
                part_number
            };
            let description = name
                .clone()
                .unwrap_or_else(|| format!("Onshape {doc}/{element}"));
            pdm_db::create_item(
                &state.pool,
                org,
                project_id,
                None,
                &part_number,
                &description,
                classification,
                Some(user.id),
            )
            .await?
        }
    };
    let _ = pdm_db::upsert_property(
        &state.pool,
        org,
        item.id,
        "onshape.document_id",
        "string",
        &serde_json::json!(doc),
    )
    .await;
    let _ = pdm_db::upsert_property(
        &state.pool,
        org,
        item.id,
        "onshape.element_id",
        "string",
        &serde_json::json!(element),
    )
    .await;
    let payload = serde_json::json!({
        "item_id": item.id,
        "url": body.url.trim(),
        "author_id": user.id,
    });
    let job = pdm_db::enqueue_job(&state.pool, org, "onshape.import", &payload).await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "project.onshape_import",
        "item",
        Some(item.id),
        Some(serde_json::json!({ "url": body.url.trim(), "project_id": project_id, "job_id": job.id })),
    )
    .await?;
    Ok(serde_json::json!({ "item": item, "job": job }).into())
}

/// The saved host-admin auto-update switch for a product (a missing row reads
/// as enabled; a DB hiccup reads as enabled so the status endpoints stay up).
async fn auto_update_setting(state: &AppState, target: pdm_db::AutoUpdateTarget) -> bool {
    pdm_db::host_auto_update_enabled(&state.pool, target)
        .await
        .unwrap_or(true)
}

/// GET /settings/cad-cli — installed SolidCraft CLI vs the newest release of
/// its settings repo, plus the tool's install settings.
pub async fn get_cad_cli(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let path = std::env::var("PDM_SOLVECRAFT_CLI")
        .unwrap_or_else(|_| pdm_update::CAD_CLI_DEFAULT_PATH.to_string());
    let installed = tokio::process::Command::new(&path)
        .arg("--version")
        .output()
        .await
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string());
    let setting = pdm_db::host_tool_setting(&state.pool, pdm_db::ToolKey::CadCli).await?;
    let repo = tool_repo_in_effect(pdm_db::ToolKey::CadCli, &setting);
    let version = tool_version_in_effect(pdm_db::ToolKey::CadCli, &setting);
    let host = caller_is_host_admin(&authed);
    // The release lookup goes to GitHub; only host admins, who can act on it, trigger it.
    let latest = if host {
        pdm_update::fetch_release(&repo, "latest")
            .await
            .ok()
            .map(|r| r.tag_name)
    } else {
        None
    };
    let update_available = match (&latest, &installed) {
        (Some(tag), Some(cur)) => pdm_update::is_newer(tag, cur),
        (Some(_), None) => true,
        _ => false,
    };
    let env_off = pdm_update::cad_cli_update_disabled();
    let auto_update_setting =
        auto_update_setting(&state, pdm_db::AutoUpdateTarget::CadCli).await;
    let provenance = pdm_update::read_tool_info(std::path::Path::new(&path));
    let versions = tool_versions_json(host, "cad-cli", &repo, &version).await;
    let mut out = tool_setting_json(pdm_db::ToolKey::CadCli, &setting);
    let extra = serde_json::json!({
        "path": host_path(&authed, path),
        "installed": installed,
        "latest": latest,
        "update_available": update_available,
        "versions": versions,
        "provenance": provenance,
        "needs_install": needs_install(
            installed.is_some(),
            provenance.as_ref().map(|i| (i.repo.as_str(), i.channel.as_str())),
            &repo,
            &version,
        ),
        "auto_update": !env_off && auto_update_setting,
        "auto_update_env_off": env_off,
        "auto_update_setting": auto_update_setting,
        "source": pdm_update::github_releases_url(&repo),
    });
    if let Some(extra) = extra.as_object() {
        out.extend(extra.clone());
    }
    Ok(serde_json::Value::Object(out).into())
}

/// POST /settings/cad-cli/update — download the CLI release the settings name
/// onto this host now (host admin).
pub async fn update_cad_cli(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_host_admin(&authed)?;
    let setting = pdm_db::host_tool_setting(&state.pool, pdm_db::ToolKey::CadCli).await?;
    refuse_tool_off(pdm_db::ToolKey::CadCli, &setting)?;
    let repo = tool_repo_in_effect(pdm_db::ToolKey::CadCli, &setting);
    let version = tool_version_in_effect(pdm_db::ToolKey::CadCli, &setting);
    let dest = std::env::var("PDM_SOLVECRAFT_CLI")
        .unwrap_or_else(|_| pdm_update::CAD_CLI_DEFAULT_PATH.to_string());
    let tag = pdm_update::apply_cad_cli_for(std::path::Path::new(&dest), &repo, &version)
        .await
        .map_err(|e| AppError(PdmError::Internal(e.to_string())))?;
    Ok(serde_json::json!({ "ok": true, "installed": tag, "path": dest }).into())
}

/// GET /settings/dutchman — the installed Dutchman (native-CAD → SolidCraft
/// feature-tree converter), this org's conversion settings, the tool's install
/// settings, and the release versions to pick from.
pub async fn get_dutchman(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let path = pdm_update::dutchman_cli_path();
    let installed = if std::path::Path::new(&path).exists() {
        pdm_update::dutchman_version_of(std::path::Path::new(&path)).await
    } else {
        None
    };
    let info = pdm_update::read_dutchman_info(std::path::Path::new(&path));
    let settings = pdm_db::get_dutchman_settings(&state.pool, org).await?;
    let setting = pdm_db::host_tool_setting(&state.pool, pdm_db::ToolKey::Dutchman).await?;
    let repo = tool_repo_in_effect(pdm_db::ToolKey::Dutchman, &setting);
    let version = tool_version_in_effect(pdm_db::ToolKey::Dutchman, &setting);
    // Release and version lookups go to GitHub; only host admins, who pick the
    // version, trigger them. Everyone else gets the current version as the only option.
    let host = caller_is_host_admin(&authed);
    let latest = if host {
        pdm_update::fetch_release(&repo, "latest")
            .await
            .ok()
            .map(|r| r.tag_name)
    } else {
        None
    };
    // A due update: no binary yet, or the installed build came from another
    // repo or version than the settings (the boot/interval loop chases marker changes).
    let update_available = !std::path::Path::new(&path).exists()
        || info
            .as_ref()
            .map(|i| i.channel != version || !i.repo.is_empty() && i.repo != repo)
            .unwrap_or(true);
    let channels = tool_versions_json(host, "dutchman", &repo, &version).await;
    let env_off = pdm_update::dutchman_update_disabled();
    let auto_update_setting =
        auto_update_setting(&state, pdm_db::AutoUpdateTarget::Dutchman).await;
    let needs_install = needs_install(
        std::path::Path::new(&path).exists(),
        info.as_ref().map(|i| (i.repo.as_str(), i.channel.as_str())),
        &repo,
        &version,
    );
    let mut out = tool_setting_json(pdm_db::ToolKey::Dutchman, &setting);
    let extra = serde_json::json!({
        // Where Dutchman lives on the host: host admins only, as for the CAD CLI.
        "path": host_path(&authed, path),
        "installed": installed,
        "info": info,
        "settings": settings,
        "latest": latest,
        "update_available": update_available,
        // The version menu (the "channels" name stays for old clients).
        "versions": channels.clone(),
        "channels": channels,
        "provenance": info,
        "needs_install": needs_install,
        "auto_update": !env_off && auto_update_setting,
        "auto_update_env_off": env_off,
        "auto_update_setting": auto_update_setting,
        "source": pdm_update::github_releases_url(&repo),
    });
    if let Some(extra) = extra.as_object() {
        out.extend(extra.clone());
    }
    Ok(serde_json::Value::Object(out).into())
}

/// PUT /settings/dutchman — this org's Dutchman conversion settings (admin); the release
/// channel is server-wide and needs a host admin.
#[derive(serde::Deserialize)]
pub struct DutchmanSettingsReq {
    channel: Option<String>,
    preset: Option<String>,
    part_positions: Option<String>,
    verify: Option<bool>,
    timeout_secs: Option<u64>,
    onshape_max_calls: Option<u32>,
}

pub async fn save_dutchman(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<DutchmanSettingsReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_admin(&authed)?;
    let org = require_org(&authed);
    let mut settings = pdm_db::get_dutchman_settings(&state.pool, org).await?;
    // The release channel is server-wide (one Dutchman binary serves every organization):
    // only a host admin changes it. Re-sending the current channel with the org's own
    // conversion options stays open to org admins.
    let new_channel = body
        .channel
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && *s != settings.channel);
    if let Some(v) = &new_channel {
        require_host_admin(&authed)?;
        settings.channel = v.clone();
    }
    if let Some(v) = body.preset.filter(|s| !s.trim().is_empty()) {
        settings.preset = v.trim().to_string();
    }
    if let Some(v) = body.part_positions.filter(|s| !s.trim().is_empty()) {
        settings.part_positions = v.trim().to_string();
    }
    if let Some(v) = body.verify {
        settings.verify = v;
    }
    if let Some(v) = body.timeout_secs {
        settings.timeout_secs = v;
    }
    if let Some(v) = body.onshape_max_calls {
        settings.onshape_max_calls = v;
    }
    settings.validate()?;
    if let Some(v) = &new_channel {
        pdm_db::set_host_dutchman_channel(&state.pool, v).await?;
    }
    pdm_db::set_dutchman_settings(&state.pool, org, &settings).await?;
    Ok(serde_json::json!({ "settings": settings }).into())
}

/// GET /settings/nest-defaults — the org's saved laser-nest create-panel
/// defaults (null when unset).
pub async fn get_nest_defaults(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let defaults = pdm_db::get_org_nest_defaults(&state.pool, org).await?;
    Ok(serde_json::json!({ "defaults": defaults }).into())
}

/// PUT /settings/nest-defaults — save the org's laser-nest defaults (admin).
///
/// Mounting holes: omitted keeps the saved values; an explicit `null` clears
/// them; a table must be complete and valid to be saved. The request is read
/// as raw JSON for this one distinction: `null` deserializes to `None` for
/// the double-`Option`, the same as an omitted field, so the typed body
/// cannot tell a clear from an omission.
pub async fn save_nest_defaults(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(raw): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_admin(&authed)?;
    let org = require_org(&authed);
    if matches!(raw.get("mountHoles"), Some(v) if !v.is_null()) {
        // A table (or any other non-null value) must be a complete, valid
        // mounting-hole settings table.
        match serde_json::from_value::<pdm_nesting::mount::MountHoleSettings>(
            raw["mountHoles"].clone(),
        ) {
            Ok(s) if s.validate().is_empty() => {}
            Ok(s) => {
                return Err(AppError(PdmError::Validation(format!(
                    "mountHoles: {}",
                    s.validate().join("; ")
                ))));
            }
            Err(e) => {
                return Err(AppError(PdmError::Validation(format!(
                    "mountHoles must be a complete mounting-hole settings table: {e}"
                ))));
            }
        }
    }
    let clear_mount_holes = raw.get("mountHoles").is_some_and(|v| v.is_null());
    let omit_mount_holes = raw.get("mountHoles").is_none();
    let mut body: pdm_core::NestDefaults =
        serde_json::from_value(raw).map_err(|e| AppError(PdmError::Validation(e.to_string())))?;
    if clear_mount_holes {
        // Explicit clear.
        body.mount_holes = None;
    } else if omit_mount_holes {
        // Omitted: keep the saved values.
        body.mount_holes = pdm_db::get_org_nest_defaults(&state.pool, org)
            .await?
            .and_then(|d| d.mount_holes);
    }
    pdm_db::set_org_nest_defaults(&state.pool, org, &body).await?;
    Ok(serde_json::json!({ "defaults": body }).into())
}

/// POST /settings/dutchman/update — pull the release the server's settings
/// reference onto this host now (host admin).
pub async fn update_dutchman(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_host_admin(&authed)?;
    let setting = pdm_db::host_tool_setting(&state.pool, pdm_db::ToolKey::Dutchman).await?;
    refuse_tool_off(pdm_db::ToolKey::Dutchman, &setting)?;
    let repo = tool_repo_in_effect(pdm_db::ToolKey::Dutchman, &setting);
    let channel = tool_version_in_effect(pdm_db::ToolKey::Dutchman, &setting);
    let dest = std::path::PathBuf::from(pdm_update::dutchman_cli_path());
    let rel = pdm_update::apply_dutchman_tag_for(&dest, &repo, &channel, &channel)
        .await
        .map_err(|e| AppError(PdmError::Internal(e.to_string())))?;
    Ok(serde_json::json!({
        "ok": true,
        "channel": channel,
        "installed": rel.tag_name,
        "path": dest.to_string_lossy(),
    })
    .into())
}

/// Where the SolidCraft web build is served from at runtime: the portal
/// directory's `editors/solidcraft` (the image layout), else the source tree's
/// `static/editors/solidcraft` (dev).
fn solidcraft_web_dir() -> Option<std::path::PathBuf> {
    if let Some(dir) = pdm_update::solidcraft_web_dir() {
        return Some(dir);
    }
    let dev = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("static/editors/solidcraft");
    dev.is_dir().then_some(dev)
}

/// GET /settings/solidcraft-web — the installed "Edit in SolidCraft web" build
/// vs the newest release of its settings repo, plus the tool's install settings.
pub async fn get_solidcraft_web(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let dir = solidcraft_web_dir();
    let installed = dir
        .as_ref()
        .and_then(|d| pdm_update::installed_solidcraft_web_version(d));
    let setting =
        pdm_db::host_tool_setting(&state.pool, pdm_db::ToolKey::SolidcraftWeb).await?;
    let repo = tool_repo_in_effect(pdm_db::ToolKey::SolidcraftWeb, &setting);
    // The release lookup goes to GitHub; only host admins, who can act on it, trigger it.
    let latest = if caller_is_host_admin(&authed) {
        pdm_update::fetch_release(&repo, "latest")
            .await
            .ok()
            .map(|r| r.tag_name)
    } else {
        None
    };
    let update_available = match (&latest, &installed) {
        (Some(tag), Some(cur)) => pdm_update::is_newer(tag, cur),
        _ => false,
    };
    let env_off = pdm_update::sc_web_update_disabled();
    let auto_update_setting =
        auto_update_setting(&state, pdm_db::AutoUpdateTarget::SolidcraftWeb).await;
    let host = caller_is_host_admin(&authed);
    let version = tool_version_in_effect(pdm_db::ToolKey::SolidcraftWeb, &setting);
    let provenance = dir.as_ref().and_then(|d| pdm_update::read_scweb_info(d));
    let versions =
        tool_versions_json(host, "solidcraft-web", &repo, &version).await;
    let mut out = tool_setting_json(pdm_db::ToolKey::SolidcraftWeb, &setting);
    let extra = serde_json::json!({
        "dir": dir.and_then(|d| host_path(&authed, d.to_string_lossy().into_owned())),
        "installed": installed,
        "latest": latest,
        "update_available": update_available,
        "versions": versions,
        "provenance": provenance,
        "needs_install": needs_install(
            installed.is_some(),
            provenance.as_ref().map(|i| (i.repo.as_str(), i.channel.as_str())),
            &repo,
            &version,
        ),
        "auto_update": !env_off && auto_update_setting,
        "auto_update_env_off": env_off,
        "auto_update_setting": auto_update_setting,
        "source": pdm_update::github_releases_url(&repo),
    });
    if let Some(extra) = extra.as_object() {
        out.extend(extra.clone());
    }
    Ok(serde_json::Value::Object(out).into())
}

/// The ArtCraft editor dirs this deployment serves (the portal's
/// `editors/<app>` when it ships them, otherwise the source-tree copies for a
/// dev checkout, so the panel can still show what is installed).
fn artcraft_editor_dirs() -> Vec<(String, std::path::PathBuf)> {
    pdm_update::craft_editor_dirs().unwrap_or_else(|| {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("static")
            .join("editors");
        pdm_update::CRAFT_APPS
            .iter()
            .map(|(app, _)| (app.to_string(), root.join(app)))
            .collect()
    })
}

/// GET /settings/artcraft — the bundled ArtCraft editors (PdfCraft / CadCraft)
/// vs the newest releases of their settings repos, each editor's install
/// settings, plus the shared auto-update switch.
pub async fn get_artcraft(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let host = caller_is_host_admin(&authed);
    let mut editors = Vec::new();
    for (app, name) in pdm_update::CRAFT_APPS {
        let dir = artcraft_editor_dirs()
            .iter()
            .find(|(a, _)| a == app)
            .map(|(_, d)| d.clone())
            .unwrap_or_else(|| std::path::PathBuf::from(app));
        let installed = pdm_update::installed_craft_version(&dir);
        let tool = pdm_db::ToolKey::parse(app)
            .ok_or_else(|| AppError(PdmError::Internal("unknown craft editor".into())))?;
        let setting = pdm_db::host_tool_setting(&state.pool, tool).await?;
        let repo = tool_repo_in_effect(tool, &setting);
        let version = tool_version_in_effect(tool, &setting);
        let latest = if host {
            pdm_update::fetch_release(&repo, "latest")
                .await
                .ok()
                .map(|r| r.tag_name)
        } else {
            None
        };
        let update_available = match (&latest, &installed) {
            (Some(l), Some(i)) => pdm_update::is_newer(l, i),
            (Some(_), None) => true,
            _ => false,
        };
        // The record of what the installed build came from; an image-baked
        // build has none (and needs install until the first check replaces it).
        let provenance = pdm_update::read_craft_info(&dir).map(|i| {
            serde_json::json!({
                "repo": i.repo, "channel": i.channel, "tag": i.tag, "version": i.version,
            })
        });
        let versions = tool_versions_json(host, tool.api_name(), &repo, &version).await;
        let mut editor = tool_setting_json(tool, &setting);
        let extra = serde_json::json!({
            "app": app,
            "name": name,
            "dir": host_path(&authed, dir.to_string_lossy().into_owned()),
            "installed": installed,
            "latest": latest,
            "update_available": update_available,
            "versions": versions,
            "provenance": provenance,
            "needs_install": needs_install(
                installed.is_some(),
                provenance.as_ref().and_then(|p| {
                    Some((
                        p.get("repo")?.as_str()?,
                        p.get("channel")?.as_str()?,
                    ))
                }),
                &repo,
                &version,
            ),
            "source": pdm_update::github_releases_url(&repo),
        });
        if let Some(extra) = extra.as_object() {
            editor.extend(extra.clone());
        }
        editors.push(serde_json::Value::Object(editor));
    }
    let env_off = pdm_update::craft_update_disabled();
    let auto_update_setting = auto_update_setting(&state, pdm_db::AutoUpdateTarget::Craft).await;
    Ok(serde_json::json!({
        "editors": editors,
        "auto_update": !env_off && auto_update_setting,
        "auto_update_env_off": env_off,
        "auto_update_setting": auto_update_setting,
        "source": "https://github.com/storytold",
    })
    .into())
}

/// POST /settings/artcraft/update — pull the release each editor's settings
/// name now (host admin).
pub async fn update_artcraft(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_host_admin(&authed)?;
    let dirs = pdm_update::craft_editor_dirs().ok_or_else(|| {
        AppError(PdmError::BadRequest(
            "no ArtCraft editor directory on this server (PDM_PORTAL_DIR)".into(),
        ))
    })?;
    let mut installed = Vec::new();
    let mut failed = Vec::new();
    let mut skipped = Vec::new();
    for (app, dir) in dirs {
        let tool = match pdm_db::ToolKey::parse(&app) {
            Some(tool) => tool,
            None => {
                failed.push(serde_json::json!({ "app": app, "error": "unknown editor" }));
                continue;
            }
        };
        let setting = pdm_db::host_tool_setting(&state.pool, tool).await?;
        // A tool the settings turn off, or the deployment opts out of, is not
        // downloaded — the same refusal the "Install now" button gets.
        if let Err(e) = refuse_tool_off(tool, &setting) {
            skipped.push(serde_json::json!({ "app": app, "error": e.0.to_string() }));
            continue;
        }
        let repo = tool_repo_in_effect(tool, &setting);
        let version = tool_version_in_effect(tool, &setting);
        match pdm_update::apply_craft_editor_for(&app, &dir, &repo, &version).await {
            Ok(tag) => installed.push(serde_json::json!({ "app": app, "installed": tag })),
            Err(e) => failed.push(serde_json::json!({ "app": app, "error": e.to_string() })),
        }
    }
    if installed.is_empty() {
        let why = if skipped.is_empty() {
            "no ArtCraft editor updated".to_string()
        } else {
            format!(
                "no ArtCraft editor updated: {}",
                skipped
                    .iter()
                    .map(|s| {
                        format!(
                            "{}: {}",
                            s["app"].as_str().unwrap_or("?"),
                            s["error"].as_str().unwrap_or("?")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            )
        };
        return Err(AppError(PdmError::Internal(why)));
    }
    Ok(serde_json::json!({
        "ok": true,
        "installed": installed,
        "failed": failed,
        "skipped": skipped,
    })
    .into())
}

/// PUT /settings/pdm-release-repo — change the server-wide PDM release repository.
#[derive(serde::Deserialize)]
pub struct PdmReleaseRepoReq {
    repo: String,
}

pub async fn save_pdm_release_repo(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<PdmReleaseRepoReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_host_admin(&authed)?;
    let repo = if body.repo.trim().is_empty() {
        None
    } else {
        Some(
            pdm_update::parse_repo_input(&body.repo, &pdm_update::base_url()).ok_or_else(|| {
                AppError(PdmError::BadRequest(
                    "Enter owner/repo or a repository URL on the configured Gitea server.".into(),
                ))
            })?,
        )
    };
    {
        let mut update = state.update.write().await;
        pdm_db::set_host_pdm_update_repo(&state.pool, repo).await?;
        let previous = update.effective_repo();
        update.repo_override = repo.map(str::to_owned);
        if update.effective_repo() != previous {
            update.latest = None;
            update.update_available = false;
        }
    }
    if !pdm_update::check_disabled() {
        let build = version_info();
        let current = build["build"]
            .as_str()
            .or_else(|| build["version"].as_str())
            .unwrap_or_default();
        pdm_update::boot_check(state.update, None, current).await;
    }
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// PUT /settings/auto-update — the host-admin auto-update switch for one
/// product ("cad-cli" | "solidcraft-web" | "dutchman" | "artcraft"). The
/// System panel replaced this switch with the per-tool Install switch and
/// version menu (PUT /settings/tools/{tool}); the switch stays for old
/// clients: off turns the tool's Install switch off (it keeps working with the
/// build it has, the server just never downloads or updates it), on turns it
/// back on. The repo and the version are never touched here: turning the
/// switch back on resumes the version the tool tracks (a Dutchman `nightly`
/// stays `nightly`).
#[derive(serde::Deserialize)]
pub struct AutoUpdateReq {
    target: String,
    enabled: bool,
}

pub async fn save_auto_update(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<AutoUpdateReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_host_admin(&authed)?;
    let target = match body.target.as_str() {
        "cad-cli" => pdm_db::AutoUpdateTarget::CadCli,
        "solidcraft-web" => pdm_db::AutoUpdateTarget::SolidcraftWeb,
        "dutchman" => pdm_db::AutoUpdateTarget::Dutchman,
        "artcraft" => pdm_db::AutoUpdateTarget::Craft,
        _ => {
            return Err(AppError(PdmError::BadRequest(
                "unknown auto-update target".into(),
            )));
        }
    };
    // The new model's records, kept in step with the legacy switch: the switch
    // is the Install switch of every tool the target covers. The repo and the
    // version stay as they are.
    let tools: &[pdm_db::ToolKey] = match target {
        pdm_db::AutoUpdateTarget::CadCli => &[pdm_db::ToolKey::CadCli],
        pdm_db::AutoUpdateTarget::SolidcraftWeb => &[pdm_db::ToolKey::SolidcraftWeb],
        pdm_db::AutoUpdateTarget::Dutchman => &[pdm_db::ToolKey::Dutchman],
        pdm_db::AutoUpdateTarget::Craft => {
            &[pdm_db::ToolKey::Pdfcraft, pdm_db::ToolKey::Cadcraft]
        }
    };
    for tool in tools {
        let tool = *tool;
        let mut setting = pdm_db::host_tool_setting(&state.pool, tool).await?;
        if setting.enabled != body.enabled {
            setting.enabled = body.enabled;
            pdm_db::set_host_tool_setting(&state.pool, tool, &setting).await?;
        }
    }
    pdm_db::set_host_auto_update(&state.pool, target, body.enabled).await?;
    Ok(serde_json::json!({
        "ok": true,
        "target": body.target,
        "enabled": body.enabled,
        "pinned": [],
    })
    .into())
}

// ── Tool install settings (Settings › System) ────────────────────────────
//
// One server-wide record per bundled tool (`tool.cad_cli`,
// `tool.solidcraft_web`, `tool.dutchman`, `tool.pdfcraft`, `tool.cadcraft`):
// the Install switch, the GitHub `owner/repo` its releases come from, and the
// version to track (`latest`, `nightly`, or a pinned tag). The env vars stay
// the deployment override: a set variable wins over the saved setting, and
// the System panel shows the field as locked with the variable's name.

/// The env vars that lock a tool's repo / version fields for this deployment:
/// a set variable wins over the saved setting, and the panel shows the field
/// as locked with the variable's name. An unset variable locks nothing.
/// Only Dutchman has them today.
fn env_locks(tool: pdm_db::ToolKey) -> (Option<&'static str>, Option<&'static str>) {
    let set = |name: &'static str| -> Option<&'static str> {
        std::env::var(name)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|_| name)
    };
    match tool {
        pdm_db::ToolKey::Dutchman => (
            set(pdm_update::DUTCHMAN_REPO_ENV),
            set(pdm_update::DUTCHMAN_CHANNEL_ENV),
        ),
        _ => (None, None),
    }
}

/// The repo in effect for a tool: the deployment env var when set (it wins),
/// else the saved setting (the record defaults it to the upstream repo).
fn tool_repo_in_effect(tool: pdm_db::ToolKey, setting: &pdm_db::ToolSetting) -> String {
    let env = match tool {
        pdm_db::ToolKey::Dutchman => std::env::var(pdm_update::DUTCHMAN_REPO_ENV).ok(),
        _ => None,
    };
    pdm_update::repo_in_effect(env.as_deref(), &setting.repo, tool.default_repo())
}

/// The version spec in effect for a tool: the deployment env var when set (it
/// wins), else the saved setting.
fn tool_version_in_effect(tool: pdm_db::ToolKey, setting: &pdm_db::ToolSetting) -> String {
    let env = match tool {
        pdm_db::ToolKey::Dutchman => std::env::var(pdm_update::DUTCHMAN_CHANNEL_ENV).ok(),
        _ => None,
    };
    pdm_update::version_in_effect(env.as_deref(), &setting.version)
}

/// The env var that is the deployment-level opt-out of a tool's updates:
/// `0` there keeps the System panel's Install switch off for this deployment.
fn update_env_name(tool: pdm_db::ToolKey) -> &'static str {
    match tool {
        pdm_db::ToolKey::CadCli => pdm_update::CAD_CLI_UPDATE_ENV,
        pdm_db::ToolKey::SolidcraftWeb => pdm_update::SC_WEB_UPDATE_ENV,
        pdm_db::ToolKey::Dutchman => pdm_update::DUTCHMAN_UPDATE_ENV,
        pdm_db::ToolKey::Pdfcraft | pdm_db::ToolKey::Cadcraft => pdm_update::CRAFT_UPDATE_ENV,
    }
}

/// The settings block every `/settings/{tool}` answer carries: the server-wide
/// record, the repo and version in effect, and which fields the env locks.
fn tool_setting_json(
    tool: pdm_db::ToolKey,
    setting: &pdm_db::ToolSetting,
) -> serde_json::Map<String, serde_json::Value> {
    let (repo_env, version_env) = env_locks(tool);
    let mut map = serde_json::Map::new();
    map.insert("tool".into(), serde_json::json!(tool.api_name()));
    map.insert("enabled".into(), serde_json::json!(setting.enabled));
    map.insert(
        "repo".into(),
        serde_json::json!(tool_repo_in_effect(tool, setting)),
    );
    map.insert(
        "version".into(),
        serde_json::json!(tool_version_in_effect(tool, setting)),
    );
    map.insert(
        "default_repo".into(),
        serde_json::json!(tool.default_repo()),
    );
    map.insert(
        "update_env".into(),
        serde_json::json!(update_env_name(tool)),
    );
    map.insert(
        "locked_by_env".into(),
        serde_json::json!({ "repo": repo_env, "version": version_env }),
    );
    map
}

/// The version menu with the current version included: a pin the repo's
/// recent-tags list does not show (an older tag, or one written without the
/// repo's leading `v`) stays visible and selected instead of the menu
/// silently reading `latest`.
fn ensure_current_version(
    mut options: Vec<(String, String)>,
    version: &str,
) -> Vec<(String, String)> {
    if !options.iter().any(|(value, _)| value == version) {
        options.insert(
            0,
            (
                version.to_string(),
                format!("{version} (current)"),
            ),
        );
    }
    options
}

/// The version menu of a tool's repo for the answer: the host admin's pick
/// list (`latest`, `nightly`, recent tags), or the current version alone for
/// everyone else (the list goes to GitHub; only the picker needs it).
async fn tool_versions_json(
    host: bool,
    tool: &str,
    repo: &str,
    version: &str,
) -> serde_json::Value {
    if !host {
        return serde_json::json!([{ "value": version, "label": version }]);
    }
    pdm_update::tool_versions(tool, repo).await.map_or_else(
        |_| {
            serde_json::json!([
                { "value": "latest", "label": "Latest stable" },
                { "value": version, "label": version },
            ])
        },
        |opts| {
            serde_json::json!(ensure_current_version(opts, version)
                .into_iter()
                .map(|(value, label)| serde_json::json!({ "value": value, "label": label }))
                .collect::<Vec<_>>())
        },
    )
}

/// Whether the installed build matches the settings (the System panel's
/// "Needs install" badge): a build is there, and its record names the same
/// repo and version spec. No record (an image-baked build) needs install
/// until the first check adopts it.
fn needs_install(
    installed_present: bool,
    provenance: Option<(&str, &str)>,
    repo: &str,
    version: &str,
) -> bool {
    !installed_present
        || !matches!(provenance, Some((p_repo, p_channel)) if p_repo == repo && p_channel == version)
}

/// Where a tool installs on this host, or `None` where there is nothing to
/// install in place (a source-tree dev run has no portal directory).
fn tool_install_dir(tool: pdm_db::ToolKey) -> Option<std::path::PathBuf> {
    match tool {
        pdm_db::ToolKey::CadCli => Some(std::path::PathBuf::from(
            std::env::var("PDM_SOLVECRAFT_CLI")
                .unwrap_or_else(|_| pdm_update::CAD_CLI_DEFAULT_PATH.to_string()),
        )),
        pdm_db::ToolKey::Dutchman => {
            Some(std::path::PathBuf::from(pdm_update::dutchman_cli_path()))
        }
        pdm_db::ToolKey::SolidcraftWeb => solidcraft_web_dir(),
        pdm_db::ToolKey::Pdfcraft | pdm_db::ToolKey::Cadcraft => artcraft_editor_dirs()
            .into_iter()
            .find(|(app, _)| app == tool.api_name())
            .map(|(_, dir)| dir),
    }
}

/// Install or update one tool now, the way the boot/interval loops do.
async fn ensure_tool_now(
    tool: pdm_db::ToolKey,
    dest: &std::path::Path,
    repo: &str,
    version: &str,
) -> Result<Option<String>, pdm_update::Error> {
    match tool {
        pdm_db::ToolKey::CadCli => pdm_update::ensure_cad_cli_for(dest, repo, version).await,
        pdm_db::ToolKey::Dutchman => {
            pdm_update::ensure_dutchman_for_repo(dest, repo, version).await
        }
        pdm_db::ToolKey::SolidcraftWeb => {
            pdm_update::ensure_solidcraft_web_for(dest, repo, version).await
        }
        pdm_db::ToolKey::Pdfcraft => {
            pdm_update::ensure_craft_for("pdfcraft", dest, repo, version).await
        }
        pdm_db::ToolKey::Cadcraft => {
            pdm_update::ensure_craft_for("cadcraft", dest, repo, version).await
        }
    }
}

/// The install a settings change starts right away (the PUT handler spawns it
/// so the change takes effect without waiting for the hourly loop).
async fn run_tool_install(
    tool: pdm_db::ToolKey,
    dest: std::path::PathBuf,
    repo: String,
    version: String,
) {
    match ensure_tool_now(tool, &dest, &repo, &version).await {
        Ok(Some(tag)) => {
            tracing::info!(tool = tool.api_name(), tag, "installed the tool after a settings change")
        }
        Ok(None) => tracing::debug!(tool = tool.api_name(), "tool is current after a settings change"),
        Err(e) => {
            tracing::warn!(tool = tool.api_name(), "install after a settings change failed: {e}")
        }
    }
}

/// Whether a tool's updates are opted out at the deployment level (the env
/// vars `PDM_CLI_UPDATE`, `PDM_WEB_UPDATE`, `PDM_DUTCHMAN_UPDATE` and
/// `PDM_CRAFT_UPDATE`): where one is `0`, a settings change does not start an
/// install and "Install now" is refused with the variable's name.
fn update_env_gate(tool: pdm_db::ToolKey) -> Result<(), &'static str> {
    let disabled = match tool {
        pdm_db::ToolKey::CadCli => pdm_update::cad_cli_update_disabled(),
        pdm_db::ToolKey::SolidcraftWeb => pdm_update::sc_web_update_disabled(),
        pdm_db::ToolKey::Dutchman => pdm_update::dutchman_update_disabled(),
        pdm_db::ToolKey::Pdfcraft | pdm_db::ToolKey::Cadcraft => {
            pdm_update::craft_update_disabled()
        }
    };
    if disabled {
        Err(update_env_name(tool))
    } else {
        Ok(())
    }
}

/// Refuse a download of a tool the settings turn off or the deployment's env
/// var opts out of, with the same answer the "Install now" button gets: every
/// endpoint that pulls a release checks this first, so a tool that is off is
/// never downloaded — not by the loops, not by a settings change, and not by
/// the old update-now endpoints.
fn refuse_tool_off(tool: pdm_db::ToolKey, setting: &pdm_db::ToolSetting) -> Result<(), AppError> {
    if !setting.enabled {
        return Err(AppError(PdmError::BadRequest(format!(
            "{} is turned off in Settings › System — turn Install on first",
            tool.api_name()
        ))));
    }
    if let Err(env) = update_env_gate(tool) {
        return Err(AppError(PdmError::BadRequest(format!(
            "{env}=0 keeps this deployment from downloading {}",
            tool.api_name()
        ))));
    }
    Ok(())
}

/// GET /settings/tools/{tool}/versions — the version menu for a tool's repo:
/// `latest`, `nightly` where the repo publishes one, and the recent release
/// tags, each checked to carry the asset the tool needs for this platform and
/// architecture (a fork without a Linux tarball is refused with a clear
/// message).
pub async fn tool_versions_menu(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(tool): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_host_admin(&authed)?;
    let tool = pdm_db::ToolKey::parse(&tool)
        .ok_or_else(|| AppError(PdmError::BadRequest("unknown tool".into())))?;
    let setting = pdm_db::host_tool_setting(&state.pool, tool).await?;
    let repo = tool_repo_in_effect(tool, &setting);
    let version = tool_version_in_effect(tool, &setting);
    let versions = pdm_update::tool_versions(tool.api_name(), &repo)
        .await
        .map(|opts| ensure_current_version(opts, &version))
        .map_err(|e| AppError(PdmError::BadRequest(e.to_string())))?;
    Ok(serde_json::json!({
        "tool": tool.api_name(),
        "repo": repo,
        "versions": versions
            .into_iter()
            .map(|(value, label)| serde_json::json!({ "value": value, "label": label }))
            .collect::<Vec<_>>(),
    })
    .into())
}

/// PUT /settings/tools/{tool} — a tool's install settings (host admin): the
/// Install switch, the release repo (`owner/repo`, checked to exist with
/// releases before saving) and the version to track. A repo or version an env
/// var locks cannot change. Changing the repo or the version starts the
/// tool's install right away. Writes an audit row.
#[derive(serde::Deserialize)]
pub struct ToolSettingReq {
    enabled: Option<bool>,
    repo: Option<String>,
    version: Option<String>,
}

pub async fn save_tool_setting(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(tool): Path<String>,
    Json(body): Json<ToolSettingReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_host_admin(&authed)?;
    let tool = pdm_db::ToolKey::parse(&tool)
        .ok_or_else(|| AppError(PdmError::BadRequest("unknown tool".into())))?;
    let mut setting = pdm_db::host_tool_setting(&state.pool, tool).await?;
    let (repo_env, version_env) = env_locks(tool);
    if let Some(repo) = body.repo.map(|s| s.trim().to_string()) {
        if repo != setting.repo {
            if let Some(env) = repo_env {
                return Err(AppError(PdmError::BadRequest(format!(
                    "{env} locks the repository for this deployment"
                ))));
            }
            if !pdm_db::valid_tool_repo(&repo) {
                return Err(AppError(PdmError::BadRequest(
                    "repository must be an owner/repo (GitHub), not a URL".into(),
                )));
            }
            pdm_update::check_tool_repo(&repo)
                .await
                .map_err(|e| AppError(PdmError::BadRequest(e.to_string())))?;
            setting.repo = repo;
        }
    }
    if let Some(version) = body.version.map(|s| s.trim().to_string()) {
        if version != setting.version {
            if let Some(env) = version_env {
                return Err(AppError(PdmError::BadRequest(format!(
                    "{env} locks the version for this deployment"
                ))));
            }
            if !pdm_db::valid_tool_version(&version) {
                return Err(AppError(PdmError::BadRequest(
                    "version must be a release tag, latest or nightly".into(),
                )));
            }
            setting.version = version;
        }
    }
    if let Some(enabled) = body.enabled {
        setting.enabled = enabled;
    }
    pdm_db::set_host_tool_setting(&state.pool, tool, &setting).await?;
    pdm_db::record_audit(
        &state.pool,
        authed.org_id,
        Some(user.id),
        "",
        "host.tool_setting_updated",
        "server",
        None,
        Some(serde_json::json!({
            "tool": tool.api_name(),
            "enabled": setting.enabled,
            "repo": setting.repo,
            "version": setting.version,
        })),
    )
    .await?;
    // A settings change installs right away, not at the next hourly loop —
    // unless the deployment's env var opts this tool's updates out.
    let mut install_started = false;
    if setting.enabled
        && update_env_gate(tool).is_ok()
        && let Some(dest) = tool_install_dir(tool)
    {
        let repo = tool_repo_in_effect(tool, &setting);
        let version = tool_version_in_effect(tool, &setting);
        tokio::spawn(run_tool_install(tool, dest, repo, version));
        install_started = true;
    }
    Ok(serde_json::json!({
        "tool": tool.api_name(),
        "setting": setting,
        "install_started": install_started,
    })
    .into())
}

/// POST /settings/tools/{tool}/install — install or update this tool now
/// (host admin), the way the hourly loop would. A tool the settings turn off
/// is refused.
pub async fn install_tool_now(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(tool): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_host_admin(&authed)?;
    let tool = pdm_db::ToolKey::parse(&tool)
        .ok_or_else(|| AppError(PdmError::BadRequest("unknown tool".into())))?;
    let setting = pdm_db::host_tool_setting(&state.pool, tool).await?;
    refuse_tool_off(tool, &setting)?;
    let dest = tool_install_dir(tool).ok_or_else(|| {
        AppError(PdmError::BadRequest(
            "no install directory for this tool on this server (PDM_PORTAL_DIR)".into(),
        ))
    })?;
    let repo = tool_repo_in_effect(tool, &setting);
    let version = tool_version_in_effect(tool, &setting);
    match ensure_tool_now(tool, &dest, &repo, &version).await {
        Ok(Some(tag)) => Ok(serde_json::json!({
            "ok": true, "tool": tool.api_name(), "installed": tag,
            "path": dest.to_string_lossy(),
        })
        .into()),
        Ok(None) => Ok(serde_json::json!({
            "ok": true, "tool": tool.api_name(), "installed": null,
            "path": dest.to_string_lossy(), "current": true,
        })
        .into()),
        Err(e) => Err(AppError(PdmError::Internal(e.to_string()))),
    }
}

/// DELETE /settings/tools/{tool}/files — remove the tool's installed files
/// from this host (host admin; the System panel's "Remove installed files",
/// behind a confirm dialog). The tool's Install switch turns off with the
/// removal, so the hourly loop does not reinstall it: turning Install back on
/// installs the chosen version. Writes an audit row.
pub async fn remove_tool_files(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(tool): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_host_admin(&authed)?;
    let tool = pdm_db::ToolKey::parse(&tool)
        .ok_or_else(|| AppError(PdmError::BadRequest("unknown tool".into())))?;
    let dest = tool_install_dir(tool).ok_or_else(|| {
        AppError(PdmError::BadRequest(
            "no install directory for this tool on this server (PDM_PORTAL_DIR)".into(),
        ))
    })?;
    let mut removed = Vec::new();
    let result = match tool {
        pdm_db::ToolKey::CadCli | pdm_db::ToolKey::Dutchman => {
            // The binary, its info file, and (for the CLI) its alias.
            let mut targets = vec![dest.clone(), pdm_update::tool_info_path(&dest)];
            if tool == pdm_db::ToolKey::CadCli {
                targets.push(dest.parent().unwrap_or(&dest).join("solvecraft-cli"));
            }
            for path in targets {
                if path.exists() {
                    match std::fs::remove_file(&path) {
                        Ok(()) => removed.push(path.to_string_lossy().into_owned()),
                        Err(e) => {
                            return Err(AppError(PdmError::Internal(format!(
                                "remove {}: {e}",
                                path.to_string_lossy()
                            ))));
                        }
                    }
                }
            }
            Ok(())
        }
        pdm_db::ToolKey::SolidcraftWeb | pdm_db::ToolKey::Pdfcraft | pdm_db::ToolKey::Cadcraft => {
            if dest.is_dir() {
                match std::fs::remove_dir_all(&dest) {
                    Ok(()) => {
                        removed.push(dest.to_string_lossy().into_owned());
                        Ok(())
                    }
                    Err(e) => Err(AppError(PdmError::Internal(format!(
                        "remove {}: {e}",
                        dest.to_string_lossy()
                    )))),
                }
            } else {
                Ok(())
            }
        }
    };
    result?;
    // The removal turns the tool off: with the files gone the hourly loop
    // would otherwise reinstall it at the next check, and the confirm dialog
    // promises the tool stays off until it is installed again.
    let mut setting = pdm_db::host_tool_setting(&state.pool, tool).await?;
    setting.enabled = false;
    pdm_db::set_host_tool_setting(&state.pool, tool, &setting).await?;
    pdm_db::record_audit(
        &state.pool,
        authed.org_id,
        Some(user.id),
        "",
        "host.tool_files_removed",
        "server",
        None,
        Some(serde_json::json!({
            "tool": tool.api_name(),
            "removed": removed,
            "enabled": false,
        })),
    )
    .await?;
    Ok(serde_json::json!({
        "ok": true,
        "tool": tool.api_name(),
        "removed": removed,
        "enabled": false,
    })
    .into())
}

/// POST /settings/solidcraft-web/update — download the web build the settings
/// name onto this host now (host admin).
pub async fn update_solidcraft_web(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_host_admin(&authed)?;
    let dir = solidcraft_web_dir().ok_or_else(|| {
        AppError(PdmError::BadRequest(
            "no SolidCraft web build directory on this server (PDM_PORTAL_DIR)".into(),
        ))
    })?;
    let setting =
        pdm_db::host_tool_setting(&state.pool, pdm_db::ToolKey::SolidcraftWeb).await?;
    refuse_tool_off(pdm_db::ToolKey::SolidcraftWeb, &setting)?;
    let repo = tool_repo_in_effect(pdm_db::ToolKey::SolidcraftWeb, &setting);
    let version = tool_version_in_effect(pdm_db::ToolKey::SolidcraftWeb, &setting);
    let tag = pdm_update::apply_solidcraft_web_for(&dir, &repo, &version)
        .await
        .map_err(|e| AppError(PdmError::Internal(e.to_string())))?;
    Ok(serde_json::json!({ "ok": true, "installed": tag, "dir": dir.to_string_lossy() }).into())
}

/// GET /integrations/onshape/config — what a CAD user needs to one-click send (no secrets).
pub async fn onshape_config(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let settings = crate::onshape::OnshapeSettings::from_json(
        &pdm_db::get_onshape_settings(&state.pool, org).await?,
    );
    Ok(serde_json::json!({
      "configured": settings.configured(),
      "default_project_id": settings.default_project_id,
      "app_url": "/static/onshape.html",
      "build": version_info().get("build").cloned().unwrap_or(serde_json::Value::Null),
    })
    .into())
}

pub async fn onshape_preview(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Query(q): Query<crate::onshape::PreviewQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_user(&authed)?;
    Ok(crate::onshape::preview(&state, require_org(&authed), &q)
        .await?
        .into())
}

/// GET /integrations/onshape/picker — the document's tabs + Part Studio bodies.
pub async fn onshape_picker(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Query(q): Query<OnshapePickerQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _user = require_user(&authed)?;
    let org = require_org(&authed);
    let result = crate::onshape::picker(&state, org, &q.document_id, &q.workspace_id).await?;
    Ok(result.into())
}

#[derive(Deserialize)]
pub struct OnshapePickerQuery {
    pub document_id: String,
    pub workspace_id: String,
}

/// GET /integrations/onshape/lookup — the PDM item already tied to this Onshape tab.
pub async fn onshape_lookup(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Query(q): Query<OnshapeLookupQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let item = pdm_db::find_item_by_onshape(
        &state.pool,
        org,
        &q.document_id,
        &q.element_id,
        q.part_id.as_deref(),
    )
    .await?;
    Ok(serde_json::json!({ "item": item }).into())
}

#[derive(Deserialize)]
pub struct OnshapeLookupQuery {
    pub document_id: String,
    pub element_id: String,
    pub part_id: Option<String>,
}

/// PUT /settings/gpu-policy — set the server-wide preview renderer policy (host admin; the
/// renderer runs on the shared worker). `auto` | `hardware` | `software` | `cpu`.
pub async fn put_gpu_policy(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<GpuPolicyReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_host_admin(&authed)?;
    let gpu_policy = pdm_db::set_gpu_policy(&state.pool, &body.gpu_policy).await?;
    Ok(serde_json::json!({ "gpu_policy": gpu_policy }).into())
}

#[derive(Deserialize)]
pub struct WorkerLimitsReq {
    pub max_tasks: i32,
    pub cpu_cores: i32,
}

fn worker_limits_json(limits: pdm_db::WorkerLimits) -> serde_json::Value {
    let cpu_count = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    serde_json::json!({
        "max_tasks": limits.max_tasks,
        "cpu_cores": limits.cpu_cores,
        "cpu_count": cpu_count,
        "saved": limits.max_tasks.is_some(),
    })
}

/// GET /settings/worker-limits — how many background tasks may run at once, and
/// how many CPU cores each one may use. Unset fields are null until a host
/// admin saves them (the worker then keeps `PDM_WORKER_CONCURRENCY`).
pub async fn get_worker_limits(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_org(&authed);
    let limits = pdm_db::get_worker_limits(&state.pool).await?;
    Ok(worker_limits_json(limits).into())
}

/// PUT /settings/worker-limits — host admin. The worker reads this on its next
/// poll. `cpu_cores` of 0 means every core. Tasks past `max_tasks` stay queued.
pub async fn put_worker_limits(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<WorkerLimitsReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_host_admin(&authed)?;
    let limits = pdm_db::set_worker_limits(&state.pool, body.max_tasks, body.cpu_cores).await?;
    Ok(worker_limits_json(limits).into())
}

/// DELETE /settings/part-number-prefixes/{category} — remove a prefix (admin).
pub async fn delete_part_number_prefix(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(category): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_admin(&authed)?;
    let org = require_org(&authed);
    let deleted = pdm_db::delete_part_number_prefix(&state.pool, org, &category).await?;
    Ok(serde_json::json!({ "deleted": deleted }).into())
}

// ── Projects ────────────────────────────────────────────────────────────

/// GET /projects — archived projects are hidden unless `?include_archived=true`.
pub async fn list_projects(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Query(q): Query<ListQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let projects =
        pdm_db::list_projects(&state.pool, org, include_archived_flag(q.include_archived)).await?;
    let mut by_project: std::collections::HashMap<Uuid, Vec<pdm_core::ProjectExternalId>> =
        std::collections::HashMap::new();
    for id in pdm_db::list_org_external_ids(&state.pool, org).await? {
        by_project.entry(id.project_id).or_default().push(id);
    }
    let no_ids: &[pdm_core::ProjectExternalId] = &[];
    let projects: Vec<serde_json::Value> = projects
        .iter()
        .map(|p| project_json(p, by_project.get(&p.id).map_or(no_ids, Vec::as_slice)))
        .collect();
    Ok(serde_json::json!({ "projects": projects }).into())
}

/// GET /projects/{project_id}: one project of the caller's organization, with its external IDs.
/// 404 for an unknown project or another organization's.
pub async fn get_project_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(project_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let project = pdm_db::get_project(&state.pool, project_id, org)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("project {project_id}"))))?;
    let ids = pdm_db::list_project_external_ids(&state.pool, org, project_id).await?;
    Ok(serde_json::json!({ "project": project_json(&project, &ids) }).into())
}

/// Query for `GET /projects/lookup`: the system and the ID that the system uses for the project.
#[derive(Deserialize)]
pub struct LookupProjectQuery {
    pub system: Option<String>,
    pub external_id: Option<String>,
}

/// GET /projects/lookup?system=&external_id= finds the project that an outside system knows by
/// its ID. 400 when either value is missing or blank, 404 when no project of the organization has
/// that ID.
pub async fn lookup_project(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Query(q): Query<LookupProjectQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let (Some(system), Some(external_id)) = (
        q.system.as_deref().map(str::trim).filter(|s| !s.is_empty()),
        q.external_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) else {
        return Err(AppError(PdmError::BadRequest(
            "system and external_id are required".to_string(),
        )));
    };
    let system = pdm_core::normalize_external_system(system)?;
    let external_id = pdm_core::normalize_external_id(external_id)?;
    let project = pdm_db::find_project_by_external_id(&state.pool, org, &system, &external_id)
        .await?
        .ok_or_else(|| {
            AppError(PdmError::NotFound(format!(
                "no project has the {system} ID {external_id}"
            )))
        })?;
    let ids = pdm_db::list_project_external_ids(&state.pool, org, project.id).await?;
    Ok(serde_json::json!({ "project": project_json(&project, &ids) }).into())
}

/// Body for `PUT /projects/{project_id}/external-ids/{system}`.
#[derive(Deserialize)]
pub struct SetExternalIdReq {
    pub external_id: String,
}

/// PUT /projects/{project_id}/external-ids/{system} sets the project's ID for an outside system,
/// replacing the ID it had for that system. Editor role. 409 when another project of the
/// organization already has the same system and ID.
pub async fn set_external_id(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path((project_id, system)): Path<(Uuid, String)>,
    Json(body): Json<SetExternalIdReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, "editor")?.clone();
    let system = pdm_core::normalize_external_system(&system)?;
    let external_id = pdm_core::normalize_external_id(&body.external_id)?;
    let project = pdm_db::get_project(&state.pool, project_id, org)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("project {project_id}"))))?;
    let previous = pdm_db::set_project_external_id(
        &state.pool,
        org,
        project_id,
        &system,
        &external_id,
        Some(user.id),
    )
    .await?;
    if previous.as_deref() != Some(external_id.as_str()) {
        pdm_db::record_audit(
            &state.pool,
            org,
            Some(user.id),
            "",
            "project.external_id_set",
            "project",
            Some(project_id),
            Some(serde_json::json!({
                "system": system,
                "external_id": external_id,
                "previous": previous,
            })),
        )
        .await?;
    }
    let ids = pdm_db::list_project_external_ids(&state.pool, org, project_id).await?;
    Ok(serde_json::json!({ "project": project_json(&project, &ids) }).into())
}

/// DELETE /projects/{project_id}/external-ids/{system} removes the project's ID for an outside
/// system. Editor role. 404 when the project has no ID for that system.
pub async fn remove_external_id(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path((project_id, system)): Path<(Uuid, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, "editor")?.clone();
    let system = pdm_core::normalize_external_system(&system)?;
    let project = pdm_db::get_project(&state.pool, project_id, org)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("project {project_id}"))))?;
    let removed = pdm_db::remove_project_external_id(&state.pool, org, project_id, &system).await?;
    let Some(external_id) = removed else {
        return Err(AppError(PdmError::NotFound(format!(
            "this project has no {system} ID"
        ))));
    };
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "project.external_id_removed",
        "project",
        Some(project_id),
        Some(serde_json::json!({
            "system": system,
            "external_id": external_id,
        })),
    )
    .await?;
    let ids = pdm_db::list_project_external_ids(&state.pool, org, project_id).await?;
    Ok(serde_json::json!({ "project": project_json(&project, &ids) }).into())
}

/// GET /projects/item-counts: the item count of every project of the caller's
/// organization in one answer, archived items included:
/// `{"item_counts": {"<project id>": n}}`. A project with no items has 0.
pub async fn list_project_item_counts(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let counts: serde_json::Map<String, serde_json::Value> =
        pdm_db::project_item_counts(&state.pool, org)
            .await?
            .into_iter()
            .map(|(id, n)| (id.to_string(), serde_json::json!(n)))
            .collect();
    Ok(serde_json::json!({ "item_counts": counts }).into())
}

/// PATCH /projects/{project_id}/archive — soft-delete (archive) a project.
pub async fn archive_project(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(project_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, "editor")?.clone();
    let project = pdm_db::archive_project(&state.pool, org, project_id).await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "project.archived",
        "project",
        Some(project_id),
        Some(serde_json::json!({ "name": project.name })),
    )
    .await?;
    Ok(serde_json::json!({ "project": project }).into())
}

/// PATCH /projects/{project_id}/unarchive — undo a soft-delete.
pub async fn unarchive_project(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(project_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, "editor")?.clone();
    let project = pdm_db::unarchive_project(&state.pool, org, project_id).await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "project.unarchived",
        "project",
        Some(project_id),
        Some(serde_json::json!({ "name": project.name })),
    )
    .await?;
    Ok(serde_json::json!({ "project": project }).into())
}

/// DELETE /projects/{project_id} — hard-delete a project (cascades to items).
#[derive(Deserialize)]
pub struct FolderSyncLinkReq {
    pub folder_id: String,
}

pub async fn get_folder_sync(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(project): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_user(&authed)?;
    let org = require_org(&authed);
    pdm_db::get_project(&state.pool, project, org)
        .await?
        .ok_or_else(|| PdmError::NotFound("Project not found".into()))?;
    let settings = crate::onshape::OnshapeSettings::from_json(
        &pdm_db::get_onshape_settings(&state.pool, org).await?,
    );
    let row: Option<(String, String, String, bool, serde_json::Value)> = sqlx::query_as("SELECT folder_id, folder_name, status, cancel_requested, result FROM onshape_folder_sync WHERE project_id=$1 AND org_id=$2")
        .bind(project).bind(org).fetch_optional(&state.pool).await.map_err(PdmError::Db)?;
    Ok(serde_json::json!({"enabled": settings.folder_sync_enabled, "link": row.map(|(folder_id,folder_name,status,cancel_requested,result)| serde_json::json!({"folder_id":folder_id,"folder_name":folder_name,"status":status,"cancel_requested":cancel_requested,"result":result}))}).into())
}

pub async fn put_folder_sync(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(project): Path<Uuid>,
    Json(body): Json<FolderSyncLinkReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "editor")?;
    let org = require_org(&authed);
    pdm_db::get_project(&state.pool, project, org)
        .await?
        .ok_or_else(|| PdmError::NotFound("Project not found".into()))?;
    let settings = crate::onshape::OnshapeSettings::from_json(
        &pdm_db::get_onshape_settings(&state.pool, org).await?,
    );
    if !settings.folder_sync_enabled {
        return Err(
            PdmError::BadRequest("Enable Onshape folder sync in Settings first".into()).into(),
        );
    }
    let folder = body.folder_id.trim();
    let name = crate::onshape::folder_name(&settings, folder).await?;
    let changed = sqlx::query("INSERT INTO onshape_folder_sync(project_id,org_id,folder_id,folder_name) VALUES($1,$2,$3,$4) ON CONFLICT(project_id) DO UPDATE SET folder_id=EXCLUDED.folder_id, folder_name=EXCLUDED.folder_name,status='idle',cancel_requested=false,result='{}'::jsonb,updated_at=now() WHERE onshape_folder_sync.status <> 'running'")
        .bind(project).bind(org).bind(folder).bind(&name).execute(&state.pool).await.map_err(PdmError::Db)?;
    if changed.rows_affected() == 0 {
        return Err(PdmError::BadRequest("Wait for the current sync to finish".into()).into());
    }
    Ok(serde_json::json!({"folder_id":folder,"folder_name":name}).into())
}

pub async fn start_folder_sync(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(project): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "editor")?.id;
    let org = require_org(&authed);
    let settings = crate::onshape::OnshapeSettings::from_json(
        &pdm_db::get_onshape_settings(&state.pool, org).await?,
    );
    if !settings.folder_sync_enabled {
        return Err(PdmError::BadRequest("Onshape folder sync is disabled".into()).into());
    }
    let mut tx = state.pool.begin().await.map_err(PdmError::Db)?;
    let folder: Option<(String, String)> = sqlx::query_as(
        "UPDATE onshape_folder_sync SET status='running', cancel_requested=false, result='{}'::jsonb, updated_at=now()
         WHERE project_id=$1 AND org_id=$2 AND status <> 'running'
         RETURNING folder_id, folder_name",
    )
    .bind(project)
    .bind(org)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    let (folder, name) = folder.ok_or_else(|| {
        PdmError::BadRequest("Link a folder first, or wait for the current sync".into())
    })?;
    let job_id: Uuid = sqlx::query_scalar(
        "INSERT INTO jobs (org_id, kind, payload, status, attempts, max_attempts, progress_note)
         VALUES ($1, 'onshape.folder-sync', $2, 'running', 1, 1, 'Listing Onshape documents')
         RETURNING id",
    )
    .bind(org)
    .bind(serde_json::json!({"project_id": project, "name": name}))
    .fetch_one(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    tx.commit().await.map_err(PdmError::Db)?;

    tokio::spawn(async move {
        let outcome = crate::onshape::sync_folder(&state, org, user, project, &folder, job_id).await;
        let (status, result, note, error) = match outcome {
            // An ended sync stops between documents; what was imported stands.
            Ok(summary) if summary.ended => (
                "cancelled",
                serde_json::json!(summary),
                "Ended".to_string(),
                String::new(),
            ),
            Ok(summary) => (
                if summary.error.is_some() { "failed" } else { "completed" },
                serde_json::json!(summary),
                format!(
                    "Imported or updated {} from {} documents · {} conflicts · {} errors",
                    summary.imported,
                    summary.documents,
                    summary.conflicts.len(),
                    summary.errors.len(),
                ),
                summary.error.unwrap_or_default(),
            ),
            Err(e) => (
                "failed",
                serde_json::json!({"error": e.to_string()}),
                String::new(),
                e.to_string(),
            ),
        };
        if let Err(e) = sqlx::query(
            "WITH updated_link AS (
                 UPDATE onshape_folder_sync SET status=$1, cancel_requested=false, result=$2, updated_at=now()
                 WHERE project_id=$3 AND org_id=$4
             )
             UPDATE jobs SET status=CASE WHEN $1='completed' THEN 'done'
                                         WHEN $1='cancelled' THEN 'cancelled' ELSE 'failed' END,
                 cancel_requested=false,
                 progress=CASE WHEN $1='completed' THEN 100 WHEN $1='cancelled' THEN NULL ELSE progress END,
                 progress_note=CASE WHEN $5 <> '' THEN $5 ELSE progress_note END,
                 last_error=$6, updated_at=now()
             WHERE id=$7",
        )
        .bind(status)
        .bind(result)
        .bind(project)
        .bind(org)
        .bind(note)
        .bind(error)
        .bind(job_id)
        .execute(&state.pool)
        .await
        {
            tracing::error!(%job_id, "Onshape sync status: {e}");
        }
    });
    Ok(serde_json::json!({"status":"running", "job_id":job_id}).into())
}

/// POST /projects/{project_id}/onshape-folder/sync/end — end a running folder
/// sync. The sync stops between documents; what is imported so far stands.
pub async fn end_folder_sync(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(project): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "editor")?;
    let org = require_org(&authed);
    let n = sqlx::query("UPDATE onshape_folder_sync SET cancel_requested=true,updated_at=now() WHERE project_id=$1 AND org_id=$2 AND status='running' AND cancel_requested=false")
        .bind(project).bind(org).execute(&state.pool).await.map_err(PdmError::Db)?
        .rows_affected();
    if n > 0 {
        // The sync's job shows that it is ending, as an End from the job list does.
        sqlx::query("UPDATE jobs SET cancel_requested=true, progress_note='Ending…', updated_at=now() WHERE org_id=$1 AND kind='onshape.folder-sync' AND status='running' AND payload->>'project_id'=$2::text")
            .bind(org).bind(project).execute(&state.pool).await.map_err(PdmError::Db)?;
    }
    if n == 0 {
        let status: Option<String> = sqlx::query_scalar("SELECT status FROM onshape_folder_sync WHERE project_id=$1 AND org_id=$2")
            .bind(project).bind(org).fetch_optional(&state.pool).await.map_err(PdmError::Db)?;
        return Err(match status {
            None => PdmError::NotFound("No Onshape folder is linked".into()).into(),
            Some(s) => PdmError::Conflict(format!("the sync is {s} — only a running sync can be ended")).into(),
        });
    }
    Ok(serde_json::json!({"status":"ending"}).into())
}

/// DELETE /projects/{project_id} — hard-delete a project (cascades to items).
pub async fn delete_project(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(project_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, state.hard_delete_role)?.clone();
    let project = pdm_db::delete_project(&state.pool, org, project_id).await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "project.deleted",
        "project",
        Some(project_id),
        Some(serde_json::json!({ "name": project.name })),
    )
    .await?;
    Ok(serde_json::json!({ "ok": true, "project_id": project_id }).into())
}

/// GET /projects/{project_id}/cover — the project's cover image.
///
/// Separate from `GET /projects` so the project list stays a list of names. A stored
/// image that is still large, or not a JPEG, is fitted to the card once and saved back.
pub async fn download_project_cover(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(project_id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let org = require_org(&authed);
    let stored = pdm_db::project_image_data(&state.pool, org, project_id).await?;
    let Some(stored) = stored else {
        return Err(AppError(PdmError::NotFound(format!(
            "project {project_id}"
        ))));
    };
    let Some(mut data) = stored.filter(|s| !s.is_empty()) else {
        return Err(AppError(PdmError::NotFound(
            "this project has no cover image".into(),
        )));
    };
    if crate::project_image::should_refit(&data) {
        match crate::project_image::fit_project_image(&data) {
            Ok(fitted) => {
                if fitted != data {
                    if let Err(e) =
                        pdm_db::set_project_image(&state.pool, org, project_id, &fitted).await
                    {
                        tracing::warn!("could not store the fitted cover for {project_id}: {e}");
                    }
                    data = fitted;
                }
            }
            Err(e) => {
                tracing::warn!("could not fit the stored cover for {project_id}: {e}");
            }
        }
    }
    let (mime, bytes) = crate::project_image::decode_stored_cover(&data)?;
    crate::project_image::cover_response(&headers, mime, bytes)
}

/// PATCH /projects/{project_id} — rename, description, cover image.
/// A cover is fitted to the project card before it is stored.
pub async fn update_project(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(project_id): Path<Uuid>,
    Json(body): Json<UpdateProjectReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, "editor")?.clone();
    // Only a new name is checked, so a project with an old name that breaks a rule can still be saved.
    let current = pdm_db::get_project(&state.pool, project_id, org).await?;
    if current.as_ref().is_none_or(|p| p.name != body.name) {
        pdm_core::check_name("Project", &body.name)?;
    }
    let desc = body.description.unwrap_or_default();
    let image = match body.image_data.as_deref() {
        None => None,
        Some("") => Some(String::new()),
        Some(raw) => Some(crate::project_image::fit_project_image(raw)?),
    };
    let project = pdm_db::update_project(
        &state.pool,
        org,
        project_id,
        &body.name,
        &desc,
        image.as_deref(),
    )
    .await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "project.updated",
        "project",
        Some(project_id),
        Some(serde_json::json!({ "name": project.name })),
    )
    .await?;
    let ids = pdm_db::list_project_external_ids(&state.pool, org, project_id).await?;
    Ok(serde_json::json!({ "project": project_json(&project, &ids) }).into())
}

/// PUT /projects/{project_id}/main-assembly — designate (or clear, with a
/// `null` item) the project's main assembly: the root item the BOM is built off
/// and the source of the project's cover image.
pub async fn set_main_assembly(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(project_id): Path<Uuid>,
    Json(body): Json<SetMainAssemblyReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, "editor")?.clone();
    let project = pdm_db::set_main_assembly(&state.pool, org, project_id, body.item_id).await?;
    let action = if body.item_id.is_some() {
        "project.main_assembly_set"
    } else {
        "project.main_assembly_cleared"
    };
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        action,
        "project",
        Some(project_id),
        Some(serde_json::json!({
            "project": project.name,
            "item_id": body.item_id,
        })),
    )
    .await?;
    let ids = pdm_db::list_project_external_ids(&state.pool, org, project_id).await?;
    Ok(serde_json::json!({ "project": project_json(&project, &ids) }).into())
}

/// POST /projects creates a project. With `external_ids`, a retry with an ID that already names a
/// project returns that project with `created: false` and changes nothing. Editor role.
pub async fn create_project(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<CreateProjectReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "editor")?.clone();
    let org = require_org(&authed);
    pdm_core::check_name("Project", &body.name)?;
    let desc = body.description.unwrap_or_default();
    let ids = match &body.external_ids {
        Some(map) if !map.is_empty() => normalize_external_ids(map)?,
        _ => Vec::new(),
    };
    let (project, created) = if ids.is_empty() {
        (
            pdm_db::create_project(&state.pool, org, &body.name, &desc).await?,
            true,
        )
    } else {
        pdm_db::create_project_with_external_ids(
            &state.pool,
            org,
            &body.name,
            &desc,
            &ids,
            Some(user.id),
        )
        .await?
    };
    if created {
        let detail_ids: serde_json::Map<String, serde_json::Value> = ids
            .iter()
            .map(|(system, id)| (system.clone(), serde_json::Value::String(id.clone())))
            .collect();
        pdm_db::record_audit(
            &state.pool,
            org,
            Some(user.id),
            "",
            "project.created",
            "project",
            Some(project.id),
            Some(serde_json::json!({
                "name": project.name,
                "external_ids": detail_ids,
            })),
        )
        .await?;
    }
    let project_ids = pdm_db::list_project_external_ids(&state.pool, org, project.id).await?;
    Ok(serde_json::json!({
        "project": project_json(&project, &project_ids),
        "created": created,
    })
    .into())
}

/// Query for `GET /projects/{project_id}/jobs`.
#[derive(Deserialize)]
pub struct ProjectJobsQuery {
    pub limit: Option<i64>,
}

/// GET /projects/{project_id}/releases lists the latest released revision of each item of the
/// project. `?include_archived=true` adds archived items. 404 for another organization's project.
pub async fn list_project_releases_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(project_id): Path<Uuid>,
    Query(q): Query<ListQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    if pdm_db::get_project(&state.pool, project_id, org)
        .await?
        .is_none()
    {
        return Err(AppError(PdmError::NotFound(format!(
            "project {project_id}"
        ))));
    }
    let rows = pdm_db::list_project_releases(
        &state.pool,
        org,
        project_id,
        include_archived_flag(q.include_archived),
    )
    .await?;
    let releases: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            serde_json::json!({
                "item": {
                    "id": r.item_id,
                    "part_number": r.part_number,
                    "description": r.description,
                    "lifecycle_state": r.lifecycle_state,
                    "archived_at": r.archived_at,
                },
                "revision": {
                    "id": r.revision_id,
                    "label": r.label,
                    "released_at": r.released_at,
                    "release_note": r.release_note,
                    "released_by": r.released_by,
                    "released_by_name": r.released_by_name,
                },
                "version": {
                    "id": r.version_id,
                    "seq": r.version_seq,
                    "version": r.version,
                    "revision": r.revision,
                },
                "file": {
                    "filename": r.filename,
                    "mime_type": r.mime_type,
                    "size_bytes": r.size_bytes,
                    "sha256": r.sha256,
                },
                "download_url": format!("/versions/{}/blob", r.version_id),
            })
        })
        .collect();
    Ok(serde_json::json!({ "releases": releases }).into())
}

/// GET /projects/{project_id}/jobs lists the production jobs, print jobs and laser nests of the
/// project, newest first across kinds. `?limit=` caps each kind (default 200, clamped to 1 to
/// 200). `counts` holds the number of jobs per kind and status. 404 for another organization's
/// project.
pub async fn list_project_jobs_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(project_id): Path<Uuid>,
    Query(q): Query<ProjectJobsQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let limit = q.limit.unwrap_or(200).clamp(1, 200);
    if pdm_db::get_project(&state.pool, project_id, org)
        .await?
        .is_none()
    {
        return Err(AppError(PdmError::NotFound(format!(
            "project {project_id}"
        ))));
    }
    let mut jobs = pdm_db::list_project_jobs(&state.pool, org, project_id, limit).await?;
    jobs.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    let mut counts: serde_json::Map<String, serde_json::Value> =
        ["production_job", "print_job", "laser_nest"]
            .iter()
            .map(|kind| (kind.to_string(), serde_json::json!({})))
            .collect();
    for (kind, status, n) in pdm_db::count_project_jobs(&state.pool, org, project_id).await? {
        let by_kind = counts.entry(kind).or_insert_with(|| serde_json::json!({}));
        if let serde_json::Value::Object(by_status) = by_kind {
            by_status.insert(status, serde_json::json!(n));
        }
    }
    Ok(serde_json::json!({ "jobs": jobs, "counts": counts, "limit": limit }).into())
}

// ── Items ───────────────────────────────────────────────────────────────

/// POST /projects/{project_id}/items
pub async fn create_item(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(project_id): Path<Uuid>,
    Json(body): Json<CreateItemReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, "editor")?.clone();
    // Without this, a missing project id was a 500, and another organization's project id made an
    // item in this organization pointing at it.
    require_project_and_folder(&state, org, project_id, body.folder_id).await?;
    let classification = body.classification.unwrap_or_else(|| "BE".to_string());

    // Resolve the configured part-number prefix for this category. If the org
    // hasn't defined one, fall back to the classification itself (backward
    // compatible with pre-config items like "BE", "ASM", "MFG").
    let prefixes = pdm_db::list_part_number_prefixes(&state.pool, org).await?;
    let prefix = pdm_core::prefix_for_category(&prefixes, &classification);

    let part_number = if let Some(pn) = &body.part_number {
        pn.clone()
    } else {
        let seq = pdm_db::next_part_number(&state.pool, org, &prefix).await?;
        pdm_core::generate_part_number(&prefix, seq)
    };

    let desc = body.description.unwrap_or_default();
    let item = pdm_db::create_item(
        &state.pool,
        org,
        project_id,
        body.folder_id,
        &part_number,
        &desc,
        &classification,
        Some(user.id),
    )
    .await?;

    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "item.created",
        "item",
        Some(item.id),
        Some(serde_json::json!({ "part_number": item.part_number })),
    )
    .await?;

    Ok(serde_json::json!({ "item": item }).into())
}

// ── Folders ─────────────────────────────────────────────────────────────

/// GET /paths/problems: the projects, folders and items of the caller's organization that have no
/// name key (see migration 0051), with the reason. Admin only. An admin renames each one.
pub async fn list_name_problems(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_admin(&authed)?;
    let org = require_org(&authed);
    let rows = pdm_db::list_name_problems(&state.pool, org).await?;
    let projects: Vec<serde_json::Value> = rows
        .projects
        .iter()
        .map(|p| {
            let reason = pdm_core::name_problem(&p.name).unwrap_or(CASE_CLASH_REASON);
            serde_json::json!({ "id": p.id, "name": p.name, "reason": reason })
        })
        .collect();
    let folders: Vec<serde_json::Value> = rows
        .folders
        .iter()
        .map(|f| {
            let reason = pdm_core::name_problem(&f.name).unwrap_or(CASE_CLASH_REASON);
            serde_json::json!({
                "id": f.id,
                "name": f.name,
                "project_id": f.project_id,
                "parent_id": f.parent_id,
                "reason": reason,
            })
        })
        .collect();
    let items: Vec<serde_json::Value> = rows
        .items
        .iter()
        .map(|i| {
            let file_name = i.file_name.as_deref().unwrap_or("");
            let reason = if let Some(problem) = pdm_core::name_problem(file_name) {
                problem
            } else if i.folder_beside {
                "A folder with this name is beside it."
            } else {
                CASE_CLASH_REASON
            };
            serde_json::json!({
                "id": i.id,
                "file_name": i.file_name,
                "project_id": i.project_id,
                "folder_id": i.folder_id,
                "reason": reason,
            })
        })
        .collect();
    Ok(serde_json::json!({ "projects": projects, "folders": folders, "items": items }).into())
}

/// The reason for a name with no key that is a good name: another name in the same place differs
/// only by case.
const CASE_CLASH_REASON: &str = "Another name in this place differs only by case.";

/// GET /projects/{project_id}/folders
pub async fn list_folders(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(project_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let folders = pdm_db::list_folders(&state.pool, org, project_id).await?;
    Ok(serde_json::json!({ "folders": folders }).into())
}

/// POST /projects/{project_id}/folders
pub async fn create_folder(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(project_id): Path<Uuid>,
    Json(body): Json<CreateFolderReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, "editor")?.clone();
    pdm_core::check_name("Folder", &body.name)?;
    require_project_and_folder(&state, org, project_id, body.parent_id).await?;
    let folder =
        pdm_db::create_folder(&state.pool, org, project_id, body.parent_id, &body.name).await?;

    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "folder.created",
        "folder",
        Some(folder.id),
        Some(serde_json::json!({ "name": folder.name })),
    )
    .await?;

    Ok(serde_json::json!({ "folder": folder }).into())
}

/// GET /items/{item_id}
pub async fn get_item(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    Ok(Json(item_answer(&state, org, item_id).await?))
}

/// The answer of `GET /items/{item_id}`: the item, its path (or null), its file, its lock, its
/// versions and the head version. `GET /items/by-path` adds to it, so both share this code.
async fn item_answer(state: &AppState, org: Uuid, item_id: Uuid) -> Result<serde_json::Value, AppError> {
    let item = pdm_db::get_item_summary(&state.pool, item_id, org)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("item {item_id}"))))?;
    let path = pdm_db::item_path(&state.pool, org, item_id).await?;
    let file = pdm_db::get_file(&state.pool, item_id).await?;
    let lock = pdm_db::get_lock(&state.pool, item_id).await?;
    // The live lease with its holder, or null. Staff of any role see it.
    let lease = pdm_db::get_lease_holder(&state.pool, item_id).await?.as_ref().map(lease_json);
    let versions = match &file {
        Some(f) => pdm_db::list_version_details(&state.pool, f.id).await?,
        None => vec![],
    };
    let head_version = versions.first().cloned();

    Ok(serde_json::json!({
        "item": item,
        "path": path,
        "file": file,
        "lock": lock,
        "lease": lease,
        "versions": versions,
        "head_version": head_version,
    }))
}

/// GET /projects/{project_id}/items — paginated, server-side filtered item
/// list for a project. Archvied items are hidden unless `?include_archived=true`.
pub async fn list_items(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(project_id): Path<Uuid>,
    Query(q): Query<ListParams>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let (page, limit) = pdm_db::pagination(q.page, q.limit);
    let p = pdm_db::list_items_paginated(
        &state.pool,
        org,
        Some(project_id),
        include_archived_flag(q.include_archived),
        q.classification.as_deref(),
        q.state.as_deref(),
        q.kind.as_deref(),
        q.owner,
        q.folder,
        q.q.as_deref(),
        q.sheet_metal,
        q.sort.as_deref(),
        q.dir.as_deref(),
        &pdm_db::SearchFilters::default(),
        page,
        limit,
    )
    .await?;
    Ok(serde_json::json!({
        "items": p.items,
        "page": p.page,
        "limit": p.limit,
        "total": p.total,
        "has_more": p.has_more,
    })
    .into())
}

/// GET /items — org-wide item list with the same pagination and filters as
/// `GET /projects/{id}/items`, replacing the per-project fan-out.
pub async fn list_items_org(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Query(q): Query<ListParams>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let (page, limit) = pdm_db::pagination(q.page, q.limit);
    let p = pdm_db::list_items_paginated(
        &state.pool,
        org,
        None,
        include_archived_flag(q.include_archived),
        q.classification.as_deref(),
        q.state.as_deref(),
        q.kind.as_deref(),
        q.owner,
        q.folder,
        q.q.as_deref(),
        q.sheet_metal,
        q.sort.as_deref(),
        q.dir.as_deref(),
        &pdm_db::SearchFilters::default(),
        page,
        limit,
    )
    .await?;
    Ok(serde_json::json!({
        "items": p.items,
        "page": p.page,
        "limit": p.limit,
        "total": p.total,
        "has_more": p.has_more,
    })
    .into())
}

#[derive(Deserialize)]
pub struct ItemLookupQuery {
    pub ids: String,
}

/// The most ids one `GET /items/lookup` takes (about 3.7 KB of query string).
const ITEM_LOOKUP_MAX: usize = 100;

/// GET /items/lookup?ids=id1,id2,…: the summaries of up to 100 items of the
/// caller's organization by id, archived items included, so a page that shows
/// items from several lists can name them without paging the item list. Ids that
/// name no item of this organization are left out of the answer.
pub async fn lookup_items(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Query(q): Query<ItemLookupQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let mut ids: Vec<Uuid> = q
        .ids
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::parse)
        .collect::<Result<_, _>>()
        .map_err(|_| {
            AppError(PdmError::BadRequest(
                "ids must be comma-separated UUIDs".into(),
            ))
        })?;
    ids.sort_unstable();
    ids.dedup();
    if ids.len() > ITEM_LOOKUP_MAX {
        return Err(AppError(PdmError::BadRequest(format!(
            "ask for at most {ITEM_LOOKUP_MAX} ids at a time"
        ))));
    }
    let items = pdm_db::items_by_ids(&state.pool, org, &ids).await?;
    Ok(serde_json::json!({ "items": items }).into())
}

/// GET /items/by-path?path=Project/folder/file
#[derive(Deserialize)]
pub struct ByPathQuery {
    pub path: String,
}

/// POST /items/by-path
#[derive(Deserialize)]
pub struct AddByPathReq {
    /// `Project/folder/.../file`. Missing folders are made. The project must exist.
    pub path: String,
    /// Without one, the server numbers the item as `POST /projects/{id}/items` does.
    pub part_number: Option<String>,
    pub description: Option<String>,
    pub classification: Option<String>,
    pub mime_type: Option<String>,
}

/// GET /items/paths?offset=0&limit=500
#[derive(Deserialize)]
pub struct ItemPathsQuery {
    pub offset: Option<i64>,
    pub limit: Option<i64>,
}

/// The item's answer for a path: the `GET /items/{id}` answer, with its `path`, plus `head_blob`
/// (the head version's SHA-256 and size, or null when the item has no version).
async fn item_with_blob(state: &AppState, org: Uuid, item_id: Uuid) -> Result<Json<serde_json::Value>, AppError> {
    let mut body = item_answer(state, org, item_id).await?;
    let head_blob = body["head_version"]
        .as_object()
        .map(|v| serde_json::json!({ "sha256": v["sha256"], "size_bytes": v["size_bytes"] }));
    body["head_blob"] = serde_json::json!(head_blob);
    Ok(Json(body))
}

/// GET /items/by-path?path=Project/folder/file: the item at a project path. Names compare without
/// case, and the answer's `path` has them as stored. 404 `no_project` when no project has the
/// first name, and 404 `no_item` when a folder or the item is missing.
pub async fn find_item_by_path(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Query(q): Query<ByPathQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    require_user(&authed)?;
    let parts = pdm_core::split_project_path(&q.path)?;
    match pdm_db::resolve_project_path(&state.pool, org, &parts).await? {
        None => Err(AppError(PdmError::not_found_because(
            "no_project",
            format!("project {:?}", parts.project),
        ))),
        Some(r) => match r.item_id {
            Some(item_id) => item_with_blob(&state, org, item_id).await,
            None => Err(AppError(PdmError::not_found_because(
                "no_item",
                format!("no item at {:?}", q.path),
            ))),
        },
    }
}

/// POST /items/by-path: a new item at a project path (editor or above). Missing folders are made,
/// and the item gets no version yet. The path is checked free before a part number is taken, so
/// a refused add uses no number. The add itself is one transaction (`pdm_db::add_item_at_path`).
/// The number and the category follow `create_item`.
pub async fn add_item_by_path(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<AddByPathReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, "editor")?.clone();
    let parts = pdm_core::split_project_path(&body.path)?;
    match pdm_db::resolve_project_path(&state.pool, org, &parts).await? {
        None => {
            return Err(AppError(PdmError::not_found_because(
                "no_project",
                format!("project {:?}", parts.project),
            )));
        }
        Some(r) if r.item_id.is_some() => {
            return Err(AppError(PdmError::conflict_because(
                "path_taken",
                format!("{} is already in the PDM", body.path),
            )));
        }
        Some(_) => {}
    }

    let classification = body.classification.unwrap_or_else(|| "BE".to_string());
    let part_number = match body.part_number {
        Some(pn) => pn,
        None => {
            let prefixes = pdm_db::list_part_number_prefixes(&state.pool, org).await?;
            let prefix = pdm_core::prefix_for_category(&prefixes, &classification);
            let seq = pdm_db::next_part_number(&state.pool, org, &prefix).await?;
            pdm_core::generate_part_number(&prefix, seq)
        }
    };
    let mime = body
        .mime_type
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let item = pdm_db::add_item_at_path(
        &state.pool,
        org,
        user.id,
        &body.path,
        &parts,
        &part_number,
        &body.description.unwrap_or_default(),
        &classification,
        &mime,
    )
    .await?;

    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "item.created",
        "item",
        Some(item.id),
        Some(serde_json::json!({ "part_number": item.part_number, "path": body.path })),
    )
    .await?;

    item_with_blob(&state, org, item.id).await
}

/// GET /items/paths?offset=0&limit=500: the items of the caller's organization that have a path,
/// sorted by path. Each row has the head version (the same object as `head_version` in
/// `GET /items/{id}`, or null) and the live lease (or null). `limit` is 1 to 2000.
pub async fn list_item_paths(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Query(q): Query<ItemPathsQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    require_user(&authed)?;
    let offset = q.offset.unwrap_or(0).max(0);
    let limit = q.limit.unwrap_or(500).clamp(1, 2000);
    let (rows, total) = pdm_db::item_paths_page(&state.pool, org, offset, limit).await?;
    let item_ids: Vec<Uuid> = rows.iter().map(|r| r.item_id).collect();
    let heads = pdm_db::head_version_details(&state.pool, &item_ids).await?;
    let leases = pdm_db::path_leases(&state.pool, &item_ids).await?;
    let items: Vec<serde_json::Value> = rows
        .iter()
        .map(|row| {
            let head = heads.iter().find(|h| h.item_id == row.item_id).map(|h| &h.version);
            let lock = leases.iter().find(|l| l.item_id == row.item_id).map(|l| {
                serde_json::json!({
                    "user_id": l.user_id,
                    "display_name": l.display_name,
                    "email": l.email,
                    "workstation": l.workstation,
                    "acquired_at": l.acquired_at,
                    "lease_expires_at": l.lease_expires_at,
                })
            });
            serde_json::json!({ "item_id": row.item_id, "path": row.path, "head": head, "lock": lock })
        })
        .collect();
    Ok(Json(serde_json::json!({ "items": items, "total": total, "offset": offset, "limit": limit })))
}

/// PATCH /items/{item_id}/archive — soft-delete (archive) an item.
pub async fn archive_item(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, "editor")?.clone();
    let item = pdm_db::archive_item(&state.pool, org, item_id).await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "item.archived",
        "item",
        Some(item_id),
        Some(serde_json::json!({ "part_number": item.part_number })),
    )
    .await?;
    Ok(serde_json::json!({ "item": item }).into())
}

/// PATCH /items/{item_id}/unarchive — undo a soft-delete.
pub async fn unarchive_item(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, "editor")?.clone();
    let item = pdm_db::unarchive_item(&state.pool, org, item_id).await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "item.unarchived",
        "item",
        Some(item_id),
        Some(serde_json::json!({ "part_number": item.part_number })),
    )
    .await?;
    Ok(serde_json::json!({ "item": item }).into())
}

/// DELETE /items/{item_id} — hard-delete an item (409 when it holds a live lock).
pub async fn delete_item(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, state.hard_delete_role)?.clone();
    let item = pdm_db::delete_item(&state.pool, org, item_id).await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "item.deleted",
        "item",
        Some(item_id),
        Some(serde_json::json!({ "part_number": item.part_number })),
    )
    .await?;
    Ok(serde_json::json!({ "ok": true, "item_id": item_id }).into())
}

// ── Checkout / Checkin ──────────────────────────────────────────────────

/// A live lease as the API shows it: the holder (`user_id`, `display_name`, `email`), `workstation`,
/// `session`, `acquired_at` and `lease_expires_at`. `GET /items/{id}` sends it as `lease`, and the
/// `held_elsewhere` refusal sends it as `lock`.
fn lease_json(h: &pdm_db::LeaseHolder) -> serde_json::Value {
    serde_json::json!({
        "user_id": h.user_id,
        "display_name": h.display_name,
        "email": h.email,
        "workstation": h.workstation,
        "session": h.session,
        "acquired_at": h.acquired_at,
        "lease_expires_at": h.lease_expires_at,
    })
}

/// The 409 for a live lease held by another holder: `error.reason` is `held_elsewhere`, and `lock`
/// names the holder (user id, display name, email, workstation, session and times). `lock` is null when the
/// lease ended meanwhile.
async fn held_elsewhere(state: &AppState, item_id: Uuid) -> Result<Response, AppError> {
    let holder = pdm_db::get_lease_holder(&state.pool, item_id).await?;
    let (message, lock) = match holder {
        Some(h) => {
            let who = if h.display_name.is_empty() { h.email.clone() } else { h.display_name.clone() };
            let message = format!(
                "item is locked by another user or workstation: checked out by {who} on {}",
                h.workstation
            );
            let lock = lease_json(&h);
            (message, lock)
        }
        None => (
            "item is locked by another user or workstation".to_string(),
            serde_json::Value::Null,
        ),
    };
    let body = serde_json::json!({
        "error": { "code": "conflict", "reason": "held_elsewhere", "message": message },
        "lock": lock,
    });
    Ok((StatusCode::CONFLICT, Json(body)).into_response())
}

/// POST /items/{item_id}/checkout
pub async fn checkout(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
    Json(body): Json<CheckoutReq>,
) -> Result<Response, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, "editor")?.clone();
    require_item_in_org(&state, org, item_id).await?;
    let workstation = pdm_core::lease_text(body.workstation.as_deref(), "workstation")?;
    let session = pdm_core::lease_text(body.session.as_deref(), "session")?;

    // The file record may not exist before the first check-in.
    let file = pdm_db::get_file(&state.pool, item_id).await?;
    let head = match &file {
        Some(f) => pdm_db::get_head_version(&state.pool, f.id).await?,
        None => None,
    };
    let base_version_id = head.as_ref().map(|v| v.id);

    let Some(lock) = pdm_db::acquire_lock(
        &state.pool,
        item_id,
        user.id,
        &workstation,
        &session,
        base_version_id,
        state.lease_hours,
    )
    .await?
    else {
        return held_elsewhere(&state, item_id).await;
    };

    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "item.checkout",
        "item",
        Some(item_id),
        Some(serde_json::json!({ "workstation": workstation, "base_version_id": base_version_id })),
    )
    .await?;

    Ok(Json(serde_json::json!({
        "lock": lock,
        "base_version": head,
    }))
    .into_response())
}

/// DELETE /items/{item_id}/checkout?workstation=&session=&force=&reason=
///
/// The holder releases its lease. `force` lets the same user release a lease from another
/// workstation or session, and lets an admin release anyone's lease. With no live lease the answer
/// is `released: false`, so a retry after a lost answer does not fail. An admin who releases
/// another user's lease must name a `reason`; the audit row records it.
pub async fn undo_checkout(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
    Query(query): Query<UndoCheckoutQuery>,
) -> Result<Response, AppError> {
    let org = require_org(&authed);
    let user = require_user(&authed)?.clone();
    require_item_in_org(&state, org, item_id).await?;
    let workstation = pdm_core::lease_text(query.workstation.as_deref(), "workstation")?;
    let session = pdm_core::lease_text(query.session.as_deref(), "session")?;
    let workstation = (!workstation.is_empty()).then_some(workstation);
    let lock = pdm_db::get_lock(&state.pool, item_id).await?;
    let decision = pdm_core::undo_checkout_decision(
        lock.as_ref(),
        user.id,
        workstation.as_deref(),
        &session,
        query.force.unwrap_or(false),
        user.role == "admin",
    );
    let reason = pdm_core::lease_text(query.reason.as_deref(), "reason").map_err(AppError)?;
    // Breaking someone else's lease leaves a reason in the audit log. The same user's own lease
    // from another workstation needs none.
    if decision == pdm_core::UndoCheckout::ReleaseForced
        && lock.as_ref().is_some_and(|l| l.user_id != user.id)
        && reason.is_empty()
    {
        return Err(AppError(PdmError::BadRequest(
            "releasing another user's lease needs a reason".into(),
        )));
    }
    let lock = match decision {
        pdm_core::UndoCheckout::NothingHeld => {
            return Ok(Json(serde_json::json!({ "ok": true, "released": false })).into_response());
        }
        pdm_core::UndoCheckout::Refuse => return held_elsewhere(&state, item_id).await,
        pdm_core::UndoCheckout::Release | pdm_core::UndoCheckout::ReleaseForced => {
            // The decision read `lock`; the delete uses its row id, so a lease taken meanwhile stays.
            let Some(lock) = lock else {
                return Ok(Json(serde_json::json!({ "ok": true, "released": false })).into_response());
            };
            lock
        }
    };
    if !pdm_db::delete_lock(&state.pool, lock.id).await? {
        return Ok(Json(serde_json::json!({ "ok": true, "released": false })).into_response());
    }

    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "item.undo_checkout",
        "item",
        Some(item_id),
        Some(serde_json::json!({
            "holder": lock.user_id,
            "workstation": lock.workstation,
            "session": lock.session,
            "forced": decision == pdm_core::UndoCheckout::ReleaseForced,
            "reason": reason,
        })),
    )
    .await?;

    Ok(Json(serde_json::json!({ "ok": true, "released": true })).into_response())
}

/// POST /items/{item_id}/checkin
pub async fn checkin(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
    Json(body): Json<CheckinReq>,
) -> Result<Response, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, "editor")?.clone();
    require_item_in_org(&state, org, item_id).await?;
    // The server stores the file name on the first check-in only, so only that check-in checks it.
    // An empty file name is allowed. The item then has no path.
    if let Some(name) = body.filename.as_deref().filter(|n| !n.is_empty())
        && pdm_db::get_file(&state.pool, item_id).await?.is_none()
    {
        pdm_core::check_name("File", name)?;
    }
    // The client reported its references when it sent either list, also as an empty list.
    let references_reported = body.references.is_some() || body.unresolved_references.is_some();
    // The references are checked before anything is written. Each one must be an existing version
    // of this organization. A new version cannot be one of them, because it does not exist yet.
    let references: Vec<pdm_core::VersionReference> = body
        .references
        .unwrap_or_default()
        .into_iter()
        .map(|r| {
            let occurrences = r.occurrences.unwrap_or(1);
            let kind = r.kind.unwrap_or_else(|| "model".to_string());
            let bom_types = pdm_core::BomTypeCounts::from_map(occurrences, &kind, r.bom_types.as_ref())
                .map_err(|m| {
                    AppError(PdmError::Validation(format!("reference to version {}: {m}", r.version_id)))
                })?;
            Ok(pdm_core::VersionReference { version_id: r.version_id, occurrences, kind, bom_types })
        })
        .collect::<Result<_, AppError>>()?;
    pdm_core::validate_version_references(&references)?;
    let unresolved: Vec<pdm_core::UnresolvedReference> = body
        .unresolved_references
        .unwrap_or_default()
        .into_iter()
        .map(|r| {
            let occurrences = r.occurrences.unwrap_or(1);
            let kind = r.kind.unwrap_or_else(|| "model".to_string());
            let bom_types = pdm_core::BomTypeCounts::from_map(occurrences, &kind, r.bom_types.as_ref())
                .map_err(|m| AppError(PdmError::Validation(format!("unresolved reference {}: {m}", r.name))))?;
            Ok(pdm_core::UnresolvedReference { name: r.name, occurrences, kind, bom_types })
        })
        .collect::<Result<_, AppError>>()?;
    pdm_core::validate_unresolved_references(&unresolved)?;
    pdm_core::check_reference_total(references.len(), unresolved.len())?;
    let ids: Vec<Uuid> = references.iter().map(|r| r.version_id).collect();
    if !ids.is_empty() {
        let found = pdm_db::version_ids_in_org(&state.pool, org, &ids).await?;
        if let Some(missing) = ids.iter().find(|id| !found.contains(id)) {
            return Err(AppError(PdmError::Validation(format!(
                "version {missing} is not a version of this organization, or it does not exist"
            ))));
        }
    }
    let workstation = pdm_core::lease_text(body.workstation.as_deref(), "workstation")?;
    let session = pdm_core::lease_text(body.session.as_deref(), "session")?;
    let workstation = (!workstation.is_empty()).then_some(workstation);
    let keep_lease = body.keep_lease.unwrap_or(false);

    // 1. Verify the lease is held by this holder (a quick refusal; checked again in step 4)
    let lock = pdm_db::get_lock(&state.pool, item_id)
        .await?
        .ok_or_else(|| AppError(PdmError::conflict_because("not_checked_out", "no active checkout")))?;
    if !pdm_core::checkin_allowed(&lock, user.id, workstation.as_deref(), &session) {
        return held_elsewhere(&state, item_id).await;
    }

    let filename = body.filename.clone().unwrap_or_default();
    let mime = body
        .mime_type
        .clone()
        .unwrap_or_else(|| "application/octet-stream".to_string());

    // 3. Verify blob integrity (the store, before the transaction)
    let blob = pdm_db::get_blob_by_sha(&state.pool, org, &body.sha256)
        .await?
        .ok_or_else(|| {
            AppError(PdmError::IntegrityMismatch {
                expected: body.sha256.clone(),
                actual: "not_found".into(),
            })
        })?;
    state.store.verify_by_sha(&body.sha256).await.map_err(|e| {
        AppError(PdmError::IntegrityMismatch {
            expected: body.sha256.clone(),
            actual: e.to_string(),
        })
    })?;

    // 4. The lease check, the base check (step 2), the file record, the version and the lease
    //    release (step 5), as one transaction: parallel check-ins of one item run one at a time.
    let commit_msg = body.commit_message.unwrap_or_default();
    let native_format = std::path::Path::new(&filename)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let new_version = body.new_version.unwrap_or(false);
    let lease = pdm_db::CheckinLease {
        workstation: workstation.as_deref(),
        session: &session,
        keep: keep_lease,
        lease_hours: state.lease_hours,
    };
    let checked_in = match pdm_db::checkin_version(
        &state.pool,
        item_id,
        user.id,
        &filename,
        &mime,
        body.base_version,
        blob.id,
        &commit_msg,
        &native_format,
        new_version,
        &lease,
        &references,
        &unresolved,
        references_reported,
        body.own_bodies,
    )
    .await?
    {
        pdm_db::CheckinResult::Done(checked_in) => *checked_in,
        pdm_db::CheckinResult::NoActiveCheckout => {
            return Err(AppError(PdmError::conflict_because("not_checked_out", "no active checkout")));
        }
        pdm_db::CheckinResult::HeldElsewhere(_) => return held_elsewhere(&state, item_id).await,
    };
    let version = checked_in.version;
    let head = checked_in.previous_head;
    let kept_lock = checked_in.lock;

    // 4b. Enqueue background analysis (measurements via `solvecraft-cli eval`),
    //     thumbnail rendering (`solvecraft-cli snapshot`) and the interactive 3D
    //     model export (`solvecraft-cli run --out model.obj`). The jobs are
    //     independent so a missing CLI does not block analysis; the worker
    //     stores each result on the version when it succeeds.
    let job_payload =
        serde_json::json!({ "version_id": version.id, "item_id": item_id, "filename":filename });
    let _ = pdm_db::enqueue_job(&state.pool, org, "design.analyze", &job_payload).await;
    let _ = pdm_db::enqueue_job(&state.pool, org, "preview.render", &job_payload).await;
    let _ = pdm_db::enqueue_job(&state.pool, org, "preview.model", &job_payload).await;
    // Inventor, FreeCAD, Rhino, STEP and IGES files are additionally restated as STEP
    // (the worker's `cad.convert` job), so the portal and SolidCraft can open or download
    // the part without the native format.
    if pdm_core::is_cad_convert_path(&filename) {
        let _ = pdm_db::enqueue_job(&state.pool, org, "cad.convert", &job_payload).await;
    }

    // 4c. Flag any NC program for this item that isn't based on the new version as potentially
    //     outdated (the source design changed). Only a new major version does this: revisions
    //     within a version stay compatible by definition. Best-effort: MFG is optional.
    if new_version {
        let _ = pdm_db::flag_outdated_nc_programs(&state.pool, org, item_id, version.id).await;
        // A new CAD version supersedes any laser nest that pinned the old one.
        if let Some(old_head) = &head {
            let _ = pdm_db::mark_laser_nests_stale_for_version(
                &state.pool,
                org,
                old_head.id,
                "a new CAD version was checked in",
            )
            .await;
        }
    }

    // 5. (The lease was released in step 4's transaction.)

    // 6. Audit
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "item.checkin",
        "item",
        Some(item_id),
        Some(serde_json::json!({
            "version_seq": version.seq,
            "version": version.version,
            "revision": version.revision,
            "commit_message": commit_msg,
            "sha256": body.sha256,
            "kept_lease": keep_lease
        })),
    )
    .await?;

    // 6b. The check-in goes out as a webhook message (issue #189): the version the check-in made.
    //     Best effort: a failed queue does not refuse a check-in that is already stored.
    let user_name = if user.display_name.trim().is_empty() {
        user.email.as_str()
    } else {
        user.display_name.as_str()
    };
    let _ = pdm_db::enqueue_outbox(
        &state.pool,
        org,
        "item.checked_in",
        &serde_json::json!({
            "item_id": item_id,
            "version_id": version.id,
            "seq": version.seq,
            "version": version.version,
            "revision": version.revision,
            "filename": filename,
            "commit_message": commit_msg,
            "user_id": user.id,
            "user_name": user_name,
        }),
    )
    .await;

    // The new version holds the unresolved references that this check-in wrote, so their count is
    // the length of the list.
    let mut version_json = serde_json::to_value(&version).map_err(|e| PdmError::Internal(e.to_string()))?;
    version_json["unresolved_references"] = serde_json::json!(unresolved.len());
    Ok(Json(serde_json::json!({ "version": version_json, "lock": kept_lock })).into_response())
}

// ── Blob upload / download ──────────────────────────────────────────────

/// PUT /blobs: upload raw bytes, content-addressed by SHA-256. The server writes the bytes to the
/// store as they arrive (`blob_upload::store_upload`), so its memory does not grow with the upload.
pub async fn upload_blob(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Result<Response, AppError> {
    require_role(&authed, "editor")?;
    let org = require_org(&authed);
    let (sha, size) =
        match crate::blob_upload::store_upload(&state.store, &headers, body, state.max_upload).await {
            Ok(stored) => stored,
            Err(answer) => return Ok(*answer),
        };
    let storage_key = sha.clone();

    let blob = pdm_db::upload_blob(
        &state.pool,
        org,
        &sha,
        i64::try_from(size).map_err(|_| PdmError::Validation("file too large".into()))?,
        &storage_key,
    )
    .await?;

    Ok(Json(serde_json::json!({ "blob": blob })).into_response())
}

/// GET /versions/{version_id}/blob
pub async fn download_version_blob(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(version_id): Path<Uuid>,
) -> Result<Response, AppError> {
    owned_version_source(&state, &authed, version_id).await?;
    version_blob_response(&state, version_id).await
}

async fn version_blob_response(state: &AppState, version_id: Uuid) -> Result<Response, AppError> {
    let version = pdm_db::get_version(&state.pool, version_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("version {version_id}"))))?;

    let blob = pdm_db::get_blob_by_id(&state.pool, version.blob_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("blob for version".into())))?;

    let (size, body) = crate::blob_download::stored_body(&state.store, &blob.sha256).await?;

    let digest = format!("sha-256={}", blob.sha256);
    let response = axum::http::Response::builder()
        .status(200)
        .header("content-type", "application/octet-stream")
        .header("content-length", size.to_string())
        .header("content-digest", digest)
        .body(body)
        .map_err(|e| AppError(PdmError::Internal(format!("response build: {e}"))))?;

    Ok(response)
}

/// GET /versions/{version_id}/derived-step — the converted STEP the `cad.convert` job
/// stored for a version (Inventor, FreeCAD, Rhino, STEP and IGES check-ins), if any.
pub async fn download_version_derived_step(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(version_id): Path<Uuid>,
) -> Result<Response, AppError> {
    owned_version_source(&state, &authed, version_id).await?;
    let derived = pdm_db::get_derived_step(&state.pool, version_id)
        .await?
        .ok_or_else(|| {
            AppError(PdmError::NotFound(format!(
                "version {version_id} has no converted STEP"
            )))
        })?;

    let (size, body) = crate::blob_download::stored_body(&state.store, &derived.sha256).await?;
    let digest = format!("sha-256={}", derived.sha256);
    let response = axum::http::Response::builder()
        .status(200)
        .header("content-type", "application/octet-stream")
        .header("content-length", size.to_string())
        .header("content-digest", digest)
        .body(body)
        .map_err(|e| AppError(PdmError::Internal(format!("response build: {e}"))))?;
    Ok(response)
}

/// GET /versions/{version_id}/model — the interactive 3D model (OBJ mesh) the
/// `preview.model` job exported for a version, if any. The portal's Preview tab
/// loads it into a WebGL viewer; 404 says why there is none (`model_error`).
pub async fn download_version_model(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(version_id): Path<Uuid>,
) -> Result<Response, AppError> {
    owned_version_source(&state, &authed, version_id).await?;
    let version = pdm_db::get_version(&state.pool, version_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("version {version_id}"))))?;
    let Some(sha) = version.model_sha256.clone() else {
        let why = version
            .model_error
            .as_deref()
            .map(|e| format!(" (the model job recorded: {e})"))
            .unwrap_or_default();
        return Err(AppError(PdmError::NotFound(format!(
            "version {version_id} has no 3D model{why}",
        ))));
    };
    let (size, body) = crate::blob_download::stored_body(&state.store, &sha).await?;
    let digest = format!("sha-256={sha}");
    let response = axum::http::Response::builder()
        .status(200)
        .header("content-type", "application/octet-stream")
        .header("content-length", size.to_string())
        .header("content-digest", digest)
        .body(body)
        .map_err(|e| AppError(PdmError::Internal(format!("response build: {e}"))))?;
    Ok(response)
}

/// POST /versions/{version_id}/model — queue the interactive 3D model export
/// for a version (the `preview.model` worker job), reusing a queued or running
/// one for the same version. Mirrors `regenerate_preview`: the portal calls it
/// when a version has no model and the file type supports one.
pub async fn request_version_model(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(version_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "editor")?;
    let source = owned_version_source(&state, &authed, version_id).await?;
    if pdm_core::preview_plan(&source.filename) == pdm_core::PreviewPlan::Skip {
        return Err(AppError(PdmError::Validation(
            "this file type has no server-exported 3D model".into(),
        )));
    }
    if !std::env::var("PDM_SOLVECRAFT_CLI").is_ok_and(|p| !p.trim().is_empty()) {
        return Err(AppError(PdmError::BadRequest(
            "SolidCraft CLI is not configured".into(),
        )));
    }
    let job = pdm_db::queue_preview_model(&state.pool, authed.org_id, version_id, &source).await?;
    pdm_db::record_audit(
        &state.pool,
        authed.org_id,
        Some(user.id),
        "",
        "version.export_model",
        "version",
        Some(version_id),
        None,
    )
    .await?;
    Ok(Json(serde_json::json!({"job":job})))
}

async fn owned_version_source(
    state: &AppState,
    authed: &Authed,
    version_id: Uuid,
) -> Result<pdm_db::VersionSource, AppError> {
    pdm_db::version_source(&state.pool, authed.org_id, version_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("version {version_id}"))))
}

/// Metadata and progress for a native artifact; source versions remain immutable.
pub async fn solidcraft_conversion_status(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(version_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let source = owned_version_source(&state, &authed, version_id).await?;
    let artifact = pdm_db::get_solidcraft_artifact(&state.pool, version_id).await?;
    let job = match artifact.job_id {
        Some(id) => pdm_db::get_job(&state.pool, id, authed.org_id).await?,
        None => None,
    };
    Ok(Json(
        serde_json::json!({"version_id":version_id,"filename":pdm_core::solidcraft_artifact_filename(&source.filename,source.seq),"artifact":artifact,"job":job}),
    ))
}

pub async fn request_solidcraft_conversion(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(version_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "editor")?;
    let source = owned_version_source(&state, &authed, version_id).await?;
    if !pdm_core::can_convert_to_solidcraft(&source.filename) {
        return Err(AppError(PdmError::Validation(
            "this file type does not need or support SolidCraft conversion".into(),
        )));
    }
    // A conversion needs Dutchman (the native formats with feature history) or the
    // SolidCraft CLI (meshes, IGES). Dutchman counts as available when it is
    // configured or the PDM may pull the latest release for it.
    let has_cli = std::env::var("PDM_SOLVECRAFT_CLI").is_ok_and(|p| !p.trim().is_empty());
    let has_dutchman = std::env::var(pdm_update::DUTCHMAN_CLI_ENV)
        .is_ok_and(|p| !p.trim().is_empty())
        || !pdm_update::dutchman_update_disabled();
    if !has_cli && !has_dutchman {
        return Err(AppError(PdmError::BadRequest(
            "SolidCraft conversion is not configured (no CAD CLI, and Dutchman updates are disabled)".into(),
        )));
    }
    pdm_db::queue_solidcraft_conversion(&state.pool, authed.org_id, version_id, &source)
        .await?;
    pdm_db::record_audit(
        &state.pool,
        authed.org_id,
        Some(user.id),
        "",
        "version.convert_solidcraft",
        "version",
        Some(version_id),
        None,
    )
    .await?;
    solidcraft_conversion_status(State(state), Extension(authed), Path(version_id)).await
}

pub async fn download_solidcraft_artifact(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(version_id): Path<Uuid>,
) -> Result<Response, AppError> {
    let source = owned_version_source(&state, &authed, version_id).await?;
    let artifact = pdm_db::get_solidcraft_artifact(&state.pool, version_id).await?;
    let sha = artifact.sha256.ok_or_else(|| {
        AppError(PdmError::NotFound(
            "SolidCraft artifact is not ready".into(),
        ))
    })?;
    let (size, body) = crate::blob_download::stored_body(&state.store, &sha).await?;
    axum::http::Response::builder()
        .status(200)
        .header("content-type", "application/octet-stream")
        .header("content-length", size.to_string())
        .header("content-digest", format!("sha-256={sha}"))
        .header(
            "content-disposition",
            format!(
                "attachment; filename=\"{}\"",
                pdm_core::solidcraft_artifact_filename(&source.filename, source.seq)
            ),
        )
        .body(body)
        .map_err(|e| AppError(PdmError::Internal(e.to_string())))
}

#[derive(sqlx::FromRow)]
struct PublicDesignRow {
    seq: i32,
    blob_id: Uuid,
    native_format: String,
    filename: String,
    derived_solidcraft_sha256: Option<String>,
}

/// The file a design link serves for a version: the derived .sc artifact's name and bytes when
/// one exists, otherwise the version's own source file.
async fn design_link_file(
    state: &AppState,
    version_id: Uuid,
) -> Result<(String, String), AppError> {
    let row = sqlx::query_as::<_, PublicDesignRow>(
        "SELECT v.seq, v.blob_id, v.native_format, f.filename, v.derived_solidcraft_sha256 \
         FROM file_versions v JOIN files f ON f.id = v.file_id WHERE v.id = $1",
    )
    .bind(version_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(|e| AppError(PdmError::Db(e)))?
    .ok_or_else(|| AppError(PdmError::NotFound(format!("version {version_id}"))))?;
    let source = pdm_core::version_filename(&row.filename, &row.native_format);
    Ok(match row.derived_solidcraft_sha256 {
        Some(sha) => (
            pdm_core::solidcraft_artifact_filename(&source, row.seq),
            sha,
        ),
        None => {
            let blob = pdm_db::get_blob_by_id(&state.pool, row.blob_id)
                .await?
                .ok_or_else(|| AppError(PdmError::NotFound("blob for version".into())))?;
            (source, blob.sha256)
        }
    })
}

/// POST /versions/{version_id}/design-link — a short-lived link to the version's design for the
/// bundled SolidCraft web editor, whose fetch sends no credentials. Checks the caller's
/// organization; the link expires after `design_link::TTL_SECS`.
pub async fn create_design_link(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(version_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    owned_version_source(&state, &authed, version_id).await?;
    let (filename, _) = design_link_file(&state, version_id).await?;
    let expires_at = chrono::Utc::now() + chrono::Duration::seconds(design_link::TTL_SECS);
    let expires = expires_at.timestamp();
    let signature = state.design_links.sign(version_id, &filename, expires);
    let url = format!(
        "/public/design/{version_id}/{}?expires={expires}&signature={signature}",
        design_link::encode_path_segment(&filename)
    );
    Ok(Json(serde_json::json!({
        "url": url,
        "filename": filename,
        "expires_at": expires_at,
    })))
}

#[derive(Deserialize)]
pub struct DesignLinkQuery {
    pub expires: Option<String>,
    pub signature: Option<String>,
}

/// GET /public/design/{version_id}/{filename}?expires=&signature= — unauthenticated design
/// download for the bundled SolidCraft web editor: the app runs in a same-origin iframe and its
/// design-link fetch sends no credentials, so the link carries an expiry and a signature from
/// `POST /versions/{version_id}/design-link` instead of a token. With a derived .sc artifact the
/// filename must match that artifact; otherwise it must match the version's own source file.
pub async fn public_design_download(
    State(state): State<AppState>,
    Path((version_id, filename)): Path<(Uuid, String)>,
    Query(link): Query<DesignLinkQuery>,
) -> Result<Response, AppError> {
    let not_found = || AppError(PdmError::NotFound("design link".into()));
    let expires = link
        .expires
        .as_deref()
        .and_then(|e| e.parse::<i64>().ok())
        .ok_or_else(not_found)?;
    let signature = link.signature.as_deref().ok_or_else(not_found)?;
    match state.design_links.verify(
        version_id,
        &filename,
        expires,
        signature,
        chrono::Utc::now().timestamp(),
    ) {
        Ok(()) => {}
        Err(design_link::LinkError::Invalid) => return Err(not_found()),
        Err(design_link::LinkError::Expired) => {
            return Err(AppError(PdmError::Forbidden(
                "design link has expired; open the design again".into(),
            )));
        }
    }
    let (expected, sha) = design_link_file(&state, version_id).await?;
    if filename != expected {
        return Err(not_found());
    }
    let (size, body) = crate::blob_download::stored_body(&state.store, &sha).await?;
    let response = axum::http::Response::builder()
        .status(200)
        .header("content-type", "application/octet-stream")
        .header("content-length", size.to_string())
        .header("content-digest", format!("sha-256={sha}"))
        .header("cache-control", "no-store")
        .header(
            "content-disposition",
            format!("attachment; filename=\"{expected}\""),
        )
        .body(body)
        .map_err(|e| AppError(PdmError::Internal(e.to_string())))?;
    Ok(response)
}

pub async fn regenerate_preview(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(version_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "editor")?;
    let source = owned_version_source(&state, &authed, version_id).await?;
    if pdm_core::preview_plan(&source.filename) == pdm_core::PreviewPlan::Skip {
        return Err(AppError(PdmError::Validation(
            "this file type has no server-rendered preview".into(),
        )));
    }
    if !std::env::var("PDM_SOLVECRAFT_CLI").is_ok_and(|p| !p.trim().is_empty()) {
        return Err(AppError(PdmError::BadRequest(
            "SolidCraft CLI is not configured".into(),
        )));
    }
    let job = pdm_db::queue_preview_render(&state.pool, authed.org_id, version_id, &source).await?;
    pdm_db::record_audit(
        &state.pool,
        authed.org_id,
        Some(user.id),
        "",
        "version.regenerate_preview",
        "version",
        Some(version_id),
        None,
    )
    .await?;
    Ok(Json(serde_json::json!({"job":job})))
}

pub async fn get_job_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let job = pdm_db::get_job(&state.pool, id, authed.org_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("job".into())))?;
    Ok(Json(serde_json::json!({"job":job})))
}

/// POST /jobs/{id}/cancel — end a queued or running task. A queued task settles
/// to `cancelled` at once; a running task gets `cancel_requested`, and the
/// worker kills its process and settles it. Already-finished tasks answer 409.
pub async fn cancel_job_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "editor")?;
    let org = require_org(&authed);
    let Some(job) = pdm_db::cancel_job(&state.pool, id, org).await? else {
        let status = pdm_db::get_job(&state.pool, id, org)
            .await?
            .map(|j| j.status)
            .ok_or_else(|| AppError(PdmError::NotFound("job".into())))?;
        return Err(AppError(PdmError::Conflict(format!(
            "the task is {status} — only queued or running tasks can be ended"
        ))));
    };
    // A nest that never started settles with its job; a running one is settled
    // by the worker when it kills the solve.
    if job.kind == "laser.nest"
        && job.status == "cancelled"
        && let Some(nest_id) = job
            .payload
            .get("nest_id")
            .and_then(|v| v.as_str())
            .and_then(|s| Uuid::parse_str(s).ok())
    {
        let _ = pdm_db::set_laser_nest_status(&state.pool, org, nest_id, "cancelled", None).await;
    }
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "job.cancel_requested",
        "job",
        Some(id),
        Some(serde_json::json!({ "kind": job.kind, "status": job.status })),
    )
    .await?;
    Ok(Json(serde_json::json!({"job":job})))
}

/// The most a job payload or result may weigh, once serialized.
const AGENT_JOB_JSON_MAX_BYTES: usize = 65_536;

/// Check a job kind for an agent job: 1 to 64 characters, starts with a lowercase letter or
/// digit, uses only lowercase letters, digits, `.`, `-` and `_`, and has at least one `.`.
fn check_agent_kind(kind: &str) -> Result<(), PdmError> {
    let valid = (1..=64).contains(&kind.len())
        && kind.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && kind
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '-' | '_'))
        && kind.contains('.');
    if valid {
        Ok(())
    } else {
        Err(PdmError::BadRequest(
            "kind must be 1 to 64 characters, start with a lowercase letter or digit, use only a-z, 0-9, '.', '-' and '_', and contain a '.'".into(),
        ))
    }
}

/// Check an agent pool name: 1 to 64 characters, starts with a lowercase letter or digit, and
/// uses only lowercase letters, digits, `.`, `-` and `_`.
fn check_agent_pool(pool: &str) -> Result<(), PdmError> {
    let valid = (1..=64).contains(&pool.len())
        && pool.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && pool
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '-' | '_'));
    if valid {
        Ok(())
    } else {
        Err(PdmError::BadRequest(
            "pool must be 1 to 64 characters, start with a lowercase letter or digit, and use only a-z, 0-9, '.', '-' and '_'".into(),
        ))
    }
}

/// Check the list of kinds an agent asks to claim: 1 to 20 valid kinds.
fn check_agent_kinds(kinds: &[String]) -> Result<(), PdmError> {
    if !(1..=20).contains(&kinds.len()) {
        return Err(PdmError::BadRequest("kinds must list 1 to 20 kinds".into()));
    }
    kinds.iter().try_for_each(|k| check_agent_kind(k))
}

/// Check that a payload or result is a JSON object of at most 65536 bytes.
fn check_agent_json_object(field: &str, value: &serde_json::Value) -> Result<(), PdmError> {
    if !value.is_object() {
        return Err(PdmError::BadRequest(format!("{field} must be a JSON object")));
    }
    let size = serde_json::to_vec(value).map(|b| b.len()).unwrap_or(usize::MAX);
    if size > AGENT_JOB_JSON_MAX_BYTES {
        return Err(PdmError::BadRequest(format!(
            "{field} must be at most {AGENT_JOB_JSON_MAX_BYTES} bytes"
        )));
    }
    Ok(())
}

/// The lease a claim or progress report asks for: 10 to 3600 seconds, 300 by default.
fn check_agent_lease(seconds: Option<i64>) -> Result<i64, PdmError> {
    match seconds {
        None => Ok(300),
        Some(n) if (10..=3600).contains(&n) => Ok(n),
        Some(_) => Err(PdmError::BadRequest(
            "lease_seconds must be from 10 to 3600".into(),
        )),
    }
}

/// The progress a runner reports: 0 to 100.
fn check_agent_progress(progress: Option<i64>) -> Result<Option<i16>, PdmError> {
    match progress {
        None => Ok(None),
        Some(p) if (0..=100).contains(&p) => Ok(Some(p as i16)),
        Some(_) => Err(PdmError::BadRequest("progress must be from 0 to 100".into())),
    }
}

/// The answer when a progress or finish report changes no row: 404 for a job the org does not
/// have, else 409 with the job's status.
async fn agent_job_not_held(state: &AppState, id: Uuid, org: Uuid) -> AppError {
    match pdm_db::get_job(&state.pool, id, org).await {
        Ok(None) => AppError(PdmError::NotFound("job".into())),
        Ok(Some(job)) => AppError(PdmError::Conflict(format!(
            "the job is {}, or another runner holds it",
            job.status
        ))),
        Err(e) => AppError(e),
    }
}

#[derive(Deserialize)]
pub struct CreateAgentJobReq {
    pub kind: String,
    pub pool: String,
    #[serde(default)]
    pub payload: Option<serde_json::Value>,
    #[serde(default)]
    pub max_attempts: Option<i32>,
}

#[derive(Deserialize)]
pub struct ClaimAgentJobReq {
    pub pool: String,
    pub kinds: Vec<String>,
    #[serde(default)]
    pub lease_seconds: Option<i64>,
}

#[derive(Deserialize)]
pub struct AgentJobProgressReq {
    #[serde(default)]
    pub progress: Option<i64>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub lease_seconds: Option<i64>,
}

#[derive(Deserialize)]
pub struct FinishAgentJobReq {
    pub ok: bool,
    #[serde(default)]
    pub result: Option<serde_json::Value>,
    #[serde(default)]
    pub error: Option<String>,
}

/// POST /jobs: queue a job for a desktop agent in a pool. The server worker never runs it.
pub async fn create_agent_job_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<CreateAgentJobReq>,
) -> Result<(StatusCode, Json<serde_json::Value>), AppError> {
    let user = require_role(&authed, "editor")?;
    let org = require_org(&authed);
    check_agent_kind(&body.kind)?;
    check_agent_pool(&body.pool)?;
    let payload = body.payload.unwrap_or_else(|| serde_json::json!({}));
    check_agent_json_object("payload", &payload)?;
    let max_attempts = match body.max_attempts {
        None => 3,
        Some(n) if (1..=10).contains(&n) => n,
        Some(_) => {
            return Err(AppError(PdmError::BadRequest(
                "max_attempts must be from 1 to 10".into(),
            )));
        }
    };
    let job = pdm_db::enqueue_agent_job(
        &state.pool,
        org,
        &body.kind,
        &body.pool,
        &payload,
        user.id,
        max_attempts,
    )
    .await?;
    pdm_db::record_agent_job_event(&state.pool, &job, Some(user.id), "job.queued", serde_json::json!({}))
        .await;
    Ok((StatusCode::CREATED, Json(serde_json::json!({"job": job}))))
}

/// POST /jobs/claim: an agent asks for the oldest queued job of its pool that it can run. Expired
/// leases are settled first. Answers `{"job": null}` when nothing matches.
pub async fn claim_agent_job_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<ClaimAgentJobReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "editor")?;
    let org = require_org(&authed);
    check_agent_pool(&body.pool)?;
    check_agent_kinds(&body.kinds)?;
    let lease = check_agent_lease(body.lease_seconds)?;
    let settled = pdm_db::settle_expired_agent_leases(&state.pool, Some(org)).await?;
    for job in &settled {
        pdm_db::record_settle_event(&state.pool, job, Some(user.id), "lease_expired").await;
    }
    let job = pdm_db::claim_agent_job(&state.pool, org, user.id, &body.pool, &body.kinds, lease)
        .await?;
    if let Some(job) = &job {
        pdm_db::record_agent_job_event(&state.pool, job, Some(user.id), "job.started", serde_json::json!({}))
            .await;
    }
    Ok(Json(serde_json::json!({"job": job})))
}

/// POST /runners/report: a CAM runner reports its pool and its sheet
/// template's tools (name and diameter). Refreshes its last-seen time.
pub async fn report_cam_runner(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _user = require_role(&authed, "editor")?;
    let org = require_org(&authed);
    let pool = body
        .get("pool")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    check_agent_pool(pool)?;
    let runner_id = body
        .get("runner_id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if runner_id.is_empty() || runner_id.len() > 128 {
        return Err(AppError(PdmError::Validation(
            "runner_id must be a non-empty identifier".into(),
        )));
    }
    let tools = body.get("tools").filter(|t| !t.is_null());
    let named = |t: &serde_json::Value| {
        t["name"].as_str().is_some_and(|n| !n.is_empty())
            && t["diameter"].as_f64().is_some_and(|d| d.is_finite() && d > 0.0)
    };
    if tools.is_some_and(|t| !t.as_array().is_some_and(|ts| ts.iter().all(named))) {
        return Err(AppError(PdmError::Validation(
            "tools must be a list of {name, diameter} with a diameter above 0".into(),
        )));
    }
    pdm_db::upsert_cam_runner_report(
        &state.pool,
        org,
        pool,
        runner_id,
        tools,
    )
    .await?;
    Ok(serde_json::json!({ "ok": true }).into())
}

/// How long a CAM runner counts as online after its last report. A runner reports each minute
/// while it waits, and not while it runs a job.
const CAM_RUNNER_ONLINE_SECONDS: i64 = 600;

/// GET /runners: the CAM pools reported for this org: whether a runner reported recently, and the
/// tools of its online runners. A pool with none online keeps the tools of its last report.
pub async fn list_cam_runners(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _user = require_role(&authed, "editor")?;
    let org = require_org(&authed);
    let reports = pdm_db::list_cam_runner_reports(&state.pool, org).await?;
    Ok(serde_json::json!({ "runners": cam_pools(&reports, chrono::Utc::now()) }).into())
}

/// The pools of these runner reports, by name. `reports` comes newest first, so when two runners
/// name one tool, the newest diameter stands.
fn cam_pools(
    reports: &[pdm_db::CamRunnerReport],
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<serde_json::Value> {
    let mut by_pool: std::collections::BTreeMap<&str, Vec<&pdm_db::CamRunnerReport>> =
        std::collections::BTreeMap::new();
    for r in reports {
        by_pool.entry(&r.pool).or_default().push(r);
    }
    by_pool
        .into_iter()
        .map(|(pool, reports)| {
            let online = |r: &pdm_db::CamRunnerReport| {
                now.signed_duration_since(r.last_seen).num_seconds() < CAM_RUNNER_ONLINE_SECONDS
            };
            let any_online = reports.iter().any(|r| online(r));
            let mut tools: Vec<&serde_json::Value> = Vec::new();
            for r in &reports {
                if any_online && !online(r) || !any_online && !tools.is_empty() {
                    break;
                }
                for t in r.tools.as_ref().and_then(|t| t.as_array()).into_iter().flatten() {
                    if !tools.iter().any(|known| known["name"] == t["name"]) {
                        tools.push(t);
                    }
                }
            }
            serde_json::json!({
                "pool": pool,
                "tools": tools,
                "online": any_online,
                "last_seen": reports.first().map(|r| r.last_seen.to_rfc3339()),
            })
        })
        .collect()
}

/// POST /jobs/{id}/progress: an agent reports how far its job is and renews the lease. The answer
/// says whether an end was asked for, so the agent can stop its work.
pub async fn agent_job_progress_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
    Json(body): Json<AgentJobProgressReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "editor")?;
    let org = require_org(&authed);
    let progress = check_agent_progress(body.progress)?;
    let lease = check_agent_lease(body.lease_seconds)?;
    let Some(job) = pdm_db::agent_job_progress(
        &state.pool,
        org,
        id,
        user.id,
        progress,
        body.note.as_deref(),
        lease,
    )
    .await?
    else {
        return Err(agent_job_not_held(&state, id, org).await);
    };
    let cancel_requested = job.cancel_requested;
    Ok(Json(serde_json::json!({"job": job, "cancel_requested": cancel_requested})))
}

/// POST /jobs/{id}/finish: an agent reports the end of its job, with a result or an error. A job
/// that was ended while it ran settles to `cancelled`.
pub async fn finish_agent_job_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
    Json(body): Json<FinishAgentJobReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "editor")?;
    let org = require_org(&authed);
    if let Some(result) = &body.result {
        check_agent_json_object("result", result)?;
    }
    let error = body.error.unwrap_or_default();
    let Some(job) = pdm_db::finish_agent_job(
        &state.pool,
        org,
        id,
        user.id,
        body.ok,
        body.result.as_ref(),
        &error,
    )
    .await?
    else {
        return Err(agent_job_not_held(&state, id, org).await);
    };
    match job.status.as_str() {
        "done" => {
            pdm_db::record_agent_job_event(&state.pool, &job, Some(user.id), "job.finished", serde_json::json!({}))
                .await
        }
        "cancelled" => {
            pdm_db::record_agent_job_event(&state.pool, &job, Some(user.id), "job.cancelled", serde_json::json!({}))
                .await
        }
        _ => pdm_db::record_settle_event(&state.pool, &job, Some(user.id), "lease_expired").await,
    }
    Ok(Json(serde_json::json!({"job": job})))
}

/// Render a PNG thumbnail response from a version's recorded thumbnail blob.
async fn version_thumbnail_response(
    state: &AppState,
    version: &pdm_core::FileVersion,
) -> Result<Response, AppError> {
    let Some(sha) = version.thumbnail_sha256.clone() else {
        let why = version
            .thumbnail_error
            .as_deref()
            .map(|e| format!(" (the preview job recorded: {e})"))
            .unwrap_or_default();
        return Err(AppError(PdmError::NotFound(format!(
            "version {} has no thumbnail{why}",
            version.id
        ))));
    };
    let (size, body) = crate::blob_download::stored_body(&state.store, &sha).await?;
    let digest = format!("sha-256={sha}");
    let response = axum::http::Response::builder()
        .status(200)
        .header("content-type", "image/png")
        .header("content-length", size.to_string())
        .header("content-digest", digest)
        .body(body)
        .map_err(|e| AppError(PdmError::Internal(format!("response build: {e}"))))?;
    Ok(response)
}

/// GET /versions/{version_id}/thumbnail — the rendered PNG preview of a version.
pub async fn download_version_thumbnail(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(version_id): Path<Uuid>,
) -> Result<Response, AppError> {
    owned_version_source(&state, &authed, version_id).await?;
    let version = pdm_db::get_version(&state.pool, version_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("version {version_id}"))))?;
    version_thumbnail_response(&state, &version).await
}

/// GET /items/{item_id}/thumbnail — the rendered PNG preview of the head version.
pub async fn download_item_thumbnail(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
) -> Result<Response, AppError> {
    owned_item(&state, require_org(&authed), item_id).await?;
    let file = pdm_db::get_file(&state.pool, item_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("file not found".into())))?;
    let head = pdm_db::get_head_version(&state.pool, file.id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("no versions".into())))?;
    version_thumbnail_response(&state, &head).await
}

/// PUT /versions/{version_id}/thumbnail — store a client-rendered preview image for a version.
///
/// solidCraft renders a PNG preview of the design itself and uploads it here, so a thumbnail
/// exists even when the server's own render worker (`solvecraft-cli snapshot`) is unavailable —
/// the PDM-only dev image runs without the CLI. The stored image is served back by
/// `GET /versions/{version_id}/thumbnail` and, for the head version, `GET /items/{item_id}/thumbnail`.
pub async fn upload_version_thumbnail(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(version_id): Path<Uuid>,
    body: Bytes,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "editor")?;
    let org = require_org(&authed);
    if body.is_empty() {
        return Err(AppError(PdmError::Validation("empty image".into())));
    }
    if body.len() as u64 > state.max_upload {
        return Err(AppError(PdmError::Validation(format!(
            "thumbnail size {} exceeds limit {}",
            body.len(),
            state.max_upload
        ))));
    }
    // The version must be one of the organization's.
    owned_version_source(&state, &authed, version_id).await?;

    let (sha, size) = state
        .store
        .put_content_addressed(&body)
        .await
        .map_err(|e| AppError(PdmError::Storage(e.to_string())))?;
    let size_i64 =
        i64::try_from(size).map_err(|_| PdmError::Validation("image too large".into()))?;
    let storage_key = sha.clone();
    pdm_db::upload_blob(&state.pool, org, &sha, size_i64, &storage_key)
        .await
        .map_err(AppError)?;
    pdm_db::store_thumbnail(&state.pool, version_id, &sha, size_i64)
        .await
        .map_err(AppError)?;

    Ok(serde_json::json!({
        "ok": true,
        "version_id": version_id,
        "thumbnail_sha256": sha,
        "thumbnail_size_bytes": size_i64
    })
    .into())
}

// ── Item metadata update ────────────────────────────────────────────────

/// PUT /items/{item_id} — update mutable metadata (description, part number, folder, owner).
///
/// Editors and admins only: the route had no role check, which went unnoticed while its SQL
/// failed every change; once it works, viewers must not move or reassign items.
///
/// A `part_number` renames the item (issue #184). References point at versions, not at the part
/// number, so a rename keeps them intact; the audit row carries the old and the new number.
pub async fn update_item(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
    Json(body): Json<UpdateItemReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, "editor")?.clone();
    let desc = body.description.as_deref();
    let part_number = body.part_number.as_deref().map(str::trim);
    if matches!(part_number, Some("")) {
        return Err(AppError(PdmError::Validation(
            "the part number cannot be empty".into(),
        )));
    }
    // The route reads the item first: the audit row carries the number it replaces.
    let before = owned_item(&state, org, item_id).await?;
    let item = pdm_db::update_item(
        &state.pool,
        item_id,
        org,
        desc,
        part_number,
        body.folder_id,
        body.owner_id,
    )
    .await?;

    let mut detail = serde_json::json!({
        "description": desc,
        "folder_id": body.folder_id,
        "owner_id": body.owner_id,
    });
    if let Some(pn) = part_number {
        detail["part_number"] = serde_json::json!(pn);
        detail["previous_part_number"] = serde_json::json!(before.part_number);
    }
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "item.updated",
        "item",
        Some(item_id),
        Some(detail),
    )
    .await?;

    Ok(serde_json::json!({ "item": item }).into())
}

// ── Comments ────────────────────────────────────────────────────────────

/// GET /items/{item_id}/comments
pub async fn list_comments(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    owned_item(&state, require_org(&authed), item_id).await?;
    let comments = pdm_db::list_comments(&state.pool, item_id).await?;
    Ok(serde_json::json!({ "comments": comments }).into())
}

/// POST /items/{item_id}/comments
pub async fn add_comment(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
    Json(body): Json<CommentReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_user(&authed)?.clone();
    let text = body.body.trim();
    if text.is_empty() {
        return Err(AppError(PdmError::Validation("empty comment".into())));
    }
    let comment = pdm_db::add_comment(&state.pool, org, item_id, user.id, text).await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "item.comment",
        "item",
        Some(item_id),
        Some(serde_json::json!({ "body": text })),
    )
    .await?;
    Ok(serde_json::json!({ "comment": comment }).into())
}

// ── Revisions ───────────────────────────────────────────────────────────

/// GET /items/{item_id}/revisions: every release of the item, of both kinds, in release order. Each
/// has `kind` ("production" or "preliminary") and the snapshot of the values it released (null for
/// a release made before snapshots).
pub async fn list_revisions(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    owned_item(&state, org, item_id).await?;
    let revisions = pdm_db::list_revisions(&state.pool, item_id).await?;
    // The documents each release pinned (issue #83): owned and shared documents of the part at
    // their exact versions. Releases made before part documents keep an empty list.
    let docs = pdm_db::revision_documents(&state.pool, org, item_id).await?;
    let mut out: Vec<serde_json::Value> = Vec::with_capacity(revisions.len());
    for r in &revisions {
        let mut v = serde_json::to_value(r).unwrap_or_else(|_| serde_json::json!({}));
        if let Some(o) = v.as_object_mut() {
            o.insert(
                "documents".into(),
                serde_json::json!(
                    docs.iter()
                        .filter(|d| d.revision_id == r.id)
                        .map(|d| serde_json::json!({
                            "document_id": d.document_id,
                            "part_number": d.part_number,
                            "role": d.role,
                            "shared": d.shared,
                            "filename": d.filename,
                            "version_id": d.version_id,
                            "seq": d.seq,
                            "sha256": d.sha256,
                        }))
                        .collect::<Vec<_>>()
                ),
            );
        }
        out.push(v);
    }
    Ok(serde_json::json!({ "revisions": out }).into())
}

/// Query of `GET /items/{item_id}/revisions/compare`.
#[derive(Deserialize)]
pub struct CompareRevisionsQuery {
    /// The release to compare from.
    pub a: Uuid,
    /// The release to compare to.
    pub b: Uuid,
}

/// The header and the lines of one release for a BOM comparison. 404 for an unknown release, 400
/// with reason `not_this_item` for a release of another item, and 409 with reason `no_bom` for a
/// release with no BOM recorded.
async fn compare_release(
    state: &AppState,
    org: Uuid,
    item_id: Uuid,
    revision_id: Uuid,
) -> Result<(pdm_db::BomHeader, Vec<pdm_core::BomLine>), AppError> {
    let (header, lines) = pdm_db::release_bom(&state.pool, org, revision_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("release {revision_id}"))))?;
    if header.item_id != item_id {
        return Err(AppError(PdmError::BadRequestBecause {
            reason: "not_this_item",
            message: format!(
                "Release {revision_id} is not a release of this item. Choose two releases of this item."
            ),
        }));
    }
    if header.bom_recorded_at.is_none() {
        let label = header.label.clone().unwrap_or_default();
        return Err(AppError(PdmError::ConflictBecause {
            reason: "no_bom",
            message: format!(
                "Release {label} has no recorded BOM. Compare two releases that recorded a BOM."
            ),
        }));
    }
    Ok((header, lines))
}

/// GET /items/{item_id}/revisions/compare?a={id}&b={id}: the level 1 BOMs of two releases of one
/// item, as each release froze them. The answer has the header of each release, the entries of
/// `pdm_core::bom_compare` and the count of each status. 404, 400 and 409 as `compare_release`.
pub async fn compare_revisions(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
    Query(q): Query<CompareRevisionsQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    owned_item(&state, org, item_id).await?;
    let (header_a, lines_a) = compare_release(&state, org, item_id, q.a).await?;
    let (header_b, lines_b) = compare_release(&state, org, item_id, q.b).await?;
    let entries = pdm_core::bom_compare(&lines_a, &lines_b);
    let count = |status: &str| entries.iter().filter(|e| e.status == status).count();
    Ok(serde_json::json!({
        "a": header_a,
        "b": header_b,
        "entries": entries,
        "counts": {
            "added": count("added"),
            "removed": count("removed"),
            "changed": count("changed"),
            "same": count("same"),
        },
    })
    .into())
}

/// GET /items/{item_id}/revisions/{label}/blob — original design bytes pinned by the release.
pub async fn download_revision_blob(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path((item_id, label)): Path<(Uuid, String)>,
) -> Result<Response, AppError> {
    owned_item(&state, require_org(&authed), item_id).await?;
    let version_id = pdm_db::released_version_id(&state.pool, item_id, &label)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("revision {label}"))))?;
    version_blob_response(&state, version_id).await
}

/// GET /items/{item_id}/revisions/next: the label the next release gets when it names none.
/// The next production label follows production labels only (A to Z, then AA). It skips labels in
/// use and labels that pending approval requests ask for. `?kind=preliminary` asks for the next P
/// label. The portal shows it in the release dialog, so the portal and the server never pick
/// different labels.
pub async fn next_revision(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
    Query(q): Query<NextRevisionQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    owned_item(&state, org, item_id).await?;
    let kind = release_kind(q.kind.as_deref())?;
    let label = pdm_db::next_revision_label(&state.pool, org, item_id, kind).await?;
    Ok(serde_json::json!({ "label": label, "kind": kind.as_str() }).into())
}

/// Query of `GET /items/{item_id}/revisions/next`.
#[derive(Deserialize)]
pub struct NextRevisionQuery {
    /// `?kind=preliminary` asks for the next P label.
    pub kind: Option<String>,
}

// ── Where used ──────────────────────────────────────────────────────────

/// GET /items/{item_id}/where-used: the NC programs, nests and production jobs that pin a
/// version of this item, each with the version it uses. Any member who can open the item can
/// read it.
pub async fn item_where_used(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    owned_item(&state, org, item_id).await?;
    let mut used = pdm_db::where_used(&state.pool, org, item_id).await?;
    if !sees_unreleased(&authed) {
        used.nc_programs.retain(|p| p.released);
    }
    Ok(serde_json::json!({ "where_used": used, "limit": pdm_db::WHERE_USED_LIMIT }).into())
}

/// Query of `GET /items/{item_id}/impact`: the optional `op` the breaks are reported for.
#[derive(Deserialize)]
pub struct ImpactQuery {
    /// `rename`, `move` or `revise`. Without it the view carries no breaks.
    pub op: Option<String>,
}

/// GET /items/{item_id}/impact?op=rename|move|revise — what the item affects (issue #184): the
/// assemblies and drawings that use its versions, the NC programs, nests, production jobs and
/// document parts that pin or link it, and the links held by name that a rename or a move can
/// leave unresolvable. Any member who can open the item can read it; below editor, unreleased
/// NC programs are left out, as in the where-used list.
///
/// With `?op=`, the answer also carries `breaks`: the links the operation breaks. `revise` lists
/// the assemblies, NC programs and nests that pin the head version; `rename` breaks nothing (a
/// part number is not a name a link is held by); `move` lists the links held by name. An unknown
/// `op` answers `400`.
pub async fn item_impact(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
    Query(q): Query<ImpactQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    owned_item(&state, org, item_id).await?;
    let mut impact = pdm_db::item_impact(&state.pool, org, item_id).await?;
    if !sees_unreleased(&authed) {
        impact.nc_programs.retain(|p| p.released);
    }
    let mut body =
        serde_json::json!({ "impact": impact, "limit": pdm_db::WHERE_USED_LIMIT });
    if let Some(op_text) = q.op.as_deref() {
        let op = pdm_db::ImpactOp::parse(op_text).ok_or_else(|| {
            AppError(PdmError::BadRequest(
                "op must be rename, move or revise".to_string(),
            ))
        })?;
        // A revise compares the pinned versions with the seq of the item's head version.
        let head_seq = if op == pdm_db::ImpactOp::Revise {
            match pdm_db::get_file(&state.pool, item_id).await? {
                Some(file) => pdm_db::get_head_version(&state.pool, file.id)
                    .await?
                    .map(|v| v.seq),
                None => None,
            }
        } else {
            None
        };
        body["breaks"] = serde_json::json!(pdm_db::impact_breaks(&impact, op, head_seq));
    }
    Ok(Json(body).into())
}

/// Body of `POST /items/{item_id}/relink`.
#[derive(Deserialize)]
pub struct RelinkReq {
    /// The version of the item to point the users at. Defaults to the head version.
    pub to_version_id: Option<Uuid>,
    /// The items to re-link. Omitted: every user that qualifies. Given: exactly these, each
    /// must be a user of the item, else the request is refused before anything is written.
    pub item_ids: Option<Vec<Uuid>>,
}

/// POST /items/{item_id}/relink — point the users of the item at one of its versions (issue
/// #184). Every item whose head version uses an older version of the item gets a new revision of
/// its own (the same bytes) whose references point at `to_version_id` (the head by default).
/// Items that are checked out, released, already up to date or archived are skipped, each with
/// its reason; the answer names what was re-linked and what was not. Editors only.
pub async fn relink_item(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
    Json(body): Json<RelinkReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, "editor")?.clone();
    owned_item(&state, org, item_id).await?;
    let outcome = pdm_db::relink_item(
        &state.pool,
        org,
        user.id,
        item_id,
        body.to_version_id,
        body.item_ids.as_deref(),
    )
    .await?;
    Ok(serde_json::json!({
        "target": outcome.target,
        "relinked": outcome.relinked,
        "skipped": outcome.skipped,
    })
    .into())
}

// ── Versions ────────────────────────────────────────────────────────────

/// GET /items/{item_id}/versions
pub async fn list_item_versions(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    owned_item(&state, require_org(&authed), item_id).await?;
    let file = pdm_db::get_file(&state.pool, item_id).await?;
    let versions = match file {
        Some(f) => pdm_db::list_version_details(&state.pool, f.id).await?,
        None => vec![],
    };
    Ok(serde_json::json!({ "versions": versions }).into())
}

/// The `offset` and `limit` of a reference list, checked.
fn reference_page(query: &ReferencePageQuery) -> Result<(i64, i64), AppError> {
    let offset = query.offset.unwrap_or(0);
    let limit = query.limit.unwrap_or(100);
    if offset < 0 {
        return Err(AppError(PdmError::Validation("offset must be 0 or more".into())));
    }
    if !(1..=1000).contains(&limit) {
        return Err(AppError(PdmError::Validation("limit must be from 1 to 1000".into())));
    }
    Ok((offset, limit))
}

/// 404 for a version that does not exist in `org`, or that belongs to another organization.
async fn require_version_in_org(state: &AppState, org: Uuid, version_id: Uuid) -> Result<(), AppError> {
    if pdm_db::version_ids_in_org(&state.pool, org, &[version_id]).await?.is_empty() {
        return Err(AppError(PdmError::NotFound(format!("version {version_id}"))));
    }
    Ok(())
}

/// GET /versions/{version_id}/references?offset=&limit=: the versions this version uses, each
/// with its item, its item number, its `seq`, how it is used and how many times. `total` counts
/// all of them.
pub async fn get_version_references(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(version_id): Path<Uuid>,
    Query(query): Query<ReferencePageQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let (offset, limit) = reference_page(&query)?;
    require_version_in_org(&state, org, version_id).await?;
    let (references, total) =
        pdm_db::version_reference_page(&state.pool, org, version_id, true, offset, limit).await?;
    Ok(serde_json::json!({ "references": references, "total": total }).into())
}

/// GET /versions/{version_id}/unresolved-references?offset=&limit=: the files this version uses
/// that the PDM does not hold, sorted by name. `total` counts all of them. 404 for an unknown
/// version and for another organization's version.
pub async fn get_version_unresolved_references(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(version_id): Path<Uuid>,
    Query(query): Query<ReferencePageQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let (offset, limit) = reference_page(&query)?;
    require_version_in_org(&state, org, version_id).await?;
    let (unresolved_references, total) =
        pdm_db::version_unresolved_page(&state.pool, org, version_id, offset, limit).await?;
    Ok(serde_json::json!({ "unresolved_references": unresolved_references, "total": total }).into())
}

/// GET /versions/{version_id}/used-by?offset=&limit=: the versions that use this version, in the
/// shape of `GET /versions/{version_id}/references`.
pub async fn get_version_used_by(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(version_id): Path<Uuid>,
    Query(query): Query<ReferencePageQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let (offset, limit) = reference_page(&query)?;
    require_version_in_org(&state, org, version_id).await?;
    let (used_by, total) =
        pdm_db::version_reference_page(&state.pool, org, version_id, false, offset, limit).await?;
    Ok(serde_json::json!({ "used_by": used_by, "total": total }).into())
}

/// GET /versions/{version_id}: one version, in the same shape as a row of
/// `GET /items/{item_id}/versions`. It also gives the workstation that checked it in. 404 for an
/// unknown version and for another organization's version.
pub async fn get_version(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(version_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let version = pdm_db::get_version_detail(&state.pool, org, version_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("version {version_id}"))))?;
    Ok(serde_json::json!({ "version": version }).into())
}

/// GET /versions/{version_id}/bom?offset=&limit=: the BOM of a version now. Its lines are its
/// references, each with the child's release at this moment. The lines are not stored, so a later
/// release of a child changes them. 404 for an unknown version and for another organization's.
pub async fn get_version_bom(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(version_id): Path<Uuid>,
    Query(query): Query<releases::BomPageQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let (offset, limit) = releases::bom_paging(&query)?;
    let (header, lines) = pdm_db::version_bom(&state.pool, org, version_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("version {version_id}"))))?;
    let skip_purchased =
        pdm_db::org_setting_bool(&state.pool, org, pdm_db::RELEASE_BOM_SKIP_PURCHASED_KEY).await?;
    let page = releases::bom_page(lines, offset, limit, skip_purchased);
    Ok(serde_json::json!({
        "version": header,
        "counts": page.counts,
        "warnings": page.warnings,
        "lines": page.lines,
        "total": page.total,
        "not_counted": page.not_counted,
        "offset": offset,
        "limit": limit,
    })
    .into())
}

// ── History: restore as of a date, compare versions, retention ──────────

/// Body of `POST /projects/{project_id}/restore-as-of`.
#[derive(Deserialize)]
pub struct RestoreAsOfReq {
    /// The time to restore to: RFC 3339 (`2026-12-01T14:30:00Z`), a date alone
    /// (`2026-12-01`, the start of that day in UTC) or `2026-12-01T14:30` (UTC).
    pub as_of: String,
    /// Limits the restore to this folder and its sub-folders. Default: the whole project.
    pub folder_id: Option<Uuid>,
    /// Works out the plan without checking anything in. Default: false.
    pub dry_run: Option<bool>,
    /// The check-in note of the restored versions. Default: `Restored to <date> (project restore)`.
    pub commit_message: Option<String>,
}

/// The time of a restore request: RFC 3339, a date alone (its start in UTC) or
/// `YYYY-MM-DDTHH:MM` (UTC). Anything else is a 400 that names the forms.
fn parse_as_of(value: &str) -> Result<DateTime<Utc>, AppError> {
    let value = value.trim();
    if let Ok(at) = DateTime::parse_from_rfc3339(value) {
        return Ok(at.with_timezone(&Utc));
    }
    if let Ok(at) = chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M") {
        return Ok(at.and_utc());
    }
    if let Ok(day) = chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
        && let Some(at) = day.and_hms_opt(0, 0, 0)
    {
        return Ok(at.and_utc());
    }
    Err(AppError(PdmError::BadRequest(
        "as_of must be a date or time: 2026-12-01, 2026-12-01T14:30 or 2026-12-01T14:30:00Z"
            .into(),
    )))
}

/// POST /projects/{project_id}/restore-as-of — puts the project (or one folder of it) back to
/// the versions current at a chosen time, as new check-ins. Every item whose head is not the
/// version it held at the time gets that version checked in again, with its references, preview
/// and derived files. Items already at the time, items made after it and items with a live
/// checkout are skipped and reported. `dry_run` works out the plan without writing.
pub async fn restore_as_of(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(project_id): Path<Uuid>,
    Json(body): Json<RestoreAsOfReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, "editor")?.clone();
    require_project_and_folder(&state, org, project_id, body.folder_id).await?;
    let as_of = parse_as_of(&body.as_of)?;
    let dry_run = body.dry_run.unwrap_or(false);
    let outcomes = pdm_db::restore_project_as_of(
        &state.pool,
        org,
        project_id,
        body.folder_id,
        as_of,
        user.id,
        body.commit_message.as_deref(),
        dry_run,
    )
    .await?;
    let restored = outcomes.iter().filter(|o| o.action == "restored").count();
    let skipped = outcomes.len() - restored;
    if !dry_run && restored > 0 {
        pdm_db::record_audit(
            &state.pool,
            org,
            Some(user.id),
            "",
            "project.restored",
            "project",
            Some(project_id),
            Some(serde_json::json!({
                "as_of": as_of.to_rfc3339(),
                "folder_id": body.folder_id,
                "restored": restored,
                "skipped": skipped,
            })),
        )
        .await?;
    }
    Ok(serde_json::json!({
        "as_of": as_of.to_rfc3339(),
        "dry_run": dry_run,
        "restored": restored,
        "skipped": skipped,
        "items": outcomes,
    }).into())
}

/// Query of `GET /items/{item_id}/versions/compare`.
#[derive(Deserialize)]
pub struct CompareVersionsQuery {
    /// The older version to compare from.
    pub a: Uuid,
    /// The newer version to compare to.
    pub b: Uuid,
}

/// One side of a version comparison: the version, its references, its unresolved references and
/// its properties at the version's check-in time.
async fn compare_side(
    state: &AppState,
    org: Uuid,
    item_id: Uuid,
    file_id: Uuid,
    version_id: Uuid,
) -> Result<serde_json::Value, AppError> {
    let detail = pdm_db::get_version_detail(&state.pool, org, version_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("version {version_id}"))))?;
    if detail.file_id != file_id {
        return Err(AppError(PdmError::NotFound(format!(
            "version {version_id} is not a version of item {item_id}"
        ))));
    }
    let (references, references_total) =
        pdm_db::version_reference_page(&state.pool, org, version_id, true, 0, 1000).await?;
    let (unresolved, unresolved_total) =
        pdm_db::version_unresolved_page(&state.pool, org, version_id, 0, 1000).await?;
    let properties = pdm_db::properties_at(&state.pool, org, item_id, detail.committed_at).await?;
    let mut side = serde_json::to_value(&detail)
        .map_err(|e| AppError(PdmError::Internal(format!("version serialize: {e}"))))?;
    side["references"] = serde_json::json!(references);
    side["references_total"] = serde_json::json!(references_total);
    side["unresolved_references"] = serde_json::json!(unresolved);
    side["unresolved_references_total"] = serde_json::json!(unresolved_total);
    side["properties"] = serde_json::json!(properties);
    Ok(side)
}

/// GET /items/{item_id}/versions/compare?a={id}&b={id} — two versions of one item side by side:
/// their type, size, hash, author and note, the versions and files each uses, and the item's
/// properties at each version's check-in time. The properties are rebuilt from the audit log;
/// a property an import set without an audit row is not rewound, and the answer says so. 404 for
/// a version that is not one of the item's.
pub async fn compare_versions(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
    Query(q): Query<CompareVersionsQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    owned_item(&state, org, item_id).await?;
    if q.a == q.b {
        return Err(AppError(PdmError::BadRequest(
            "a and b must be two different versions".into(),
        )));
    }
    let file = pdm_db::get_file(&state.pool, item_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("item {item_id} has no file"))))?;
    let a = compare_side(&state, org, item_id, file.id, q.a).await?;
    let b = compare_side(&state, org, item_id, file.id, q.b).await?;
    Ok(serde_json::json!({
        "item_id": item_id,
        "a": a,
        "b": b,
        "properties_note": "Properties are rebuilt from the audit log at each version's check-in time. A property an import set without an audit row is not rewound.",
    }).into())
}

/// Body of `PUT /settings/retention`.
#[derive(Deserialize)]
pub struct RetentionSettingsReq {
    /// `all`, `last_n` or `released_plus_last_n`.
    pub mode: String,
    /// How many versions of every item a mode that keeps a count keeps (1 to 1000).
    pub keep: Option<i32>,
}

/// The retention settings of `org`, with the vault's storage used. The answer of both
/// `GET /settings/retention` and `PUT /settings/retention`.
async fn retention_settings_answer(
    state: &AppState,
    org: Uuid,
) -> Result<serde_json::Value, AppError> {
    let policy = pdm_db::get_retention_policy(&state.pool, org).await?;
    let usage = pdm_db::storage_usage(&state.pool, org).await?;
    Ok(serde_json::json!({
        "mode": policy.mode.as_str(),
        "keep": policy.keep,
        "usage": usage,
    }))
}

/// GET /settings/retention — the organization's version retention policy and the storage its
/// vault holds. An admin's setting, checked here (the role middleware lets every role read).
pub async fn get_retention_settings(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_admin(&authed)?;
    let org = require_org(&authed);
    Ok(retention_settings_answer(&state, org).await?.into())
}

/// PUT /settings/retention — saves the organization's version retention policy (admin).
/// `all` keeps every version; `last_n` keeps the last `keep` of every item;
/// `released_plus_last_n` keeps the released versions plus the last `keep`. Pruning never removes
/// a released version or one still referenced, whatever the mode.
pub async fn put_retention_settings(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<RetentionSettingsReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_admin(&authed)?;
    let org = require_org(&authed);
    let user = require_user(&authed)?.clone();
    let Some(mode) = pdm_db::RetentionMode::parse(body.mode.trim()) else {
        return Err(AppError(PdmError::BadRequest(
            "mode must be all, last_n or released_plus_last_n".into(),
        )));
    };
    let keep = body.keep.unwrap_or(pdm_db::RETENTION_KEEP_DEFAULT);
    if mode.needs_keep()
        && !(pdm_db::RETENTION_KEEP_MIN..=pdm_db::RETENTION_KEEP_MAX).contains(&keep)
    {
        return Err(AppError(PdmError::BadRequest(format!(
            "keep must be from {} to {}",
            pdm_db::RETENTION_KEEP_MIN,
            pdm_db::RETENTION_KEEP_MAX
        ))));
    }
    pdm_db::set_retention_policy(
        &state.pool,
        org,
        &pdm_db::RetentionPolicy { mode, keep },
    )
    .await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "settings.retention",
        "settings",
        None,
        Some(serde_json::json!({ "mode": mode.as_str(), "keep": keep })),
    )
    .await?;
    Ok(retention_settings_answer(&state, org).await?.into())
}

/// Body of `POST /settings/retention/prune`.
#[derive(Deserialize)]
pub struct PruneRetentionReq {
    /// Works out the plan without deleting anything. Default: false.
    pub dry_run: Option<bool>,
}

/// POST /settings/retention/prune — removes the versions the retention policy does not keep,
/// then deletes the blobs nothing references anymore (admin). A dry run answers the plan without
/// deleting. Never removed: a released version, the head of an item, a version a surviving
/// version uses, one a manufacturing record pins or one an open checkout points at. The answer
/// names every version and blob removed, and the bytes freed.
pub async fn run_retention_prune(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<PruneRetentionReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_admin(&authed)?;
    let org = require_org(&authed);
    let user = require_user(&authed)?.clone();
    let dry_run = body.dry_run.unwrap_or(false);
    let outcome = pdm_db::prune_retention(&state.pool, org, dry_run).await?;
    // The blob rows are gone with the transaction; the storage objects go after it. A failed
    // delete leaves an orphan object: it is counted and logged, never guessed at again.
    let mut storage_errors = 0;
    if !dry_run {
        for blob in &outcome.blobs {
            // The object store is keyed by SHA-256 across every organization.
            // This org's row is already gone; leave the bytes when another
            // row still names them.
            let still_stored = pdm_db::blob_sha_still_stored(&state.pool, &blob.sha256)
                .await
                .unwrap_or(true);
            if still_stored {
                continue;
            }
            if let Err(e) = state.store.delete(&blob.sha256).await {
                tracing::warn!(blob = %blob.sha256, error = %e, "prune: storage object not deleted");
                storage_errors += 1;
            }
        }
        pdm_db::record_audit(
            &state.pool,
            org,
            Some(user.id),
            "",
            "settings.retention_pruned",
            "settings",
            None,
            Some(serde_json::json!({
                "mode": outcome.mode.as_str(),
                "keep": outcome.keep,
                "versions_removed": outcome.versions.len(),
                "blobs_removed": outcome.blobs.len(),
                "bytes_freed": outcome.bytes_freed,
                "storage_errors": storage_errors,
            })),
        )
        .await?;
    }
    Ok(serde_json::json!({
        "dry_run": dry_run,
        "mode": outcome.mode.as_str(),
        "keep": outcome.keep,
        "versions": outcome.versions,
        "blobs": outcome.blobs,
        "bytes_freed": outcome.bytes_freed,
        "storage_errors": storage_errors,
    }).into())
}

// ── Search ──────────────────────────────────────────────────────────────

/// GET /search?q=... — full text + server-side filters (classification, state, kind, owner,
/// folder, sheet metal, property value, created/modified date ranges, modified by, where-used)
/// + pagination.
pub async fn search(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Query(q): Query<SearchQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let (page, limit) = pdm_db::pagination(q.page, q.limit);
    // A where-used filter names an item; refuse a name that is not this organization's so a
    // typo reads as 404 instead of an empty list.
    for (what, item) in [("used_in", q.used_in), ("uses", q.uses)] {
        if let Some(id) = item {
            if pdm_db::get_item_summary(&state.pool, id, org)
                .await?
                .is_none()
            {
                return Err(AppError(PdmError::NotFound(format!(
                    "{what} item {id}"
                ))));
            }
        }
    }
    let parse_bound = |what: &str, raw: Option<&str>| -> Result<Option<chrono::DateTime<chrono::Utc>>, AppError> {
        raw.map(|v| parse_search_time(what, v, what.ends_with("_to"))).transpose()
    };
    let filters = pdm_db::SearchFilters {
        prop_key: q.property_key,
        prop_value: q.property_value,
        created_from: parse_bound("created_from", q.created_from.as_deref())?,
        created_to: parse_bound("created_to", q.created_to.as_deref())?,
        modified_from: parse_bound("modified_from", q.modified_from.as_deref())?,
        modified_to: parse_bound("modified_to", q.modified_to.as_deref())?,
        modified_by: q.modified_by,
        used_in: q.used_in,
        uses: q.uses,
    };
    let p = pdm_db::search_items_paginated(
        &state.pool,
        org,
        q.project,
        &q.q,
        include_archived_flag(q.include_archived),
        q.classification.as_deref(),
        q.state.as_deref(),
        q.kind.as_deref(),
        q.owner,
        q.folder,
        q.sheet_metal,
        q.sort.as_deref(),
        q.dir.as_deref(),
        &filters,
        page,
        limit,
    )
    .await?;
    Ok(serde_json::json!({
        "results": p.items,
        "page": p.page,
        "limit": p.limit,
        "total": p.total,
        "has_more": p.has_more,
    })
    .into())
}

// ── Audit ───────────────────────────────────────────────────────────────

/// GET /audit?item=...&limit=...  (or ?since=<audit id>[&project=<project id>]: what a live page
/// or an outside system missed)
#[derive(Deserialize)]
pub struct AuditQuery {
    pub item: Option<Uuid>,
    pub limit: Option<u32>,
    pub since: Option<i64>,
    /// With `since` only: the rows of this project (the `project_id` in their detail).
    pub project: Option<Uuid>,
}

pub async fn audit(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Query(q): Query<AuditQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    if let Some(since) = q.since {
        // Oldest first, background jobs included. `last_id` is read before the rows, so `next`
        // never moves past a row that this query could see. `next` is the cursor for the
        // next call: the last row when more rows wait, otherwise the newer of `last_id` and the
        // last row. A filtered poll that finds no rows still moves on.
        let limit = q.limit.unwrap_or(100).clamp(1, 200);
        let last_id = pdm_db::last_audit_id(&state.pool, org).await?;
        let events = pdm_db::list_audit_since(&state.pool, org, since, limit, q.project).await?;
        let has_more = events.len() >= limit as usize;
        let last_row = events.last().map(|ev| ev.id);
        let next = if has_more {
            last_row.unwrap_or(last_id)
        } else {
            last_row.map_or(last_id, |row| row.max(last_id))
        };
        return Ok(serde_json::json!({
            "events": events,
            "last_id": last_id,
            "has_more": has_more,
            "next": next,
        })
        .into());
    }
    let limit = q.limit.unwrap_or(50).min(200);
    let events = pdm_db::list_audit(&state.pool, org, q.item, limit).await?;
    Ok(serde_json::json!({ "events": events }).into())
}

/// GET /home — dashboard aggregate: KPIs + recent audit + my approvals +
/// active jobs in one round trip.
pub async fn home(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_user(&authed)?.clone();
    let data = pdm_db::home_dashboard(&state.pool, org, user.id).await?;
    Ok(serde_json::json!(data).into())
}

// ── Properties ──────────────────────────────────────────────────────────

/// GET /items/{item_id}/properties
pub async fn get_properties(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    owned_item(&state, require_org(&authed), item_id).await?;
    let props = pdm_db::list_properties(&state.pool, item_id).await?;
    Ok(serde_json::json!({ "properties": props }).into())
}

/// PUT /items/{item_id}/properties/{key}. A change of the value or its type records
/// `item.property_set`. A write with the same value and type records nothing.
///
/// The `erp.*` keys belong to the ERP (issue #156 part 3): an integration token writes them
/// only, with the `erp.write` scope; a user token (which carries `full`) writes any key, as
/// before.
pub async fn set_property(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path((item_id, key)): Path<(Uuid, String)>,
    Json(body): Json<SetPropertyReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    // An editor user, or an integration token with `erp.write` and no user behind it.
    let writer = erp_writeback::require_writer(&authed)?;
    if writer.is_none() && !key.starts_with("erp.") {
        return Err(AppError(PdmError::Forbidden(
            "an integration token writes erp.* properties only".into(),
        )));
    }
    let value_type = body.value_type.unwrap_or_else(|| "text".to_string());
    let prop = pdm_db::set_property(
        &state.pool,
        org,
        item_id,
        &key,
        &value_type,
        &body.value,
        writer,
    )
    .await?;
    Ok(serde_json::json!({ "property": prop }).into())
}

/// DELETE /items/{item_id}/properties/{key}: removes one property and answers
/// `{ property }`, the removed row. Records `item.property_deleted` with the key and the old
/// value. 404 when the item is not the organization's or has no such key.
///
/// An integration token deletes `erp.*` keys only, with the `erp.write` scope (issue #156
/// part 3); a user token deletes any key, as before.
pub async fn delete_property(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path((item_id, key)): Path<(Uuid, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let writer = erp_writeback::require_writer(&authed)?;
    if writer.is_none() && !key.starts_with("erp.") {
        return Err(AppError(PdmError::Forbidden(
            "an integration token deletes erp.* properties only".into(),
        )));
    }
    owned_item(&state, org, item_id).await?;
    let prop = pdm_db::delete_property(&state.pool, org, item_id, &key, writer).await?;
    Ok(serde_json::json!({ "property": prop }).into())
}

// ── Part documents (issue #83) ───────────────────────────────────────────
//
// A part's documents come in two kinds. An owned document is stored under the part: it is an
// item of its own (so it has versions, a preview and a page of its own) that the part's file
// list shows and that goes with the part when it is deleted. A shared document is kept in one
// managed place and linked from parts by its id, so moving it keeps every link working and its
// where-used lists every part that links to it. A release pins the exact version of every
// document of the released part (see `release_documents`).

/// GET /items/{item_id}/documents — the part's file list: the documents it owns and the shared
/// documents linked to it, each with the head version of its file. Any member who can open the
/// item can read it.
pub async fn list_item_documents(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    owned_item(&state, org, item_id).await?;
    let documents = pdm_db::list_part_documents(&state.pool, org, item_id).await?;
    Ok(serde_json::json!({ "documents": documents }).into())
}

/// The body of `POST /items/{item_id}/documents`. The bytes go up first (`PUT /blobs`); this
/// names them as a document the part owns.
#[derive(Deserialize)]
pub struct CreateDocumentReq {
    pub filename: String,
    pub sha256: String,
    pub mime_type: Option<String>,
    pub description: Option<String>,
}

/// POST /items/{item_id}/documents — a document the part owns (issue #83). Upload the bytes
/// first (`PUT /blobs`), then name them here: the document becomes an item stored under the
/// part, with its first version. It is hidden from the item lists, browsed from the part's file
/// list, and a release of the part pins its version.
pub async fn create_item_document(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
    Json(body): Json<CreateDocumentReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, "editor")?.clone();
    require_item_in_org(&state, org, item_id).await?;
    pdm_core::check_name("File", &body.filename)?;
    // The blob must exist and verify, as a check-in requires (routes.rs checkin).
    let blob = pdm_db::get_blob_by_sha(&state.pool, org, &body.sha256)
        .await?
        .ok_or_else(|| AppError(PdmError::IntegrityMismatch {
            expected: body.sha256.clone(),
            actual: "not_found".into(),
        }))?;
    state.store.verify_by_sha(&body.sha256).await.map_err(|e| {
        AppError(PdmError::IntegrityMismatch {
            expected: body.sha256.clone(),
            actual: e.to_string(),
        })
    })?;
    // The document gets its own part number, in the DOC category like every document.
    let prefixes = pdm_db::list_part_number_prefixes(&state.pool, org).await?;
    let prefix = pdm_core::prefix_for_category(&prefixes, "DOC");
    let seq = pdm_db::next_part_number(&state.pool, org, &prefix).await?;
    let part_number = pdm_core::generate_part_number(&prefix, seq);
    let mime = body
        .mime_type
        .clone()
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let description = body.description.clone().unwrap_or_default();
    let document = pdm_db::create_owned_document(
        &state.pool,
        org,
        item_id,
        user.id,
        &part_number,
        &description,
        "DOC",
        &body.filename,
        &mime,
        blob.id,
    )
    .await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "item.document_added",
        "item",
        Some(item_id),
        Some(serde_json::json!({
            "document_id": document.document_id,
            "part_number": document.part_number,
            "filename": document.filename,
        })),
    )
    .await?;
    Ok(serde_json::json!({ "document": document }).into())
}

/// The body of `POST /items/{item_id}/document-links`.
#[derive(Deserialize)]
pub struct LinkDocumentReq {
    pub document_id: Uuid,
    /// What the document is to the part: "datasheet", "drawing", … "document" when empty.
    pub role: Option<String>,
}

/// POST /items/{item_id}/document-links — link a shared document to the part (issue #83). The
/// document is an item kept in one managed place; the link names it by its id, so moving the
/// document keeps the link working. The document's where-used lists every part that links to
/// it. Editors and admins.
pub async fn link_item_document(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
    Json(body): Json<LinkDocumentReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, "editor")?.clone();
    require_item_in_org(&state, org, item_id).await?;
    let role = document_link_role(body.role.as_deref())?;
    pdm_db::link_document(&state.pool, org, item_id, body.document_id, &role, user.id).await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "item.document_linked",
        "item",
        Some(item_id),
        Some(serde_json::json!({
            "document_id": body.document_id,
            "role": role,
        })),
    )
    .await?;
    Ok(serde_json::json!({ "linked": true, "role": role }).into())
}

/// The role of a document link: trimmed, "document" when empty, at most 64 characters.
fn document_link_role(role: Option<&str>) -> Result<String, AppError> {
    let role = role.unwrap_or("").trim();
    if role.is_empty() {
        return Ok("document".to_string());
    }
    if role.chars().count() > 64 {
        return Err(AppError(PdmError::Validation(
            "the document role must be 64 characters or fewer".into(),
        )));
    }
    Ok(role.to_string())
}

/// DELETE /items/{item_id}/document-links/{document_id} — unlink a shared document from the
/// part (issue #83). The document stays where it is; the other parts' links are untouched.
pub async fn unlink_item_document(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path((item_id, document_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, "editor")?.clone();
    require_item_in_org(&state, org, item_id).await?;
    pdm_db::unlink_document(&state.pool, org, item_id, document_id).await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "item.document_unlinked",
        "item",
        Some(item_id),
        Some(serde_json::json!({ "document_id": document_id })),
    )
    .await?;
    Ok(serde_json::json!({ "unlinked": true }).into())
}

/// DELETE /items/{item_id}/documents/{document_id} — delete a document the part owns (issue
/// #83). Only the part that owns the document can delete it; a document another part links to
/// is unlinked, not deleted. An archived document the part owns is deleted like any other. A
/// live checkout of the document refuses the delete, as it does for any item.
pub async fn delete_item_document(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path((item_id, document_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, "editor")?.clone();
    require_item_in_org(&state, org, item_id).await?;
    let (part_number, filename) =
        pdm_db::owned_document_record(&state.pool, org, item_id, document_id)
            .await?
            .ok_or_else(|| {
                AppError(PdmError::NotFound(format!(
                    "document {document_id} of item {item_id}"
                )))
            })?;
    pdm_db::delete_item(&state.pool, org, document_id).await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "item.document_deleted",
        "item",
        Some(item_id),
        Some(serde_json::json!({
            "document_id": document_id,
            "part_number": part_number,
            "filename": filename,
        })),
    )
    .await?;
    Ok(serde_json::json!({ "deleted": true }).into())
}

// ── Release ─────────────────────────────────────────────────────────────

/// POST /items/{item_id}/release: release the newest version, or the version the caller names
/// when it is the one sent out for approval.
///
/// `kind` is "production" (the default) or "preliminary". A preliminary release takes the next P
/// label and does not mark the item released. A typed label must match its kind (400 with reason
/// `label_kind` otherwise). A production release may name an older version that has a
/// preliminary release. It releases that version, also when a newer version exists.
///
/// The answer has `required_properties`: the check of the version against the organization's
/// rules (see `release_properties`). A release made at once checks the values that it stored. A
/// pending request reports the values now. It is null when the version is gone. A production
/// release of a strict organization is refused with 409 `properties_missing` when a value is
/// missing.
pub async fn release(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
    Json(body): Json<ReleaseReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, "editor")?.clone();
    let kind = release_kind(body.kind.as_deref())?;
    // A release that needs approval keeps the label and note as asked. No label (or an empty
    // one) means the next label at approval.
    let asked_label = body.label.clone().filter(|l| !l.trim().is_empty());
    if let Some(label) = &asked_label {
        let settings = pdm_db::get_revision_settings(&state.pool, org).await?;
        pdm_core::revision::check_typed_label_with_settings(&settings, kind, label).map_err(|message| {
            AppError(PdmError::BadRequestBecause {
                reason: "label_kind",
                message,
            })
        })?;
    }
    let asked_note = body.note.clone();
    require_item_in_org(&state, org, item_id).await?;

    let file = pdm_db::get_file(&state.pool, item_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("file not found".into())))?;
    let head = pdm_db::get_head_version(&state.pool, file.id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("no versions".into())))?;
    // The version that this release makes a release of. It is the head, unless the caller names
    // an older version that is in the approval flow (see the doc comment above).
    let (target_id, target_seq) = match body.version_id.filter(|v| *v != head.id) {
        None => (head.id, head.seq),
        Some(asked) => {
            let versions = pdm_db::list_versions(&state.pool, file.id).await?;
            let Some(seen) = versions.iter().find(|v| v.id == asked) else {
                return Err(AppError(PdmError::NotFound(format!("version {asked}"))));
            };
            // A production release promotes the version that was sent out for approval. pdm-db
            // refuses it when a newer version already has a production release. So the route
            // does not check that.
            let revisions = pdm_db::list_revisions(&state.pool, item_id).await?;
            let promotes = kind == pdm_core::revision::ReleaseKind::Production
                && revisions
                    .iter()
                    .any(|r| r.version_id == asked && r.kind == "preliminary");
            if !promotes {
                // Release only the version the caller looked at.
                return Err(AppError(PdmError::Conflict(format!(
                    "v{} is not the newest version: v{} was checked in after it. \
                     Look at v{}, then release again.",
                    seen.seq, head.seq, head.seq
                ))));
            }
            (seen.id, seen.seq)
        }
    };

    let note = body.note.unwrap_or_default();

    // Optional per-release approval gate (org setting "require_approval_on_release").
    // When gated, release() only creates a pending approval request (item -> in_review);
    // the revision + WIP -> Released flip happen on `POST /approvals/{id}/decide` approve.
    let gated = pdm_db::org_setting_bool(&state.pool, org, crate::release_approval::KEY).await?;
    if gated {
        // A strict organization refuses a production release now, while the request is made.
        // The approval checks it again.
        if kind == pdm_core::revision::ReleaseKind::Production
            && pdm_db::org_setting_text(&state.pool, org, pdm_db::RELEASE_BOM_CHECK_KEY)
                .await?
                .as_deref()
                == Some("strict")
            && let Some((_, lines)) = pdm_db::version_bom(&state.pool, org, target_id).await?
            && let Some(message) = pdm_db::bom_release_refusal(
                &lines,
                pdm_db::org_setting_bool(&state.pool, org, pdm_db::RELEASE_BOM_SKIP_PURCHASED_KEY)
                    .await?,
            )
        {
            return Err(AppError(PdmError::conflict_because("bom_unreleased", message)));
        }
        let assignees = body.assignee_ids.clone().unwrap_or_default();
        let assignees = if assignees.is_empty() {
            pdm_db::list_users(&state.pool, org)
                .await?
                .into_iter()
                .filter(|u| u.active && matches!(u.role.as_str(), "admin" | "editor"))
                .map(|u| u.id)
                .collect()
        } else {
            assignees
        };
        // Approving the request releases this version with this label and note. The request
        // and the item's move into review are stored together or not at all.
        let ask = pdm_db::ReleaseAsk {
            version_id: target_id,
            label: asked_label.as_deref(),
            note: asked_note.as_deref(),
            kind,
        };
        let request = pdm_db::create_approval_request(
            &state.pool,
            org,
            item_id,
            Some(user.id),
            &assignees,
            Some(&ask),
        )
        .await?;
        pdm_db::record_audit(
            &state.pool,
            org,
            Some(user.id),
            "",
            "item.release_requested",
            "item",
            Some(item_id),
            Some(serde_json::json!({
                "assignees": assignees,
                "kind": kind.as_str(),
                "version_seq": target_seq,
            })),
        )
        .await?;
        pdm_db::enqueue_outbox(
            &state.pool,
            org,
            "approval.requested",
            &serde_json::json!({
                "request_id": request.id,
                "item_id": item_id,
                "requested_by": user.id,
                "assignees": assignees,
                "kind": kind.as_str(),
            }),
        )
        .await?;
        // The values now. Approving the request checks the values that it stores.
        let required_properties =
            crate::release_properties::check_for_answer(&state, org, target_id, None).await?;
        return Ok(serde_json::json!({
            "status": "pending_approval",
            "approval_request": request,
            "required_properties": required_properties,
        })
        .into());
    }

    // No label (or a blank one): the release takes the next label, picked under the item lock.
    let revision = pdm_db::release_revision(
        &state.pool,
        org,
        item_id,
        asked_label.as_deref(),
        target_id,
        Some(user.id),
        &note,
        "alpha",
        kind,
    )
    .await?;

    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "item.release",
        "item",
        Some(item_id),
        Some(serde_json::json!({
            "revision": revision.label,
            "version_seq": target_seq,
            "kind": kind.as_str(),
        })),
    )
    .await?;
    pdm_db::enqueue_outbox(
        &state.pool,
        org,
        "item.released",
        &serde_json::json!({
            "item_id": item_id,
            "revision": revision.label,
            "version_seq": target_seq,
            "user_id": user.id,
            "revision_id": revision.id,
            "kind": kind.as_str(),
        }),
    )
    .await?;

    // The BOM that the release wrote (issue #220): its counts and warnings over all its lines.
    // The release is stored, so a delete of the item before this read gives null, not a 404.
    let skip_purchased =
        pdm_db::org_setting_bool(&state.pool, org, pdm_db::RELEASE_BOM_SKIP_PURCHASED_KEY).await?;
    let bom = pdm_db::release_bom(&state.pool, org, revision.id)
        .await?
        .map(|(_, lines)| {
            serde_json::json!({
                "lines": lines.iter().filter(|l| l.counted).count(),
                "counts": pdm_core::bom_counts(&lines, skip_purchased),
                "warnings": pdm_core::bom_warnings(&lines, skip_purchased),
            })
        });
    // The check of the values that the release stored. The release is already made, so this only
    // reports them. A strict organization would have refused a missing value before this point.
    let required_properties = crate::release_properties::check_for_answer(
        &state,
        org,
        target_id,
        revision.snapshot.as_ref(),
    )
    .await?;
    Ok(serde_json::json!({
        "revision": revision,
        "bom": bom,
        "required_properties": required_properties,
    })
    .into())
}

// ── Auth (login / logout) ───────────────────────────────────────────────

#[derive(Deserialize)]
pub struct LoginReq {
    pub username: String,
    pub password: String,
    pub org: Option<String>,
}

/// POST /auth/login — username/password login; issues a fresh web sign-in token, which ends
/// after an idle spell or at its lifetime (see `SessionLimits`).
///
/// The account's slot is taken before the password is checked, so attempts sent together cannot
/// all be checked before the first failure counts. An email in two organizations, with no
/// organization named, gets the answer that it exists in several (upstream's answer). Otherwise an
/// unknown account, an inactive one and one with no password get the same answer and the same
/// password-hashing work as a wrong password (see `security`).
pub async fn login(
    State(state): State<AppState>,
    Extension(ip): Extension<crate::security::ClientIp>,
    Json(body): Json<LoginReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    use crate::security::{self, FailureOutcome};
    let bad_credentials = AppError(PdmError::BadCredentials);
    let ip_key = security::ip_key(&ip);
    // A username or organization name too long for any account is not looked up. It counts
    // against the address only.
    let org_name_too_long = body.org.as_ref().is_some_and(|o| o.len() > security::MAX_ORG_NAME_BYTES);
    if body.username.len() > security::MAX_USERNAME_BYTES || org_name_too_long {
        security::check_ip_locked(&state, ip_key.as_deref()).await?;
        security::note_ip_failure(&state, ip_key.as_deref()).await?;
        return Err(bad_credentials);
    }
    security::check_ip_locked(&state, ip_key.as_deref()).await?;
    // The key is built from what the request states, so it never shows whether an account exists.
    let org = match &body.org {
        Some(org_name) => pdm_db::get_org_by_name(&state.pool, org_name).await?,
        None => None,
    };
    let key = match (&body.org, &org) {
        (None, _) => pdm_db::sign_in_key(&body.username, None),
        (Some(_), Some(org)) => pdm_db::sign_in_key(&body.username, Some(org.id)),
        (Some(org_name), None) => pdm_db::sign_in_key_org_name(&body.username, org_name),
    };
    // The account's slot is taken before any lookup or check. Attempts that arrive together take turns.
    let outcome = security::take_slot(&state, &key).await?;
    // A password longer than any we check is wrong. It is not looked up or hashed.
    let too_long = body.password.chars().nth(pdm_db::MAX_PASSWORD_CHARS).is_some();
    // The sign-in method comes in the same row as the account. An account on the company sign-in
    // has no password to check, so it takes the same path as an unknown account (see below).
    let mut users = if too_long {
        Vec::new()
    } else {
        pdm_db::get_login_candidates(&state.pool, &body.username).await?
    };
    if !too_long {
        match (&body.org, &org) {
            (None, _) if users.len() > 1 => {
                // Upstream's answer, kept. It is given before the password is checked, and it
                // counts against the address.
                security::note_ip_failure(&state, ip_key.as_deref()).await?;
                return Err(AppError(PdmError::BadRequest(format!(
                    "email '{}' exists in {} organizations; pass \"org\" to pick one",
                    body.username,
                    users.len()
                ))));
            }
            (None, _) => {}
            (Some(_), Some(org)) => users.retain(|c| c.user.org_id == org.id),
            (Some(_), None) => users.clear(),
        }
    }
    let known = users.into_iter().next();
    let company_sign_in = known.as_ref().is_some_and(|c| c.sign_in == "sso");
    let usable_hash = known
        .as_ref()
        .filter(|c| c.user.active && !company_sign_in)
        .and_then(|c| c.user.password_hash.as_deref())
        .filter(|h| !h.is_empty());
    let verified = if too_long {
        false
    } else {
        match usable_hash {
            Some(hash) => pdm_db::verify_password(&body.password, hash)?,
            None => {
                // The same work as a real check, so the time does not show whether the account exists.
                let _ = pdm_db::verify_password(&body.password, security::dummy_hash());
                false
            }
        }
    };
    let user = match (verified, known) {
        (true, Some(candidate)) => candidate.user,
        (_, known) => {
            security::note_ip_failure(&state, ip_key.as_deref()).await?;
            let event = match &outcome {
                FailureOutcome::Counted => None,
                FailureOutcome::Locked { secs, failures } => Some((
                    "user.sign_in_locked",
                    serde_json::json!({ "failures": failures, "wait_secs": secs }),
                )),
                FailureOutcome::Held { failures } => {
                    Some(("user.sign_in_held", serde_json::json!({ "failures": failures })))
                }
            };
            // The audit row is written in the background, so a known account gets the same answer
            // and the same time as an unknown one. A failed write is logged, not returned.
            if let (Some(c), Some((action, detail))) = (&known, event) {
                let u = &c.user;
                let pool = state.pool.clone();
                let (org_id, user_id) = (u.org_id, u.id);
                tokio::spawn(async move {
                    if let Err(e) = pdm_db::record_audit(&pool, org_id, None, "", action, "user", Some(user_id), Some(detail)).await {
                        tracing::warn!(error = %e, "sign-in throttle: audit row not written");
                    }
                });
            }
            return Err(bad_credentials);
        }
    };
    // Only the key this request used is cleared. The no-organization key may be shared with
    // another organization's user who has the same email.
    pdm_db::clear_sign_in_failures(&state.pool, &key).await?;

    let token_value = format!("pdm_{}", Uuid::new_v4());
    let token_hash = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(token_value.as_bytes());
        hex::encode(h.finalize())
    };
    // A web sign-in, which ends after an idle spell or at its lifetime (unlike API tokens).
    // The session is made only while the account can still sign in with its password. A move to the
    // company sign-in that committed after the check above refuses here, as a wrong password does.
    if !pdm_db::create_web_session_token_if(&state.pool, user.org_id, user.id, &token_hash, "password").await? {
        security::note_ip_failure(&state, ip_key.as_deref()).await?;
        return Err(bad_credentials);
    }
    let org = pdm_db::get_org_by_id(&state.pool, user.org_id)
        .await?
        .ok_or_else(|| AppError(PdmError::Internal("org not found".into())))?;

    pdm_db::record_audit(
        &state.pool,
        user.org_id,
        Some(user.id),
        "",
        "user.login",
        "user",
        Some(user.id),
        None,
    )
    .await?;

    Ok(serde_json::json!({
        "token": token_value,
        "user": user,
        "org": org,
        "password_min_length": state.auth.password.rules.min_chars,
    })
    .into())
}

/// POST /auth/logout — delete the caller's token. Idempotent.
pub async fn logout(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    pdm_db::delete_token(&state.pool, authed.token_id).await?;
    Ok(serde_json::json!({ "ok": true }).into())
}

// ── Device sign-in for desktop clients ─────────────────────────────────────

/// How long a device sign-in request waits for approval.
const DEVICE_LOGIN_MINUTES: i64 = 10;
/// Requests allowed to wait at once. This caps the public start route.
const DEVICE_LOGIN_MAX_PENDING: i64 = 500;
/// Letters and digits that do not look alike. The user compares the code, so the alphabet leaves out
/// 0, 1, O, I, U, A, E and Y.
const USER_CODE_ALPHABET: &[u8] = b"BCDFGHJKLMNPQRSTVWXZ23456789";

#[derive(Deserialize)]
pub struct DeviceStartReq {
    pub client: Option<String>,
}

#[derive(Deserialize)]
pub struct DeviceTokenReq {
    pub device_code: String,
}

fn sha256_text(s: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(s.as_bytes()))
}

/// The client's own description of itself. An unauthenticated caller sends it, and the portal
/// shows it. It is one line of printable text, at most 80 characters.
fn clean_client(raw: Option<&str>) -> String {
    raw.unwrap_or_default().chars().filter(|c| !c.is_control()).take(80).collect::<String>().trim().to_string()
}

/// A user code in the form `XXXX-XXXX`, from [`USER_CODE_ALPHABET`].
fn new_user_code() -> String {
    use rand::Rng;
    let mut rng = rand::rng();
    let mut code = String::with_capacity(9);
    for i in 0..8 {
        if i == 4 {
            code.push('-');
        }
        code.push(char::from(USER_CODE_ALPHABET[rng.random_range(0..USER_CODE_ALPHABET.len())]));
    }
    code
}

fn normal_user_code(code: &str) -> String {
    code.trim().to_ascii_uppercase()
}

/// POST /auth/device/start. Public. Starts a sign-in request. The client keeps `device_code` to
/// itself and shows `user_code`. The user approves the code in the portal at `/?device=<user_code>`.
/// The request expires in 10 minutes.
///
/// Every start counts on the address's own counter ([`crate::security::device_ip_key`]). The
/// address is refused while it waits after too many failures, as with failed sign-ins. The
/// global cap on waiting requests still applies.
pub async fn device_start(
    State(state): State<AppState>,
    Extension(ip): Extension<crate::security::ClientIp>,
    Json(body): Json<DeviceStartReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let ip_key = crate::security::device_ip_key(&ip);
    crate::security::check_ip_locked(&state, ip_key.as_deref()).await?;
    crate::security::note_ip_failure(&state, ip_key.as_deref()).await?;
    let client = clean_client(body.client.as_deref());
    let mut secret = [0u8; 32];
    {
        use rand::RngCore;
        rand::rng().fill_bytes(&mut secret);
    }
    let device_code = hex::encode(secret);
    for _ in 0..5 {
        let user_code = new_user_code();
        match pdm_db::start_device_login(
            &state.pool,
            &sha256_text(&device_code),
            &user_code,
            &client,
            DEVICE_LOGIN_MINUTES,
            DEVICE_LOGIN_MAX_PENDING,
        )
        .await
        {
            Ok(()) => {
                return Ok(Json(serde_json::json!({
                    "device_code": device_code,
                    "user_code": user_code,
                    "expires_in": DEVICE_LOGIN_MINUTES * 60,
                    "interval": 3,
                })));
            }
            Err(PdmError::Db(e))
                if e.as_database_error().and_then(|d| d.constraint()) == Some("device_logins_user_code_key") =>
            {
                continue;
            }
            Err(e) => return Err(AppError(e)),
        }
    }
    Err(AppError(PdmError::Internal("could not pick a free sign-in code".into())))
}

/// POST /auth/device/token. Public. The client polls with its device code.
/// 409 `authorization_pending` while the user has not decided. 403 when the user refused. 404
/// `expired` when the request is unknown, expired or already collected. 200 with the token, once,
/// after approval.
pub async fn device_token(
    State(state): State<AppState>,
    Json(body): Json<DeviceTokenReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let token_value = format!("pdm_{}", Uuid::new_v4());
    match pdm_db::collect_device_login(
        &state.pool,
        &sha256_text(body.device_code.trim()),
        &sha256_text(&token_value),
        state.device_token_days,
    )
    .await?
    {
        pdm_db::DeviceCollect::Signed { org_id, user, token_id, expires_at } => {
            pdm_db::record_audit(
                &state.pool,
                org_id,
                Some(user.id),
                "",
                "auth.device_sign_in",
                "token",
                Some(token_id),
                None,
            )
            .await?;
            Ok(Json(serde_json::json!({
                "token": token_value,
                "expires_at": expires_at,
                "user": { "id": user.id, "email": user.email, "display_name": user.display_name },
            })))
        }
        pdm_db::DeviceCollect::Pending => Err(AppError(PdmError::conflict_because(
            "authorization_pending",
            "Waiting for the code to be approved in the portal.",
        ))),
        pdm_db::DeviceCollect::Denied => Err(AppError(PdmError::Forbidden(
            "The sign-in was refused in the portal.".into(),
        ))),
        pdm_db::DeviceCollect::Gone => Err(AppError(PdmError::not_found_because(
            "expired",
            "This sign-in request expired or was already used. Start again.",
        ))),
    }
}

/// GET /auth/device/{user_code}. A request that waits for a decision, for the portal's prompt.
pub async fn device_show(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(user_code): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_user(&authed)?;
    let waiting = pdm_db::waiting_device_login(&state.pool, &normal_user_code(&user_code))
        .await?
        .ok_or_else(|| {
            AppError(PdmError::not_found_because("expired", "No sign-in request waits with this code."))
        })?;
    Ok(Json(serde_json::json!(waiting)))
}

/// POST /auth/device/{user_code}/approve. Signs the desktop client in as the caller.
pub async fn device_approve(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(user_code): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    device_decide(&state, &authed, &user_code, true).await
}

/// POST /auth/device/{user_code}/deny. Refuses the desktop client's request.
pub async fn device_deny(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(user_code): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    device_decide(&state, &authed, &user_code, false).await
}

async fn device_decide(
    state: &AppState,
    authed: &Authed,
    user_code: &str,
    approve: bool,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(authed);
    let user = require_user(authed)?.clone();
    let code = normal_user_code(user_code);
    if !pdm_db::decide_device_login(&state.pool, &code, user.id, approve).await? {
        return Err(AppError(PdmError::not_found_because(
            "expired",
            "No sign-in request waits with this code.",
        )));
    }
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        if approve { "auth.device_approved" } else { "auth.device_denied" },
        "device_login",
        None,
        Some(serde_json::json!({ "user_code": code })),
    )
    .await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// GET /me/tokens. The caller's own tokens: names, dates and the token this request used. Never
/// the token values.
pub async fn my_tokens(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_user(&authed)?;
    let tokens = pdm_db::list_own_tokens(&state.pool, user.id).await?;
    Ok(Json(serde_json::json!({ "tokens": tokens, "current": authed.token_id })))
}

/// DELETE /me/tokens/{token_id}. Revokes one of the caller's own tokens, for example after a lost
/// PC.
pub async fn revoke_my_token(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(token_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_user(&authed)?.clone();
    if !pdm_db::delete_own_token(&state.pool, user.id, token_id).await? {
        return Err(AppError(PdmError::NotFound(format!("token {token_id}"))));
    }
    pdm_db::record_audit(&state.pool, org, Some(user.id), "", "auth.token_revoked", "token", Some(token_id), None)
        .await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

// ── Users / Admin ───────────────────────────────────────────────────────

/// Roles in rank order: each may do everything the ones before it may. Operators record what
/// happens on the shop floor (production and print job status, inspections); editors change
/// the vault, libraries and manufacturing records; admins manage users and settings.
const ROLE_LEVEL: &[(&str, u8)] = &[("viewer", 0), ("operator", 1), ("editor", 2), ("admin", 3)];

fn role_level(role: &str) -> u8 {
    ROLE_LEVEL
        .iter()
        .find(|(r, _)| *r == role)
        .map(|(_, l)| *l)
        .unwrap_or(0)
}

pub(crate) fn require_role<'a>(authed: &'a Authed, min_role: &str) -> Result<&'a pdm_core::User, AppError> {
    let user = require_user(authed)?;
    let min = role_level(min_role);
    if role_level(&user.role) < min {
        return Err(AppError(PdmError::Forbidden(format!(
            "requires role '{}' but user has '{}'",
            min_role, user.role
        ))));
    }
    Ok(user)
}

#[derive(Deserialize)]
pub struct CreateUserReq {
    pub email: String,
    pub display_name: Option<String>,
    pub role: Option<String>,
    pub password: Option<String>,
    /// "staff" (the default) or "outside".
    pub kind: Option<String>,
}

/// The account kind and role for a new user. Staff get the role asked for, or editor. An outside
/// account always has the viewer role.
fn kind_and_role(body: &CreateUserReq) -> Result<(&str, &str), AppError> {
    let kind = body.kind.as_deref().unwrap_or("staff");
    match kind {
        "staff" => Ok((kind, body.role.as_deref().unwrap_or("editor"))),
        "outside" => match body.role.as_deref().unwrap_or("viewer") {
            "viewer" => Ok((kind, "viewer")),
            other => Err(AppError(PdmError::Validation(format!(
                "outside accounts have the viewer role, not '{other}'"
            )))),
        },
        other => Err(AppError(PdmError::Validation(format!(
            "invalid account kind '{other}'. Use staff or outside."
        )))),
    }
}

/// POST /users — admin creates a user in the current org (optional password).
pub async fn create_user_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<CreateUserReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let admin = require_role(&authed, "admin")?;
    let org = require_org(&authed);
    let (kind, role) = kind_and_role(&body)?;
    let display = body.display_name.as_deref().unwrap_or("");
    let password_given = body.password.as_deref().is_some_and(|p| !p.is_empty());
    let sign_in =
        new_account_sign_in(kind, state.oidc.is_some(), password_given).map_err(|_| sso_no_password_refusal())?;
    let hash = match body.password.as_deref() {
        // A company sign-in account gets no password hash.
        _ if sign_in == "sso" => None,
        Some(pw) if pw.chars().nth(pdm_db::MAX_PASSWORD_CHARS).is_some() => {
            return Err(AppError(PdmError::BadRequest("a password has at most 1024 characters".into())));
        }
        Some(pw) => {
            if let Some(problem) = pdm_core::password_problem(pw, &state.auth.password.rules, &body.email) {
                return Err(AppError(PdmError::Validation(problem)));
            }
            Some(pdm_db::hash_password(pw)?)
        }
        None => None,
    };
    let user = pdm_db::create_user_of_kind(
        &state.pool,
        org,
        &body.email,
        display,
        role,
        hash.as_deref(),
        kind,
        sign_in,
    )
    .await?;
    scim_relink_after_change(&state, org).await;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(admin.id),
        "",
        "user.created",
        "user",
        Some(user.id),
        Some(serde_json::json!({ "email": user.email, "role": role, "kind": kind, "sign_in": sign_in })),
    )
    .await?;
    Ok(serde_json::json!({ "user": user_answer(&state, &user).await?, "kind": kind }).into())
}

/// The answer when a password link needs the portal address first.
const PORTAL_ADDRESS_NEEDED: &str = "set the portal address in Settings > Mail first, because the link points to it";

/// POST /users/invite: create a user and mail them a one-time link to choose a password. The user
/// is made with no password. The link works for `PDM_INVITE_LINK_HOURS`.
pub async fn invite_user_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<CreateUserReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let admin = require_role(&authed, "admin")?;
    let org = require_org(&authed);
    let raw = pdm_db::get_mail_settings(&state.pool, org).await?;
    let mail = crate::mail::MailSettings::from_json(&raw);
    if !mail.configured() {
        return Err(AppError(PdmError::BadRequest(
            "mail server is not configured — set it in Settings".into(),
        )));
    }
    // The link needs the portal address. It is checked before the account exists, so a refusal
    // creates nothing.
    if mail.portal_link("").is_none() {
        return Err(AppError(PdmError::BadRequest(PORTAL_ADDRESS_NEEDED.into())));
    }
    // The secrets are opened before the account exists, so a refused key creates nothing.
    let sendable = crate::mail_oauth_routes::sendable(&state, org, &mail).await?;
    let (kind, role) = kind_and_role(&body)?;
    let display = body.display_name.as_deref().unwrap_or("");
    let org_name = org_name_of(&state, org).await?;
    // A staff invitation with company sign-in on makes a company sign-in account and mails a notice,
    // not a password link.
    let sign_in = new_account_sign_in(kind, state.oidc.is_some(), false).map_err(|_| sso_no_password_refusal())?;
    let user = pdm_db::create_user_of_kind(&state.pool, org, &body.email, display, role, None, kind, sign_in).await?;
    scim_relink_after_change(&state, org).await;
    if sign_in == "sso" {
        let sent = mail_sso_notice(&state, &mail, &sendable, &user).await;
        record_invite(&state, org, admin.id, &user, role, kind, sent.is_ok()).await?;
        return match sent {
            Ok(()) => Ok(serde_json::json!({ "user": user, "kind": kind, "emailed": true }).into()),
            // The account exists already. The notice is the only mail, so the answer names the sign-in.
            Err(AppError(e)) => Err(AppError(PdmError::Internal(format!(
                "user created but the notice email failed: {e}. Fix mail in Settings. They can sign in with the company sign-in at the portal address."
            )))),
        };
    }
    // Making the link is not a mail step: a failure here keeps its own error.
    let (expires, link) = match new_password_link(&state, &mail, &user, "invite", Some(admin.id)).await {
        Ok(made) => made,
        Err(e) => {
            record_invite(&state, org, admin.id, &user, role, kind, false).await?;
            return Err(e);
        }
    };
    let (subject, text) = link_mail(&org_name, &user, "invite", expires, &link);
    let sent = crate::mail::send_mail(&sendable, &user.email, &subject, &text).await;
    record_invite(&state, org, admin.id, &user, role, kind, sent.is_ok()).await?;
    match sent {
        Ok(()) => Ok(serde_json::json!({ "user": user, "kind": kind, "emailed": true, "link_expires_at": expires }).into()),
        // Only the mail failed. The account exists already, so the answer says so and names the next step.
        Err(e) => Err(AppError(PdmError::Internal(format!(
            "user created but the invite email failed: {e}. Fix mail in Settings, then send a new link from Administration."
        )))),
    }
}

/// Mails a company sign-in account the notice that replaces a password link. The notice holds no
/// link and no password. `sendable` is resolved by the caller, as for links.
async fn mail_sso_notice(
    state: &AppState,
    mail: &crate::mail::MailSettings,
    sendable: &crate::mail::SendableMail,
    user: &pdm_core::User,
) -> Result<(), AppError> {
    let portal = mail
        .portal_link("")
        .map(|l| l.trim_end_matches('#').to_string())
        .unwrap_or_default();
    let button = state
        .oidc
        .as_ref()
        .map_or_else(|| crate::oidc_config::DEFAULT_BUTTON.to_owned(), |s| s.config.button.clone());
    let name = match user.display_name.trim() {
        "" => user.email.as_str(),
        name => name,
    };
    let text = crate::mail::sso_invite_body(name, &portal, &button);
    crate::mail::send_mail(sendable, &user.email, "Your PDM account", &text).await?;
    Ok(())
}

/// The refusal for an account on the company sign-in that is given a password.
pub(crate) fn sso_account_refusal() -> AppError {
    AppError(PdmError::conflict_because(SSO_ACCOUNT_REASON, SSO_ACCOUNT_MESSAGE))
}

/// The refusal for a password sent with a new staff account while company sign-in is on.
fn sso_no_password_refusal() -> AppError {
    AppError(PdmError::conflict_because(SSO_NO_PASSWORD_REASON, SSO_NO_PASSWORD_MESSAGE))
}

/// `error.reason` of every refusal that says the account uses the company sign-in.
pub(crate) const SSO_ACCOUNT_REASON: &str = "sso_account";
/// The message of [`SSO_ACCOUNT_REASON`].
pub(crate) const SSO_ACCOUNT_MESSAGE: &str =
    "This account uses the company sign-in. Its password lives in the company account.";
/// `error.reason` for a password sent with a new staff account while company sign-in is on.
pub(crate) const SSO_NO_PASSWORD_REASON: &str = "sso_account_no_password";
/// The message of [`SSO_NO_PASSWORD_REASON`].
pub(crate) const SSO_NO_PASSWORD_MESSAGE: &str = "Staff accounts use the company sign-in. Leave the password empty.";

/// How a new account signs in. With company sign-in on, a staff account is `sso` and takes no
/// password. Any other account is `password`. `Err` holds the reason for a password given to a
/// company sign-in account.
pub(crate) fn new_account_sign_in(
    kind: &str,
    sso_on: bool,
    password_given: bool,
) -> Result<&'static str, &'static str> {
    if kind != "staff" || !sso_on {
        return Ok("password");
    }
    if password_given {
        return Err(SSO_NO_PASSWORD_REASON);
    }
    Ok("sso")
}

// ── Leaver sync (SCIM) ───────────────────────────────────────────────────

/// Runs the SCIM link rule for the organization after a change that can link a user: a user made
/// or invited, a user moved to the company sign-in, a confirmed company link. Does nothing when SCIM
/// is off or the organization is not the one `PDM_OIDC_ORG` names. A failure logs at warn and never
/// fails the request that made the change.
pub(crate) async fn scim_relink_after_change(state: &AppState, org: Uuid) {
    let Some(config) = state.scim.as_ref() else {
        return;
    };
    match pdm_db::find_org_id_by_name(&state.pool, &config.org_name).await {
        Ok(Some(scim_org)) if scim_org == org => {}
        Ok(_) => return,
        Err(_) => {
            tracing::warn!("SCIM link check skipped: the organization lookup failed");
            return;
        }
    }
    let issuer = config.issuer.clone();
    if crate::scim::scim_relink(&state.pool, org, Some(issuer.as_str())).await.is_err() {
        tracing::warn!("SCIM link check failed after a user change");
    }
}

/// GET /scim/status (admin): whether leaver sync is on, the mirror rows with no PDM user, and the
/// active company sign-in users that no mirror row covers.
pub async fn scim_status_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "admin")?;
    let org = require_org(&authed);
    // Off unless SCIM is on and the caller's org is the SCIM org (PDM_OIDC_ORG), so another org's
    // admin never sees this org's rows as uncovered.
    let Some(config) = state.scim.as_ref() else {
        return Ok(Json(serde_json::json!({ "enabled": false })));
    };
    match pdm_db::find_org_id_by_name(&state.pool, &config.org_name).await? {
        Some(scim_org) if scim_org == org => {}
        _ => return Ok(Json(serde_json::json!({ "enabled": false }))),
    }
    // The provider sends a change only when its own diff finds one, so the card links the rows first.
    scim_relink_after_change(&state, org).await;
    let unlinked = pdm_db::list_unlinked_scim_users(&state.pool, org).await?;
    let uncovered = pdm_db::list_uncovered_sso_users(&state.pool, org).await?;
    Ok(Json(scim_status_json(&unlinked, &uncovered)))
}

/// The answer of `GET /scim/status` when SCIM is on. No ids of mirror rows, only the fields the
/// admin page shows (uncovered users carry their PDM id).
fn scim_status_json(unlinked: &[pdm_db::ScimUser], uncovered: &[pdm_db::ScimUncoveredUser]) -> serde_json::Value {
    let unlinked: Vec<serde_json::Value> = unlinked
        .iter()
        .map(|row| serde_json::json!({ "user_name": row.user_name, "email": row.email, "active": row.active }))
        .collect();
    let uncovered: Vec<serde_json::Value> = uncovered
        .iter()
        .map(|user| serde_json::json!({ "id": user.id, "email": user.email, "display_name": user.display_name }))
        .collect();
    serde_json::json!({ "enabled": true, "unlinked": unlinked, "uncovered": uncovered })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod scim_status_tests {
    use super::*;
    use chrono::Utc;

    #[test]
    fn status_lists_unlinked_rows_and_uncovered_users() {
        let now = Utc::now();
        let row = pdm_db::ScimUser {
            id: Uuid::new_v4(),
            org_id: Uuid::new_v4(),
            external_id: None,
            user_name: "jdoe".into(),
            email: Some("jdoe@example.test".into()),
            active: false,
            linked_user_id: None,
            created_at: now,
            updated_at: now,
        };
        let uncovered = pdm_db::ScimUncoveredUser {
            id: Uuid::new_v4(),
            email: "kim@example.test".into(),
            display_name: "Kim".into(),
        };
        let out = scim_status_json(&[row], &[uncovered]);
        assert_eq!(out["enabled"], true);
        assert_eq!(out["unlinked"][0]["user_name"], "jdoe");
        assert_eq!(out["unlinked"][0]["active"], false);
        assert!(out["unlinked"][0].get("id").is_none());
        assert_eq!(out["uncovered"][0]["display_name"], "Kim");
        assert!(out["uncovered"][0].get("id").is_some());
    }

    #[test]
    fn status_with_no_rows_has_empty_lists() {
        let out = scim_status_json(&[], &[]);
        assert_eq!(out["unlinked"].as_array().map(Vec::len), Some(0));
        assert_eq!(out["uncovered"].as_array().map(Vec::len), Some(0));
    }
}

/// The audit row of an invitation. `emailed` is false when the link or its mail failed.
async fn record_invite(
    state: &AppState,
    org: Uuid,
    admin: Uuid,
    user: &pdm_core::User,
    role: &str,
    kind: &str,
    emailed: bool,
) -> Result<(), AppError> {
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(admin),
        "",
        "user.invited",
        "user",
        Some(user.id),
        Some(serde_json::json!({ "email": user.email, "role": role, "kind": kind, "emailed": emailed })),
    )
    .await?;
    Ok(())
}

/// The organization's name for a mail. A missing one gives a generic name.
async fn org_name_of(state: &AppState, org: Uuid) -> Result<String, AppError> {
    Ok(pdm_db::get_org_by_id(&state.pool, org)
        .await?
        .map(|o| o.name)
        .unwrap_or_else(|| "your organization".into()))
}

// ── One-time password links ─────────────────────────────────────────────

/// A new link's token: 32 random bytes, hex encoded.
fn new_link_token() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// The SHA-256 of a link token, hex encoded. Only this is stored.
fn link_hash(token: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// A token as this server makes them: 64 hex characters. Anything else is unusable without a lookup.
fn well_formed_link_token(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit())
}

/// When a new link of this purpose stops working.
fn link_expiry(state: &AppState, purpose: &str) -> chrono::DateTime<chrono::Utc> {
    let now = chrono::Utc::now();
    if purpose == "invite" {
        now + chrono::Duration::hours(state.auth.invite_link_hours)
    } else {
        now + chrono::Duration::minutes(state.auth.reset_link_minutes)
    }
}

/// Store a new link for `user` and return when it stops working and the link itself. A new link
/// replaces the user's unused ones. The portal address must be set (see `PORTAL_ADDRESS_NEEDED`).
async fn new_password_link(
    state: &AppState,
    mail: &crate::mail::MailSettings,
    user: &pdm_core::User,
    purpose: &str,
    by: Option<Uuid>,
) -> Result<(chrono::DateTime<chrono::Utc>, String), AppError> {
    let token = new_link_token();
    let Some(link) = mail.portal_link(&format!("pw={token}")) else {
        return Err(AppError(PdmError::BadRequest(PORTAL_ADDRESS_NEEDED.into())));
    };
    let expires = link_expiry(state, purpose);
    pdm_db::create_password_link(&state.pool, user.id, user.org_id, purpose, &link_hash(&token), expires, by).await?;
    Ok((expires, link))
}

/// Make a one-time password link for `user` and mail it. Returns when it stops working.
async fn mail_password_link(
    state: &AppState,
    sendable: &crate::mail::SendableMail,
    user: &pdm_core::User,
    purpose: &str,
    by: Option<Uuid>,
) -> Result<chrono::DateTime<chrono::Utc>, AppError> {
    let org_name = org_name_of(state, user.org_id).await?;
    let (expires, link) = new_password_link(state, sendable.as_settings(), user, purpose, by).await?;
    let (subject, text) = link_mail(&org_name, user, purpose, expires, &link);
    crate::mail::send_mail(sendable, &user.email, &subject, &text).await?;
    Ok(expires)
}

/// The subject and text of a mail that carries a link of this purpose.
fn link_mail(
    org_name: &str,
    user: &pdm_core::User,
    purpose: &str,
    expires: chrono::DateTime<chrono::Utc>,
    link: &str,
) -> (String, String) {
    let until = expires.format("%Y-%m-%d %H:%M UTC").to_string();
    if purpose == "invite" {
        (
            format!("Invitation to {org_name} on Foundry PDM"),
            crate::mail::invite_link_body(org_name, &user.email, link, &until),
        )
    } else {
        (
            format!("Choose a new password for Foundry PDM ({org_name})"),
            crate::mail::reset_link_body(org_name, &user.email, link, &until),
        )
    }
}

#[derive(Deserialize)]
pub struct PasswordLinkReq {
    /// Mail the link (the default). `false` returns it, for the administrator to pass on by hand.
    pub send: Option<bool>,
}

/// POST /users/{user_id}/password-link: a one-time link for a user to choose a password (admin).
/// An invitation again for a user with no password yet, else a new-password link. The link is
/// mailed, or with `send: false` returned for the administrator to pass on. The link itself is
/// never logged or audited.
pub async fn create_password_link_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(user_id): Path<Uuid>,
    Json(body): Json<PasswordLinkReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let admin = require_role(&authed, "admin")?;
    let org = require_org(&authed);
    let target = pdm_db::get_user_by_id(&state.pool, user_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("user {user_id}"))))?;
    if target.org_id != org {
        return Err(AppError(PdmError::Forbidden("user not in this org".into())));
    }
    // A password link lets its holder choose the password, so it is a password change.
    require_may_manage(admin, &target)?;
    // A company sign-in account has no password to choose, so no link is made.
    if pdm_db::get_user_sign_in(&state.pool, target.id).await?.as_deref() == Some("sso") {
        return Err(sso_account_refusal());
    }
    if !target.active {
        return Err(AppError(PdmError::BadRequest("the account is disabled. Enable it first".into())));
    }
    let purpose = if target.password_hash.as_deref().is_some_and(|h| !h.is_empty()) { "reset" } else { "invite" };
    let mail = crate::mail::MailSettings::from_json(&pdm_db::get_mail_settings(&state.pool, org).await?);
    let send = body.send.unwrap_or(true);
    let (expires, link) = if send {
        if !mail.configured() {
            return Err(AppError(PdmError::BadRequest("mail is not configured. Set it in Settings".into())));
        }
        // The secrets are opened before the link row exists, so a refused key creates nothing.
        let sendable = crate::mail_oauth_routes::sendable(&state, org, &mail).await?;
        (mail_password_link(&state, &sendable, &target, purpose, Some(admin.id)).await?, None)
    } else {
        let (expires, link) = new_password_link(&state, &mail, &target, purpose, Some(admin.id)).await?;
        (expires, Some(link))
    };
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(admin.id),
        "",
        "user.password_link_made",
        "user",
        Some(user_id),
        Some(serde_json::json!({ "purpose": purpose, "emailed": send })),
    )
    .await?;
    Ok(serde_json::json!({ "purpose": purpose, "emailed": send, "expires_at": expires, "link": link }).into())
}

#[derive(Deserialize)]
pub struct PasswordLinkCheckReq {
    pub token: String,
}

#[derive(Deserialize)]
pub struct PasswordLinkUseReq {
    pub token: String,
    pub password: String,
}

/// The usable link for a token. Each failed try counts against the client's address (and waits
/// once there are too many). Every other case gets the same `link_unusable` answer: unknown, used,
/// expired, replaced, or an account that is off.
async fn usable_link(
    state: &AppState,
    ip_key: Option<&str>,
    token: &str,
) -> Result<pdm_db::PasswordLinkFound, AppError> {
    crate::security::check_ip_locked(state, ip_key).await?;
    // A link of a company sign-in account is refused, also one made before the move. The link is
    // marked used, so it can't be tried again.
    if well_formed_link_token(token) {
        let hash = link_hash(token);
        if pdm_db::password_link_sign_in(&state.pool, &hash).await?.as_deref() == Some("sso") {
            pdm_db::void_password_link(&state.pool, &hash).await?;
            return Err(sso_account_refusal());
        }
    }
    let found = if well_formed_link_token(token) {
        pdm_db::find_password_link(&state.pool, &link_hash(token)).await?
    } else {
        None
    };
    match found {
        Some(found) if found.active => Ok(found),
        _ => {
            crate::security::note_ip_failure(state, ip_key).await?;
            Err(AppError(PdmError::LinkUnusable))
        }
    }
}

/// Add `web_sessions_ended` to a password answer. It is set only when `PDM_PASSWORD_ENDS_SESSIONS`
/// is on, so the answer keeps its old shape otherwise.
fn with_web_sessions_ended(mut reply: serde_json::Value, web_sessions_ended: Option<u64>) -> serde_json::Value {
    if let Some(n) = web_sessions_ended {
        reply["web_sessions_ended"] = serde_json::json!(n);
    }
    reply
}

/// POST /auth/password-link/check: public. Says whose link this is and what it is for, for the
/// portal's page. Nothing else is said.
pub async fn password_link_check(
    State(state): State<AppState>,
    Extension(ip): Extension<crate::security::ClientIp>,
    Json(body): Json<PasswordLinkCheckReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let found = usable_link(&state, crate::security::link_ip_key(&ip).as_deref(), &body.token).await?;
    Ok(serde_json::json!({
        "email": found.email,
        "purpose": found.purpose,
        "password_min_length": state.auth.password.rules.min_chars,
    })
    .into())
}

/// POST /auth/password-link: public. Chooses a password with a one-time link. The password is
/// checked before the link is used, so a refused password leaves the link working. Using the link
/// sets the password, clears the user's sign-in throttle and ends the user's web sign-ins. It does
/// not sign in, so the person signs in with the new password.
pub async fn password_link_use(
    State(state): State<AppState>,
    Extension(ip): Extension<crate::security::ClientIp>,
    Json(body): Json<PasswordLinkUseReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let ip_key = crate::security::link_ip_key(&ip);
    let found = usable_link(&state, ip_key.as_deref(), &body.token).await?;
    // The same rule as `set_user_password_handler`.
    if body.password.chars().nth(pdm_db::MAX_PASSWORD_CHARS).is_some() {
        return Err(AppError(PdmError::BadRequest("a password has at most 1024 characters".into())));
    }
    if let Some(problem) = pdm_core::password_problem(&body.password, &state.auth.password.rules, &found.email) {
        return Err(AppError(PdmError::Validation(problem)));
    }
    let hash = pdm_db::hash_password(&body.password)?;
    let (link, web_sessions_ended) = match pdm_db::use_password_link(&state.pool, &link_hash(&body.token), &hash).await? {
        pdm_db::PasswordLinkUse::Done {
            link,
            web_sessions_ended,
        } => (link, web_sessions_ended),
        // The link was used or expired between the check and this use.
        pdm_db::PasswordLinkUse::Unusable => {
            crate::security::note_ip_failure(&state, ip_key.as_deref()).await?;
            return Err(AppError(PdmError::LinkUnusable));
        }
        // The account moved to the company sign-in after the link was made.
        pdm_db::PasswordLinkUse::SsoAccount => return Err(sso_account_refusal()),
    };
    pdm_db::clear_sign_in_failures_for_user(&state.pool, link.org_id, &found.email).await?;
    // The link already ends the account's web sign-ins. The count is reported when the setting is on.
    let web_sessions_ended = state.auth.password.ends_sessions.then_some(web_sessions_ended);
    let detail = match web_sessions_ended {
        Some(n) => serde_json::json!({ "purpose": link.purpose, "web_sessions_ended": n }),
        None => serde_json::json!({ "purpose": link.purpose }),
    };
    pdm_db::record_audit(
        &state.pool,
        link.org_id,
        Some(link.user_id),
        "",
        "user.password_set_by_link",
        "user",
        Some(link.user_id),
        Some(detail),
    )
    .await?;
    Ok(with_web_sessions_ended(serde_json::json!({ "ok": true, "email": found.email }), web_sessions_ended).into())
}

#[derive(Deserialize)]
pub struct CreateTokenReq {
    pub name: Option<String>,
}

/// GET /users
pub async fn list_users_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let users = pdm_db::list_users(&state.pool, org).await?;
    // Each account with its kind, from one query for the whole list.
    let kinds = pdm_db::user_kinds(&state.pool, org).await?;
    // Each account's sign-in method and company link. Three queries for the whole list, not one
    // per user.
    let methods = pdm_db::sign_in_methods(&state.pool, org).await?;
    let identities = pdm_db::list_org_identities(&state.pool, org).await?;
    let caller_is_admin = authed.user.as_ref().is_some_and(|u| u.role == "admin");
    let users: Vec<serde_json::Value> = users
        .iter()
        .map(|u| {
            let mut v = serde_json::json!(u);
            let kind = kinds.iter().find(|(id, _)| *id == u.id).map(|(_, k)| k.as_str());
            let sign_in = methods.iter().find(|(id, _)| *id == u.id).map_or("password", |(_, m)| m.as_str());
            let links: Vec<pdm_db::UserIdentity> =
                identities.iter().filter(|i| i.user_id == u.id).cloned().collect();
            if let Some(o) = v.as_object_mut() {
                o.insert("kind".into(), serde_json::json!(kind));
                o.extend(sign_in_fields(sign_in, &links));
            }
            hide_sso_link_fields(&mut v, caller_is_admin);
            v
        })
        .collect();
    Ok(serde_json::json!({ "users": users }).into())
}

/// POST /users/{user_id}/password — set a user's password (admin).
pub async fn set_user_password_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(user_id): Path<Uuid>,
    Json(body): Json<SetPasswordReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let admin = require_role(&authed, "admin")?;
    let org = require_org(&authed);
    let target = pdm_db::get_user_by_id(&state.pool, user_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("user {user_id}"))))?;
    if target.org_id != org {
        return Err(AppError(PdmError::Forbidden("user not in this org".into())));
    }
    require_may_manage(admin, &target)?;
    // An account on the company sign-in gets no password from an admin.
    if pdm_db::get_user_sign_in(&state.pool, user_id).await?.as_deref() == Some("sso") {
        return Err(sso_account_refusal());
    }
    if body.password.chars().nth(pdm_db::MAX_PASSWORD_CHARS).is_some() {
        return Err(AppError(PdmError::BadRequest("a password has at most 1024 characters".into())));
    }
    if let Some(problem) = pdm_core::password_problem(&body.password, &state.auth.password.rules, &target.email) {
        return Err(AppError(PdmError::Validation(problem)));
    }
    let hash = pdm_db::hash_password(&body.password)?;
    if !pdm_db::set_user_password(&state.pool, user_id, &hash).await? {
        return Err(sso_account_refusal());
    }
    // A new password voids the links sent before it.
    let links_voided = pdm_db::void_password_links(&state.pool, user_id).await?;
    // A new password ends a sign-in wait or hold on the account.
    let sign_in_cleared = pdm_db::clear_sign_in_failures_for_user(&state.pool, org, &target.email).await?;
    // The admin's own session stays. The account's other web sign-ins end, when the setting is on.
    let web_sessions_ended = if state.auth.password.ends_sessions {
        Some(pdm_db::delete_web_sessions(&state.pool, user_id, Some(authed.token_id)).await?)
    } else {
        None
    };
    let mut detail = serde_json::json!({ "sign_in_cleared": sign_in_cleared, "links_voided": links_voided });
    if let Some(n) = web_sessions_ended {
        detail["web_sessions_ended"] = serde_json::json!(n);
    }
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(admin.id),
        "",
        "user.password_set",
        "user",
        Some(user_id),
        Some(detail),
    )
    .await?;
    Ok(with_web_sessions_ended(serde_json::json!({ "ok": true }), web_sessions_ended).into())
}

/// DELETE /users/{user_id}/sign-in-lock: clear a user's failed sign-ins and any wait or hold they
/// caused (admin). `cleared` is false when there was nothing to clear.
pub async fn clear_sign_in_lock_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(user_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let admin = require_role(&authed, "admin")?;
    let org = require_org(&authed);
    let target = pdm_db::get_user_by_id(&state.pool, user_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("user {user_id}"))))?;
    if target.org_id != org {
        return Err(AppError(PdmError::Forbidden("user not in this org".into())));
    }
    require_may_manage(admin, &target)?;
    let cleared = pdm_db::clear_sign_in_failures_for_user(&state.pool, org, &target.email).await?;
    if cleared {
        pdm_db::record_audit(&state.pool, org, Some(admin.id), "", "user.sign_in_cleared", "user", Some(user_id), None)
            .await?;
    }
    Ok(serde_json::json!({ "cleared": cleared }).into())
}

#[derive(Deserialize)]
pub struct UpdateUserReq {
    pub display_name: Option<String>,
    pub role: Option<String>,
    pub active: Option<bool>,
}

/// PUT /users/{user_id} — admin edits a user's name, role, and active state.
pub async fn update_user_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(user_id): Path<Uuid>,
    Json(body): Json<UpdateUserReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let admin = require_role(&authed, "admin")?;
    let org = require_org(&authed);
    let target = pdm_db::get_user_by_id(&state.pool, user_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("user {user_id}"))))?;
    if target.org_id != org {
        return Err(AppError(PdmError::Forbidden("user not in this org".into())));
    }
    require_may_manage(admin, &target)?;
    let role = body.role.as_deref().unwrap_or(&target.role);
    if !matches!(role, "viewer" | "operator" | "editor" | "admin") {
        return Err(AppError(PdmError::Validation(format!(
            "invalid role '{role}'"
        ))));
    }
    // An outside account has the viewer role only.
    if role != "viewer" && pdm_db::user_kind(&state.pool, user_id).await?.as_deref() != Some("staff") {
        return Err(AppError(PdmError::Validation(
            "outside accounts have the viewer role. Make the account staff first.".into(),
        )));
    }
    let display = body.display_name.as_deref().unwrap_or(&target.display_name);
    let active = body.active.unwrap_or(target.active);
    let user = pdm_db::update_user_requested(
        &state.pool,
        org,
        user_id,
        display,
        role,
        active,
        state.oidc.is_some(),
        body.active,
    )
    .await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(admin.id),
        "",
        "user.updated",
        "user",
        Some(user_id),
        Some(serde_json::json!({ "display_name": display, "role": role, "active": active })),
    )
    .await?;
    Ok(serde_json::json!({ "user": user_answer(&state, &user).await? }).into())
}

#[derive(Deserialize)]
pub struct SetKindReq {
    pub kind: String,
}

/// PUT /users/{user_id}/kind: make an account staff or outside (admin). An outside account gets
/// the viewer role and sees only the projects it is a member of, which is none at first. A staff
/// account loses its memberships and sees every project. An administrator cannot change the kind
/// of their own account.
pub async fn set_user_kind_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(user_id): Path<Uuid>,
    Json(body): Json<SetKindReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let admin = require_role(&authed, "admin")?;
    let org = require_org(&authed);
    if admin.id == user_id {
        return Err(AppError(PdmError::Validation(
            "An administrator cannot change the kind of their own account.".into(),
        )));
    }
    let target = pdm_db::get_user_by_id(&state.pool, user_id)
        .await?
        .filter(|u| u.org_id == org)
        .ok_or_else(|| AppError(PdmError::NotFound(format!("user {user_id}"))))?;
    require_may_manage(admin, &target)?;
    // A host admin's account stays staff, because a host admin must be an active administrator.
    // Revoke host admin first.
    if target.is_host_admin && body.kind == "outside" {
        return Err(AppError(PdmError::Validation(
            "A host admin's account stays staff. Revoke host admin first.".into(),
        )));
    }
    // An account that signs in through the company must move back to a password first with
    // pdm-cli. An outside account always has a password.
    if body.kind == "outside" && pdm_db::get_user_sign_in(&state.pool, user_id).await?.as_deref() == Some("sso") {
        return Err(AppError(PdmError::Conflict(
            "Move this user back to a password with pdm-cli first.".into(),
        )));
    }
    let user = pdm_db::set_user_kind(&state.pool, org, user_id, &body.kind, state.oidc.is_some()).await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(admin.id),
        "",
        "user.kind_changed",
        "user",
        Some(user_id),
        Some(serde_json::json!({ "kind": body.kind, "role": user.role })),
    )
    .await?;
    Ok(Json(serde_json::json!({ "user": user_answer(&state, &user).await?, "kind": body.kind })))
}

// ── Company sign-in admin controls ───────────────────────────────────────

/// Why `PUT /users/{user_id}/sign-in` refuses a move (see [`sign_in_move`]).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SignInRefusal {
    /// The requested value is neither `sso` nor `password`.
    Value,
    /// Only pdm-cli moves a user back to a password.
    Password,
    /// Company sign-in is off on this server.
    SsoOff,
    /// Outside accounts always sign in with a password.
    Outside,
}

/// What `PUT /users/{user_id}/sign-in` does with a request: `Ok(true)` moves the user to the
/// company sign-in, `Ok(false)` finds the user there already.
pub(crate) fn sign_in_move(
    kind: &str,
    current: &str,
    requested: &str,
    sso_on: bool,
) -> Result<bool, SignInRefusal> {
    match requested {
        "sso" => {}
        "password" => return Err(SignInRefusal::Password),
        _ => return Err(SignInRefusal::Value),
    }
    if !sso_on {
        return Err(SignInRefusal::SsoOff);
    }
    if kind != "staff" {
        return Err(SignInRefusal::Outside);
    }
    Ok(current != "sso")
}

/// The company link of a user from its identity rows (`confirmed` per row): `none` with no row,
/// `pending` when a row is not confirmed yet, else `linked`.
pub(crate) fn sso_link_state(confirmed: &[bool]) -> &'static str {
    if confirmed.is_empty() {
        "none"
    } else if confirmed.iter().any(|c| !c) {
        "pending"
    } else {
        "linked"
    }
}

/// The company-link fields of an answer. Only an admin may see them, because they hold emails and
/// subjects of other people's accounts.
const SSO_LINK_FIELDS: [&str; 4] = ["sso_link", "sso_link_email", "sso_link_subject", "sso_link_created_at"];

/// Removes the company-link fields from an answer unless the caller is an admin. `sign_in` stays.
pub(crate) fn hide_sso_link_fields(v: &mut serde_json::Value, caller_is_admin: bool) {
    if caller_is_admin {
        return;
    }
    if let Some(o) = v.as_object_mut() {
        for field in SSO_LINK_FIELDS {
            o.remove(field);
        }
    }
}

/// The sign-in fields of an admin answer: the method, the link state, and the first link's email
/// at link time, subject and creation time (null when there is no link).
fn sign_in_fields(sign_in: &str, links: &[pdm_db::UserIdentity]) -> serde_json::Map<String, serde_json::Value> {
    let confirmed: Vec<bool> = links.iter().map(|l| l.confirmed_at.is_some()).collect();
    let first = links.first();
    let mut m = serde_json::Map::new();
    m.insert("sign_in".into(), serde_json::json!(sign_in));
    m.insert("sso_link".into(), serde_json::json!(sso_link_state(&confirmed)));
    m.insert("sso_link_email".into(), serde_json::json!(first.map(|l| l.email_at_link.as_str())));
    m.insert("sso_link_subject".into(), serde_json::json!(first.map(|l| l.subject.as_str())));
    m.insert("sso_link_created_at".into(), serde_json::json!(first.map(|l| l.created_at)));
    m
}

/// One user as an admin answer: the account JSON with its sign-in fields.
async fn user_answer(state: &AppState, user: &User) -> Result<serde_json::Value, AppError> {
    let sign_in = pdm_db::get_user_sign_in(&state.pool, user.id)
        .await?
        .unwrap_or_else(|| "password".into());
    let links = pdm_db::list_user_identities(&state.pool, user.id).await?;
    let mut v = serde_json::json!(user);
    if let Some(o) = v.as_object_mut() {
        o.extend(sign_in_fields(&sign_in, &links));
    }
    Ok(v)
}

/// The user with this id in the caller's organization. An unknown user and one in another
/// organization both answer 404, so ids can't be probed across organizations.
async fn org_user(state: &AppState, org: Uuid, user_id: Uuid) -> Result<User, AppError> {
    pdm_db::get_user_by_id(&state.pool, user_id)
        .await?
        .filter(|u| u.org_id == org)
        .ok_or_else(|| AppError(PdmError::NotFound(format!("user {user_id}"))))
}

#[derive(Deserialize)]
pub struct SetSignInReq {
    pub sign_in: String,
}

/// PUT /users/{user_id}/sign-in: moves a staff account to the company sign-in (admin). Only
/// pdm-cli moves an account back to a password (`pdm-cli set-sign-in`).
pub async fn set_sign_in_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(user_id): Path<Uuid>,
    Json(body): Json<SetSignInReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let admin = require_role(&authed, "admin")?.clone();
    let org = require_org(&authed);
    let target = org_user(&state, org, user_id).await?;
    require_may_manage(&admin, &target)?;
    if admin.id == user_id {
        return Err(AppError(PdmError::Conflict(pdm_db::SELF_SSO_MESSAGE.into())));
    }
    let facts = pdm_db::get_user_sso_facts(&state.pool, user_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("user {user_id}"))))?;
    let moved = match sign_in_move(&facts.kind, &facts.sign_in, &body.sign_in, state.oidc.is_some()) {
        Ok(moved) => moved,
        Err(SignInRefusal::Value) => {
            return Err(AppError(PdmError::Validation("sign_in must be 'sso' or 'password'".into())));
        }
        Err(SignInRefusal::Password) => {
            return Err(AppError(PdmError::Forbidden(
                "Only pdm-cli on the server can move a user back to a password.".into(),
            )));
        }
        Err(SignInRefusal::SsoOff) => {
            return Err(AppError(PdmError::Conflict("Company sign-in is off on this server.".into())));
        }
        Err(SignInRefusal::Outside) => {
            return Err(AppError(PdmError::Conflict(
                "Only staff accounts can use the company sign-in. Outside accounts use a password.".into(),
            )));
        }
    };
    // Runs also when the account is already on the company sign-in, so a stale hash, an open link
    // or a web token is always cleaned. It refuses a move that would leave no admin on a password.
    let cleared = pdm_db::move_user_to_sso_guarded(&state.pool, user_id).await?;
    scim_relink_after_change(&state, org).await;
    if moved || cleared.changed {
        pdm_db::record_audit(
            &state.pool,
            org,
            Some(admin.id),
            "",
            "user.sign_in_method",
            "user",
            Some(user_id),
            Some(serde_json::json!({ "from": facts.sign_in, "to": "sso", "sessions_ended": cleared.sessions_ended })),
        )
        .await?;
    }
    Ok(Json(serde_json::json!({
        "user": user_answer(&state, &target).await?,
        "sessions_ended": cleared.sessions_ended,
    })))
}

/// POST /users/{user_id}/sso-link/confirm: an admin confirms the company link that a pending
/// sign-in made (admin). The confirming admin may not be the user.
pub async fn confirm_sso_link_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(user_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let admin = require_role(&authed, "admin")?.clone();
    let org = require_org(&authed);
    let target = org_user(&state, org, user_id).await?;
    if admin.id == user_id {
        return Err(AppError(PdmError::Forbidden(
            "an administrator can't confirm their own company sign-in link".into(),
        )));
    }
    require_may_manage(&admin, &target)?;
    let pending = pdm_db::list_user_identities(&state.pool, user_id)
        .await?
        .into_iter()
        .find(|i| i.confirmed_at.is_none())
        .ok_or_else(|| AppError(PdmError::NotFound(format!("no pending company sign-in link for user {user_id}"))))?;
    if !pdm_db::confirm_user_identity(&state.pool, pending.id, admin.id).await? {
        return Err(AppError(PdmError::Conflict(
            "the company sign-in link is no longer pending: reload the user list".into(),
        )));
    }
    scim_relink_after_change(&state, org).await;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(admin.id),
        "",
        "user.sso_link_confirmed",
        "user",
        Some(user_id),
        None,
    )
    .await?;
    Ok(Json(serde_json::json!({ "user": user_answer(&state, &target).await? })))
}

/// DELETE /users/{user_id}/sso-link: removes every company sign-in link of a user (admin). The
/// next company sign-in makes a new link by email. No link: 404.
pub async fn remove_sso_link_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(user_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let admin = require_role(&authed, "admin")?.clone();
    let org = require_org(&authed);
    let target = org_user(&state, org, user_id).await?;
    require_may_manage(&admin, &target)?;
    if pdm_db::list_user_identities(&state.pool, user_id).await?.is_empty() {
        return Err(AppError(PdmError::NotFound(format!("no company sign-in link for user {user_id}"))));
    }
    let removed = pdm_db::delete_user_identities(&state.pool, user_id).await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(admin.id),
        "",
        "user.sso_link_removed",
        "user",
        Some(user_id),
        Some(serde_json::json!({ "removed": removed })),
    )
    .await?;
    Ok(Json(serde_json::json!({ "removed": removed, "user": user_answer(&state, &target).await? })))
}

/// GET /projects/{project_id}/members: the outside accounts that may see a project (admin).
pub async fn list_project_members_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(project_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "admin")?;
    let org = require_org(&authed);
    let members = pdm_db::list_project_members(&state.pool, org, project_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("project {project_id}"))))?;
    Ok(Json(serde_json::json!({ "members": members })))
}

/// PUT /projects/{project_id}/members/{user_id}: let an outside account see a project (admin).
pub async fn add_project_member_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path((project_id, user_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let admin = require_role(&authed, "admin")?;
    let org = require_org(&authed);
    let added = pdm_db::add_project_member(&state.pool, org, project_id, user_id, admin.id).await?;
    if added {
        pdm_db::record_audit(
            &state.pool,
            org,
            Some(admin.id),
            "",
            "project.member_added",
            "project",
            Some(project_id),
            Some(serde_json::json!({ "user_id": user_id })),
        )
        .await?;
    }
    Ok(Json(serde_json::json!({ "added": added })))
}

/// DELETE /projects/{project_id}/members/{user_id}: stop an outside account seeing a project
/// (admin). The change applies to the account's next request.
pub async fn remove_project_member_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path((project_id, user_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let admin = require_role(&authed, "admin")?;
    let org = require_org(&authed);
    let removed = pdm_db::remove_project_member(&state.pool, org, project_id, user_id).await?;
    if removed {
        pdm_db::record_audit(
            &state.pool,
            org,
            Some(admin.id),
            "",
            "project.member_removed",
            "project",
            Some(project_id),
            Some(serde_json::json!({ "user_id": user_id })),
        )
        .await?;
    }
    Ok(Json(serde_json::json!({ "removed": removed })))
}

#[derive(Deserialize)]
pub struct HostAdminReq {
    pub host_admin: bool,
}

/// PUT /users/{user_id}/host-admin — grant or revoke host admin (host admin only). The user
/// may be in any organization; only an active admin can be granted it, and the last host
/// admin cannot be revoked. Recorded in the audit log of the user's organization (and of the
/// caller's, when that is another one).
pub async fn set_host_admin_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(user_id): Path<Uuid>,
    Json(body): Json<HostAdminReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let host = require_host_admin(&authed)?.clone();
    // An outside account can't be a host admin. The database refuses it too.
    if body.host_admin && pdm_db::user_kind(&state.pool, user_id).await?.is_some_and(|k| k != "staff") {
        return Err(AppError(PdmError::BadRequest(
            "an outside account can't be a host administrator".into(),
        )));
    }
    let (user, changed) =
        pdm_db::set_host_admin(&state.pool, user_id, body.host_admin, state.oidc.is_some()).await?;
    if changed {
        let action = if body.host_admin {
            "user.host_admin_granted"
        } else {
            "user.host_admin_revoked"
        };
        let detail = serde_json::json!({ "email": user.email });
        let mut orgs = vec![user.org_id];
        if host.org_id != user.org_id {
            orgs.push(host.org_id);
        }
        for org in orgs {
            pdm_db::record_audit(
                &state.pool,
                org,
                Some(host.id),
                "",
                action,
                "user",
                Some(user.id),
                Some(detail.clone()),
            )
            .await?;
        }
    }
    Ok(serde_json::json!({ "user": user_answer(&state, &user).await? }).into())
}

/// GET /host-admins — every host admin on the server and their organization (host admin only).
pub async fn list_host_admins_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_host_admin(&authed)?;
    let rows = pdm_db::list_host_admins(&state.pool).await?;
    let host_admins: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|(u, org_name)| {
            serde_json::json!({
                "id": u.id,
                "email": u.email,
                "display_name": u.display_name,
                "org_id": u.org_id,
                "org_name": org_name,
                "active": u.active,
            })
        })
        .collect();
    Ok(serde_json::json!({ "host_admins": host_admins }).into())
}

/// GET /jobs?limit=... — recent background jobs. `active=1` is the running work
/// plus the queue, for the task menu.
pub async fn list_jobs_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Query(q): Query<JobsQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let limit = q.limit.unwrap_or(20).min(100) as i32;
    let jobs = if let Some(nest_id) = q.router_nest {
        require_role(&authed, "editor")?;
        pdm_db::list_nest_router_jobs(&state.pool, org, nest_id).await?
    } else if matches!(
        q.active.as_deref().map(str::trim),
        Some("1" | "true" | "yes" | "on")
    ) {
        pdm_db::list_active_jobs(&state.pool, org, limit).await?
    } else {
        pdm_db::list_jobs(&state.pool, org, limit).await?
    };
    Ok(serde_json::json!({ "jobs": jobs }).into())
}

#[derive(Deserialize)]
pub struct JobsQuery {
    pub router_nest: Option<Uuid>,
    pub limit: Option<u32>,
    /// `1` or `true`: only queued and running jobs, queue order.
    pub active: Option<String>,
}

/// GET /approvals?status=pending&mine=true — the approval inbox, paginated.
pub async fn list_approvals_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Query(q): Query<ApprovalListQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user_id = if q.mine.unwrap_or(false) {
        Some(require_user(&authed)?.id)
    } else {
        None
    };
    let (page, limit) = pdm_db::pagination(q.page, q.limit);
    let p =
        pdm_db::list_approval_requests(&state.pool, org, q.status.as_deref(), user_id, page, limit)
            .await?;
    Ok(serde_json::json!({
        "approvals": p.items,
        "page": p.page,
        "limit": p.limit,
        "total": p.total,
        "has_more": p.has_more,
    })
    .into())
}

/// POST /approvals — create an approval request for an item, routed to
/// assignees (default: the org's editors/admins when none are named). Every
/// named assignee must be an active user of the org (400 otherwise).
pub async fn create_approval_request_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<ApprovalCreateReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_role(&authed, "editor")?.clone();
    let item = pdm_db::get_item(&state.pool, body.item_id, org)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("item {}", body.item_id))))?;
    let assignees = body.assignee_ids.unwrap_or_default();
    let request = pdm_db::create_approval_request(
        &state.pool,
        org,
        body.item_id,
        Some(user.id),
        &assignees,
        None,
    )
    .await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "approval.requested",
        "approval_request",
        Some(request.id),
        Some(serde_json::json!({
            "item_id": body.item_id,
            "part_number": item.part_number,
            "assignees": assignees,
            "note": body.note,
        })),
    )
    .await?;
    pdm_db::enqueue_outbox(
        &state.pool,
        org,
        "approval.requested",
        &serde_json::json!({
            "request_id": request.id,
            "item_id": body.item_id,
            "requested_by": user.id,
            "assignees": assignees,
        }),
    )
    .await?;
    Ok(serde_json::json!({ "approval_request": request }).into())
}

/// POST /approvals/{id}/decide — approve or reject a pending request (with
/// optional note). On approve: release the item (WIP -> Released) as a new
/// revision, with the version, label and note the release asked for. The
/// decision and the release are one step: if the release fails, the request
/// stays pending. Emits audit + outbox events.
pub async fn decide_approval_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(request_id): Path<Uuid>,
    Json(body): Json<ApprovalDecideReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let user = require_user(&authed)?.clone();
    let is_lead = matches!(user.role.as_str(), "admin" | "editor");

    let note = body.note.clone();
    let decision = body.decision.trim();
    if decision != "approve" && decision != "reject" {
        return Err(AppError(PdmError::Validation(
            "decision must be 'approve' or 'reject'".into(),
        )));
    }

    // One transaction: the decision, then the release (approve) or the move back to WIP (reject).
    let outcome = pdm_db::decide_approval_request(
        &state.pool,
        org,
        request_id,
        user.id,
        is_lead,
        decision,
        note.as_deref().unwrap_or(""),
    )
    .await?;
    let request = outcome.request;

    let mut revision: Option<serde_json::Value> = None;
    let mut item: Option<serde_json::Value> = None;
    if let Some(item_id) = request.item_id {
        let owned = owned_item(&state, org, item_id).await?;
        item = Some(serde_json::json!(owned));
        if let Some((rev, version_seq)) = outcome.released {
            revision = Some(serde_json::json!(rev));
            pdm_db::record_audit(
                &state.pool,
                org,
                Some(user.id),
                "",
                "item.release",
                "item",
                Some(item_id),
                Some(serde_json::json!({
                    "revision": rev.label,
                    "version_seq": version_seq,
                    "approval_request": request_id,
                    "kind": rev.kind,
                })),
            )
            .await?;
            pdm_db::enqueue_outbox(
                &state.pool,
                org,
                "item.released",
                &serde_json::json!({
                    "item_id": item_id,
                    "revision": rev.label,
                    "version_seq": version_seq,
                    "user_id": user.id,
                    "approval_request": request_id,
                    "revision_id": rev.id,
                    "kind": rev.kind,
                }),
            )
            .await?;
        }
    }

    let decision_action = format!("approval.{decision}");
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        &decision_action,
        "approval_request",
        Some(request_id),
        Some(serde_json::json!({
            "item_id": request.item_id,
            "decision": decision,
            "note": note,
        })),
    )
    .await?;
    pdm_db::enqueue_outbox(
        &state.pool,
        org,
        "approval.decided",
        &serde_json::json!({
            "request_id": request_id,
            "item_id": request.item_id,
            "decision": decision,
            "user_id": user.id,
        }),
    )
    .await?;

    Ok(serde_json::json!({
        "request": request,
        "decision": decision,
        "item": item,
        "revision": revision,
    })
    .into())
}

/// PATCH /items/{item_id}/lifecycle — flip lifecycle state after validating
/// the transition against the org's lifecycle definition. Editor+ only.
pub async fn transition_lifecycle_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
    Json(body): Json<LifecycleTransitionReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let _lead = require_role(&authed, "editor")?;
    let user = require_user(&authed)?.clone();

    let target = body.state.trim();
    if target.is_empty() {
        return Err(AppError(PdmError::Validation("state is required".into())));
    }

    let item = pdm_db::get_item(&state.pool, item_id, org)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("item {item_id}"))))?;
    let from = item.lifecycle_state.as_str();
    if from == target {
        return Err(AppError(PdmError::Conflict(format!(
            "item is already in state '{target}'"
        ))));
    }

    let definitions = pdm_db::list_lifecycle_definitions(&state.pool, org).await?;
    if definitions.is_empty() {
        return Err(AppError(PdmError::BadRequest(
            "org has no lifecycle definition configured".into(),
        )));
    }

    if !pdm_db::lifecycle_transition_exists(&state.pool, org, from, target).await? {
        return Err(AppError(PdmError::BadRequest(format!(
            "lifecycle transition '{from}' -> '{target}' is not permitted by the definition"
        ))));
    }

    let item = pdm_db::set_item_lifecycle_state(&state.pool, org, item_id, target).await?;

    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "item.lifecycle_transitioned",
        "item",
        Some(item_id),
        Some(serde_json::json!({ "from": from, "to": target })),
    )
    .await?;
    pdm_db::enqueue_outbox(
        &state.pool,
        org,
        "item.lifecycle_transitioned",
        &serde_json::json!({
            "item_id": item_id,
            "from": from,
            "to": target,
            "user_id": user.id,
        }),
    )
    .await?;

    Ok(serde_json::json!({ "item": item }).into())
}

/// POST /users/{user_id}/tokens — admin creates an API token for a user.
pub async fn create_token_handler(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(user_id): Path<Uuid>,
    Json(body): Json<CreateTokenReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let admin = require_role(&authed, "admin")?;
    let org = require_org(&authed);
    let target = pdm_db::get_user_by_id(&state.pool, user_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("user {user_id}"))))?;
    if target.org_id != org {
        return Err(AppError(PdmError::Forbidden("user not in this org".into())));
    }
    require_may_manage(admin, &target)?;
    let token_value = format!("pdm_{}", Uuid::new_v4());
    let hash = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(token_value.as_bytes());
        hex::encode(h.finalize())
    };
    let name = body.name.as_deref().unwrap_or("api-token");
    let _tok =
        pdm_db::create_token(&state.pool, org, Some(user_id), name, &hash, "full", None).await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(admin.id),
        "",
        "user.token_created",
        "user",
        Some(user_id),
        Some(serde_json::json!({ "token_name": name })),
    )
    .await?;
    Ok(serde_json::json!({ "token": token_value, "user_id": user_id }).into())
}

// ── Manufacturing registry (Machines & Tools) ───────────────────────────

#[derive(Deserialize)]
pub struct CreateMachineReq {
    pub name: String,
    pub kind: Option<String>,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub controller: Option<String>,
    pub capabilities: Option<serde_json::Value>,
    pub work_envelope: Option<serde_json::Value>,
    pub axes: Option<Vec<String>>,
    pub materials: Option<Vec<String>>,
    pub maintenance_status: Option<String>,
}

#[derive(Deserialize)]
pub struct CreateToolReq {
    pub name: String,
    pub kind: Option<String>,
    pub description: Option<String>,
    pub vendor: Option<String>,
    pub part_number: Option<String>,
    pub link: Option<String>,
    pub units: Option<String>,
    pub rotation: Option<String>,
    pub flutes: Option<i32>,
    pub tool_material: Option<String>,
    pub tool_number: Option<i32>,
    pub dimensions: Option<serde_json::Value>,
    pub cutting_params: Option<serde_json::Value>,
    pub material_compatibility: Option<Vec<String>>,
    pub inventory: Option<i32>,
    pub tool_life: Option<serde_json::Value>,
}

/// `PUT /tools/{id}` — every field optional; absent fields keep their value.
#[derive(Deserialize)]
pub struct UpdateToolReq {
    pub name: Option<String>,
    pub kind: Option<String>,
    pub description: Option<String>,
    pub vendor: Option<String>,
    pub part_number: Option<String>,
    pub link: Option<String>,
    pub units: Option<String>,
    pub rotation: Option<String>,
    pub flutes: Option<i32>,
    pub tool_material: Option<String>,
    pub tool_number: Option<i32>,
    pub dimensions: Option<serde_json::Value>,
    pub cutting_params: Option<serde_json::Value>,
    pub material_compatibility: Option<Vec<String>>,
    pub inventory: Option<i32>,
    pub tool_life: Option<serde_json::Value>,
}

/// Speed + feedrate values for one cutting-data set (per material/finish).
#[derive(Deserialize)]
pub struct CuttingDataReq {
    pub label: Option<String>,
    pub material: Option<String>,
    pub finish: Option<String>,
    pub spindle_speed: Option<f64>,
    pub surface_speed: Option<f64>,
    pub ramp_spindle_speed: Option<f64>,
    pub cutting_feedrate: Option<f64>,
    pub feed_per_tooth: Option<f64>,
    pub lead_in_feedrate: Option<f64>,
    pub lead_out_feedrate: Option<f64>,
    pub transition_feedrate: Option<f64>,
    pub ramp_feedrate: Option<f64>,
    pub ramp_angle: Option<f64>,
    pub plunge_feedrate: Option<f64>,
    pub plunge_feed_per_rev: Option<f64>,
}

/// `POST /tools/{id}/documents` — the blob was already uploaded via PUT /blobs.
#[derive(Deserialize)]
pub struct AddToolDocumentReq {
    pub filename: String,
    pub blob_id: Uuid,
    pub content_type: Option<String>,
}

#[derive(Deserialize)]
pub struct CreatePostProcessorReq {
    pub name: String,
    pub version: Option<String>,
    pub dialect: Option<String>,
    pub machine_kind: Option<String>,
}

/// GET /machines — the org's machine registry.
pub async fn list_machines(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let machines = pdm_db::list_machines(&state.pool, org).await?;
    Ok(serde_json::json!({ "machines": machines }).into())
}

/// POST /machines — add a machine to the registry.
pub async fn create_machine(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<CreateMachineReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "editor")?;
    let org = require_org(&authed);
    let kind = body.kind.as_deref().unwrap_or("cnc_mill");
    let axes: &[String] = body.axes.as_deref().unwrap_or(&[]);
    let materials: &[String] = body.materials.as_deref().unwrap_or(&[]);
    let machine = pdm_db::create_machine(
        &state.pool,
        org,
        &body.name,
        kind,
        body.manufacturer.as_deref(),
        body.model.as_deref(),
        body.controller.as_deref(),
        body.capabilities.as_ref(),
        body.work_envelope.as_ref(),
        axes,
        materials,
        body.maintenance_status.as_deref(),
    )
    .await?;
    Ok(serde_json::json!({ "machine": machine }).into())
}

/// GET /tools — the org's tool library.
pub async fn list_tools(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let tools = pdm_db::list_tools(&state.pool, org).await?;
    Ok(serde_json::json!({ "tools": tools }).into())
}

/// POST /tools — add a tool to the library.
pub async fn create_tool(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<CreateToolReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "editor")?;
    let org = require_org(&authed);
    let kind = body.kind.as_deref().unwrap_or("end_mill");
    let units = body.units.as_deref().unwrap_or("mm");
    let rotation = body.rotation.as_deref().unwrap_or("cw");
    for v in [units, rotation] {
        if !(v == "mm" || v == "in" || v == "cw" || v == "ccw") {
            return Err(AppError(PdmError::Validation(
                "units must be mm|in and rotation cw|ccw".into(),
            )));
        }
    }
    let mat: &[String] = body.material_compatibility.as_deref().unwrap_or(&[]);
    let tool = pdm_db::create_tool(
        &state.pool,
        org,
        &body.name,
        kind,
        body.description.as_deref(),
        body.vendor.as_deref(),
        body.part_number.as_deref(),
        body.link.as_deref(),
        units,
        rotation,
        body.flutes,
        body.tool_material.as_deref(),
        body.tool_number,
        body.dimensions.as_ref(),
        body.cutting_params.as_ref(),
        mat,
        body.inventory.unwrap_or(0),
        body.tool_life.as_ref(),
    )
    .await?;
    Ok(serde_json::json!({ "tool": tool }).into())
}

/// GET /tools/{id} — one tool (with its cutting-data sets and documents).
pub async fn get_tool(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let tool = pdm_db::get_tool(&state.pool, org, id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("tool".into())))?;
    let cutting_data = pdm_db::list_cutting_data(&state.pool, id).await?;
    let documents = pdm_db::list_tool_documents(&state.pool, id).await?;
    Ok(serde_json::json!({
        "tool": tool,
        "cutting_data": cutting_data,
        "documents": documents,
    })
    .into())
}

/// PUT /tools/{id} — update the tool. Absent fields keep their current value.
pub async fn update_tool(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
    Json(body): Json<UpdateToolReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "editor")?;
    let org = require_org(&authed);
    let cur = pdm_db::get_tool(&state.pool, org, id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("tool".into())))?;
    let units = body.units.as_deref().unwrap_or(&cur.units);
    let rotation = body.rotation.as_deref().unwrap_or(&cur.rotation);
    if !(units == "mm" || units == "in") {
        return Err(AppError(PdmError::Validation(
            "units must be mm or in".into(),
        )));
    }
    if !(rotation == "cw" || rotation == "ccw") {
        return Err(AppError(PdmError::Validation(
            "rotation must be cw or ccw".into(),
        )));
    }
    let name = body.name.as_deref().unwrap_or(&cur.name);
    let kind = body.kind.as_deref().unwrap_or(&cur.kind);
    let tool = pdm_db::update_tool(
        &state.pool,
        org,
        id,
        name,
        kind,
        body.description.as_deref().or(cur.description.as_deref()),
        body.vendor.as_deref().or(cur.vendor.as_deref()),
        body.part_number.as_deref().or(cur.part_number.as_deref()),
        body.link.as_deref().or(cur.link.as_deref()),
        units,
        rotation,
        body.flutes.or(cur.flutes),
        body.tool_material
            .as_deref()
            .or(cur.tool_material.as_deref()),
        body.tool_number.or(cur.tool_number),
        body.dimensions.as_ref().or(cur.dimensions.as_ref()),
        body.cutting_params.as_ref().or(cur.cutting_params.as_ref()),
        body.material_compatibility
            .as_ref()
            .unwrap_or(&cur.material_compatibility),
        body.inventory.unwrap_or(cur.inventory),
        body.tool_life.as_ref().or(cur.tool_life.as_ref()),
    )
    .await?;
    Ok(serde_json::json!({ "tool": tool }).into())
}

/// DELETE /tools/{id} — remove a tool (and its cutting data + documents).
pub async fn delete_tool(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "editor")?;
    let org = require_org(&authed);
    pdm_db::delete_tool(&state.pool, org, id).await?;
    Ok(serde_json::json!({ "ok": true }).into())
}

// ── Tool cutting data (speeds + feedrates per material/finish) ──────────

/// GET /tools/{id}/cutting-data
pub async fn list_tool_cutting_data(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    require_tool_exists(&state.pool, org, id).await?;
    let rows = pdm_db::list_cutting_data(&state.pool, id).await?;
    Ok(serde_json::json!({ "cutting_data": rows }).into())
}

/// POST /tools/{id}/cutting-data
pub async fn create_tool_cutting_data(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
    Json(body): Json<CuttingDataReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "editor")?;
    let org = require_org(&authed);
    require_tool_exists(&state.pool, org, id).await?;
    let row = pdm_db::create_cutting_data(
        &state.pool,
        id,
        body.label.as_deref(),
        body.material.as_deref(),
        body.finish.as_deref(),
        body.spindle_speed,
        body.surface_speed,
        body.ramp_spindle_speed,
        body.cutting_feedrate,
        body.feed_per_tooth,
        body.lead_in_feedrate,
        body.lead_out_feedrate,
        body.transition_feedrate,
        body.ramp_feedrate,
        body.ramp_angle,
        body.plunge_feedrate,
        body.plunge_feed_per_rev,
    )
    .await?;
    Ok(serde_json::json!({ "cutting_data": row }).into())
}

/// PUT /tools/{id}/cutting-data/{cid}
pub async fn update_tool_cutting_data(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path((id, cid)): Path<(Uuid, Uuid)>,
    Json(body): Json<CuttingDataReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "editor")?;
    let org = require_org(&authed);
    require_tool_exists(&state.pool, org, id).await?;
    let row = pdm_db::update_cutting_data(
        &state.pool,
        id,
        cid,
        body.label.as_deref(),
        body.material.as_deref(),
        body.finish.as_deref(),
        body.spindle_speed,
        body.surface_speed,
        body.ramp_spindle_speed,
        body.cutting_feedrate,
        body.feed_per_tooth,
        body.lead_in_feedrate,
        body.lead_out_feedrate,
        body.transition_feedrate,
        body.ramp_feedrate,
        body.ramp_angle,
        body.plunge_feedrate,
        body.plunge_feed_per_rev,
    )
    .await?;
    Ok(serde_json::json!({ "cutting_data": row }).into())
}

/// DELETE /tools/{id}/cutting-data/{cid}
pub async fn delete_tool_cutting_data(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path((id, cid)): Path<(Uuid, Uuid)>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "editor")?;
    let org = require_org(&authed);
    require_tool_exists(&state.pool, org, id).await?;
    pdm_db::delete_cutting_data(&state.pool, id, cid).await?;
    Ok(serde_json::json!({ "ok": true }).into())
}

// ── Tool documents ──────────────────────────────────────────────────────

async fn require_tool_exists(pool: &sqlx::PgPool, org: Uuid, id: Uuid) -> Result<(), AppError> {
    pdm_db::get_tool(pool, org, id)
        .await?
        .map(|_| ())
        .ok_or_else(|| AppError(PdmError::NotFound("tool".into())))
}

/// GET /tools/{id}/documents
pub async fn list_tool_documents(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    require_tool_exists(&state.pool, org, id).await?;
    let docs = pdm_db::list_tool_documents(&state.pool, id).await?;
    Ok(serde_json::json!({ "documents": docs }).into())
}

/// POST /tools/{id}/documents — attach an already-uploaded blob to the tool.
pub async fn add_tool_document(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
    Json(body): Json<AddToolDocumentReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "editor")?;
    let org = require_org(&authed);
    require_tool_exists(&state.pool, org, id).await?;
    let blob = pdm_db::get_blob_by_id(&state.pool, body.blob_id)
        .await?
        .filter(|b| b.org_id == org)
        .ok_or_else(|| AppError(PdmError::NotFound("blob".into())))?;
    let doc = pdm_db::create_tool_document(
        &state.pool,
        id,
        &body.filename,
        blob.id,
        blob.size_bytes,
        body.content_type.as_deref(),
    )
    .await?;
    Ok(serde_json::json!({ "document": doc }).into())
}

/// GET /tools/{id}/documents/{doc_id}/download — stream the attached blob.
pub async fn download_tool_document(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path((id, doc_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, AppError> {
    let org = require_org(&authed);
    require_tool_exists(&state.pool, org, id).await?;
    let doc = pdm_db::get_tool_document(&state.pool, id, doc_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("document".into())))?;
    let blob = pdm_db::get_blob_by_id(&state.pool, doc.blob_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("blob for document".into())))?;
    let (size, body) = crate::blob_download::stored_body(&state.store, &blob.sha256).await?;
    let filename = doc.filename.replace('"', "");
    let response = axum::http::Response::builder()
        .status(200)
        .header(
            "content-type",
            doc.content_type
                .clone()
                .unwrap_or_else(|| "application/octet-stream".into()),
        )
        .header("content-length", size.to_string())
        .header(
            "content-disposition",
            format!("attachment; filename=\"{filename}\""),
        )
        .body(body)
        .map_err(|e| AppError(PdmError::Internal(format!("response build: {e}"))))?;
    Ok(response)
}

/// DELETE /tools/{id}/documents/{doc_id}
pub async fn delete_tool_document(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path((id, doc_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "editor")?;
    let org = require_org(&authed);
    require_tool_exists(&state.pool, org, id).await?;
    pdm_db::delete_tool_document(&state.pool, id, doc_id).await?;
    Ok(serde_json::json!({ "ok": true }).into())
}

/// GET /post-processors — the org's post-processors.
pub async fn list_post_processors(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let pps = pdm_db::list_post_processors(&state.pool, org).await?;
    Ok(serde_json::json!({ "post_processors": pps }).into())
}

/// POST /post-processors — add a post-processor.
pub async fn create_post_processor(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<CreatePostProcessorReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "editor")?;
    let org = require_org(&authed);
    let pp = pdm_db::create_post_processor(
        &state.pool,
        org,
        &body.name,
        body.version.as_deref(),
        body.dialect.as_deref(),
        body.machine_kind.as_deref(),
    )
    .await?;
    Ok(serde_json::json!({ "post_processor": pp }).into())
}

// ── Manufacturing execution chain (setup → CAM → NC → job → inspection) ──

#[derive(Deserialize)]
pub struct CreateMfgSetupReq {
    pub item_id: Uuid,
    pub file_version_id: Option<Uuid>,
    pub name: String,
    pub stock: Option<serde_json::Value>,
    pub workholding: Option<String>,
    pub wcs: Option<String>,
}

#[derive(Deserialize)]
pub struct CreateCamProjectReq {
    pub mfg_setup_id: Uuid,
    pub name: String,
    pub source: Option<String>,
    pub tool_ids: Option<Vec<Uuid>>,
    /// The CAM client that makes the project's programs, and its version.
    #[serde(default)]
    pub generator: Option<String>,
    #[serde(default)]
    pub generator_version: Option<String>,
}

#[derive(Deserialize)]
pub struct CreateNcProgramReq {
    pub router_sheet: Option<pdm_db::RouterSheetInput>,
    pub item_id: Uuid,
    pub file_version_id: Option<Uuid>,
    pub mfg_setup_id: Option<Uuid>,
    pub cam_project_id: Option<Uuid>,
    pub machine_id: Option<Uuid>,
    pub post_processor_id: Option<Uuid>,
    pub post_processor_version: Option<String>,
    pub gcode_sha256: Option<String>,
    /// The file name for the G-code download. The server sends `<id>.nc` when it is not given.
    pub file_name: Option<String>,
    /// Made by the client. A request with an id that is stored already for this item returns
    /// the stored program with `duplicate: true`.
    #[serde(default)]
    pub id: Option<Uuid>,
    /// The CAM client that made the program, and its version.
    #[serde(default)]
    pub generator: Option<String>,
    #[serde(default)]
    pub generator_version: Option<String>,
    /// Messages the client raised while it made the program.
    #[serde(default)]
    pub warnings: Vec<String>,
    /// The input versions the program was made from.
    #[serde(default)]
    pub inputs: Vec<pdm_db::NcProgramInputIn>,
    /// The checks the client ran on the program. A failed check needs an acknowledge to release.
    #[serde(default)]
    pub checks: Vec<pdm_db::NcCheckIn>,
}

#[derive(Deserialize)]
pub struct CreateProductionJobReq {
    pub nc_program_id: Uuid,
    pub machine_id: Option<Uuid>,
    pub operator: Option<String>,
}

#[derive(Deserialize)]
pub struct SetJobStatusReq {
    pub status: String,
}

#[derive(Deserialize)]
pub struct CreateInspectionReq {
    pub production_job_id: Option<Uuid>,
    pub item_id: Option<Uuid>,
    pub passed: Option<bool>,
    pub notes: Option<String>,
    pub measured: Option<serde_json::Value>,
}

/// GET /mfg-setups
pub async fn list_mfg_setups(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    Ok(
        serde_json::json!({ "mfg_setups": pdm_db::list_mfg_setups(&state.pool, org).await? })
            .into(),
    )
}

/// POST /mfg-setups
pub async fn create_mfg_setup(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<CreateMfgSetupReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "editor")?;
    let org = require_org(&authed);
    let s = pdm_db::create_mfg_setup(
        &state.pool,
        org,
        body.item_id,
        body.file_version_id,
        &body.name,
        body.stock.as_ref(),
        body.workholding.as_deref(),
        body.wcs.as_deref(),
    )
    .await?;
    Ok(serde_json::json!({ "mfg_setup": s }).into())
}

/// GET /cam-projects
pub async fn list_cam_projects(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    Ok(
        serde_json::json!({ "cam_projects": pdm_db::list_cam_projects(&state.pool, org).await? })
            .into(),
    )
}

/// POST /cam-projects
pub async fn create_cam_project(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<CreateCamProjectReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "editor")?;
    let org = require_org(&authed);
    let tools = body.tool_ids.clone().unwrap_or_default();
    let c = pdm_db::create_cam_project(
        &state.pool,
        org,
        body.mfg_setup_id,
        &body.name,
        body.source.as_deref(),
        &tools,
        body.generator.as_deref(),
        body.generator_version.as_deref(),
    )
    .await?;
    Ok(serde_json::json!({ "cam_project": c }).into())
}

/// GET /cam-projects/{id}/events: the build and refresh events of a CAM project, newest first.
/// Any signed-in user may read them.
pub async fn list_cam_project_events(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let events = pdm_db::list_cam_project_events(&state.pool, org, id).await?;
    Ok(serde_json::json!({ "events": events }).into())
}

/// POST /cam-projects/{id}/events: record a build or refresh of a CAM project. A report with an
/// id already recorded for this project answers with that row and `duplicate: true`, and adds no
/// audit event. A refresh moves the setup to the event's version.
pub async fn create_cam_project_event(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
    Json(body): Json<pdm_db::CamProjectEventIn>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "editor")?.clone();
    let org = require_org(&authed);
    let (event, duplicate) = pdm_db::record_cam_project_event(
        &state.pool,
        org,
        id,
        user.id,
        &body,
        chrono::Utc::now(),
    )
    .await?;
    if !duplicate {
        pdm_db::record_audit(
            &state.pool,
            org,
            Some(user.id),
            "",
            if event.event == "built" {
                "cam_project.built"
            } else {
                "cam_project.refreshed"
            },
            "cam_project",
            Some(id),
            Some(serde_json::json!({
                "file_version_id": event.file_version_id,
                "warnings": event.warnings.len(),
            })),
        )
        .await?;
    }
    Ok(serde_json::json!({ "event": event, "duplicate": duplicate }).into())
}

/// Whether the caller sees unreleased NC programs. Editors and admins do. Viewers, operators and
/// a service token see released programs only, in every list and in the file download.
fn sees_unreleased(authed: &Authed) -> bool {
    authed
        .user
        .as_ref()
        .is_some_and(|u| role_level(&u.role) >= role_level("editor"))
}

/// The optional query of `GET /nc-programs`. `released=true` gives released programs only.
/// `item_id` and `cam_project_id` keep the programs of one item or one CAM project.
#[derive(Deserialize, Default)]
pub struct NcListQuery {
    pub released: Option<bool>,
    pub item_id: Option<Uuid>,
    pub cam_project_id: Option<Uuid>,
}

/// GET /nc-programs
pub async fn list_nc_programs(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Query(query): Query<NcListQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let mut programs = pdm_db::list_nc_programs_filtered(
        &state.pool,
        org,
        query.item_id,
        query.cam_project_id,
    )
    .await?;
    if query.released == Some(true) || !sees_unreleased(&authed) {
        programs.retain(|p| p.released);
    }
    Ok(serde_json::json!({ "nc_programs": programs }).into())
}

/// GET /nc-programs/{id}: one NC program. Below the editor role only a released program is shown.
/// An unreleased one gets the 404 of an unknown id.
pub async fn get_nc_program(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let program = pdm_db::get_nc_program(&state.pool, org, id)
        .await?
        .filter(|p| p.released || sees_unreleased(&authed))
        .ok_or_else(|| AppError(PdmError::NotFound(format!("NC program {id}"))))?;
    Ok(serde_json::json!({ "nc_program": program }).into())
}

/// POST /nc-programs
pub async fn create_nc_program(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<CreateNcProgramReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "editor")?.clone();
    let org = require_org(&authed);
    let prov = pdm_db::NcProgramProvenance {
        id: body.id,
        router_sheet: body.router_sheet,
        generator: body.generator,
        generator_version: body.generator_version,
        warnings: body.warnings,
        inputs: body.inputs,
        checks: body.checks,
    };
    let (n, duplicate) = pdm_db::create_nc_program(
        &state.pool,
        org,
        body.item_id,
        body.file_version_id,
        body.mfg_setup_id,
        body.cam_project_id,
        body.machine_id,
        body.post_processor_id,
        body.post_processor_version.as_deref(),
        body.gcode_sha256.as_deref(),
        body.file_name.as_deref(),
        &prov,
        user.id,
    )
    .await?;
    Ok(serde_json::json!({ "nc_program": n, "duplicate": duplicate }).into())
}

/// The optional body of `POST /nc-programs/{id}/release`. An empty body means no note and no
/// acknowledge.
#[derive(Deserialize, Default)]
pub struct NcReleaseReq {
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub acknowledge: bool,
}

/// The optional body of `POST /nc-programs/{id}/withdraw`.
#[derive(Deserialize, Default)]
pub struct NcNoteReq {
    #[serde(default)]
    pub note: String,
}

/// Read an optional JSON body. An empty body gives the default value.
fn optional_json_body<T: serde::de::DeserializeOwned + Default>(
    bytes: &[u8],
) -> Result<T, AppError> {
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(T::default());
    }
    serde_json::from_slice(bytes)
        .map_err(|e| AppError(PdmError::BadRequest(format!("the body is not valid JSON: {e}"))))
}

/// POST /nc-programs/{id}/release
pub async fn release_nc_program(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
    body: axum::body::Bytes,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "editor")?.clone();
    let org = require_org(&authed);
    let req: NcReleaseReq = optional_json_body(&body)?;
    let note = req.note.trim().to_string();
    let n = pdm_db::release_nc_program(
        &state.pool,
        org,
        id,
        user.id,
        &note,
        req.acknowledge,
    )
    .await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "nc_program.released",
        "nc_program",
        Some(id),
        Some(serde_json::json!({
            "note": note,
            "acknowledged": req.acknowledge && n.outdated,
            "warnings": n.warnings.len(),
            "failed_checks": n.failed_checks,
        })),
    )
    .await?;
    Ok(serde_json::json!({ "nc_program": n }).into())
}

/// POST /nc-programs/{id}/withdraw
pub async fn withdraw_nc_program(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
    body: axum::body::Bytes,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "editor")?.clone();
    let org = require_org(&authed);
    let req: NcNoteReq = optional_json_body(&body)?;
    let note = req.note.trim().to_string();
    let n = pdm_db::withdraw_nc_program(&state.pool, org, id, user.id, &note).await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "nc_program.withdrawn",
        "nc_program",
        Some(id),
        Some(serde_json::json!({ "note": note })),
    )
    .await?;
    Ok(serde_json::json!({ "nc_program": n }).into())
}

/// GET /nc-programs/{id}/releases: the release log, oldest first.
pub async fn list_nc_program_releases(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_user(&authed)?;
    let org = require_org(&authed);
    let releases = pdm_db::list_nc_program_releases(&state.pool, org, id).await?;
    Ok(serde_json::json!({ "releases": releases }).into())
}

/// The name in `content-disposition`. Quotes are removed. A non-ASCII character becomes `_`,
/// because a header value holds ASCII only. An NC program with no name gets `<id>.nc`.
fn nc_download_name(program: &pdm_core::NcProgram) -> String {
    let name: String = program
        .file_name
        .as_deref()
        .unwrap_or_default()
        .replace('"', "")
        .chars()
        .map(|c| if c.is_ascii() { c } else { '_' })
        .collect();
    if name.trim().is_empty() {
        format!("{}.nc", program.id)
    } else {
        name
    }
}

/// GET /nc-programs/{id}/inputs: the input versions of an NC program, by role. Below the editor
/// role only a released program is shown. An unreleased one gets the 404 of an unknown id.
pub async fn list_nc_program_inputs(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    pdm_db::get_nc_program(&state.pool, org, id)
        .await?
        .filter(|p| p.released || sees_unreleased(&authed))
        .ok_or_else(|| AppError(PdmError::NotFound(format!("NC program {id}"))))?;
    let inputs = pdm_db::list_nc_program_inputs(&state.pool, org, id).await?;
    Ok(serde_json::json!({ "inputs": inputs }).into())
}

/// GET and HEAD /nc-programs/{id}/file: the G-code file of an NC program. Below the editor role
/// only a released program is served. A GET adds one pull row. A HEAD adds none and sends no
/// body.
pub async fn download_nc_program_file(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    method: axum::http::Method,
    Path(id): Path<Uuid>,
) -> Result<Response, AppError> {
    let org = require_org(&authed);
    let program = pdm_db::get_nc_program(&state.pool, org, id)
        .await?
        .filter(|p| p.released || sees_unreleased(&authed))
        .ok_or_else(|| AppError(PdmError::NotFound(format!("NC program {id}"))))?;
    let sha = program.gcode_sha256.clone().ok_or_else(|| {
        AppError(PdmError::conflict_because(
            "no_program_file",
            "this program has no G-code file",
        ))
    })?;
    // A digest with no upload in the organization has no file either.
    let blob = pdm_db::get_blob_by_sha(&state.pool, org, &sha)
        .await?
        .ok_or_else(|| {
            AppError(PdmError::conflict_because(
                "no_program_file",
                "this program has no G-code file",
            ))
        })?;

    let (length, body) = if method == axum::http::Method::GET {
        let (size, body) = crate::blob_download::stored_body(&state.store, &blob.sha256).await?;
        pdm_db::record_nc_program_pull(
            &state.pool,
            org,
            id,
            &blob.sha256,
            authed.user.as_ref().map(|u| u.id),
        )
        .await?;
        (size.to_string(), body)
    } else {
        (blob.size_bytes.to_string(), axum::body::Body::empty())
    };
    let response = axum::http::Response::builder()
        .status(200)
        .header("content-type", "application/octet-stream")
        .header("content-length", length)
        .header("content-digest", format!("sha-256={}", blob.sha256))
        .header(
            "content-disposition",
            format!("attachment; filename=\"{}\"", nc_download_name(&program)),
        )
        .body(body)
        .map_err(|e| AppError(PdmError::Internal(format!("response build: {e}"))))?;
    Ok(response)
}

/// GET /nc-programs/{id}/pulls: who downloaded the G-code file, newest first. Editors only.
pub async fn list_nc_program_pulls(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "editor")?;
    let org = require_org(&authed);
    let pulls = pdm_db::list_nc_program_pulls(&state.pool, org, id).await?;
    Ok(serde_json::json!({ "pulls": pulls }).into())
}

/// POST /nc-programs/{id}/floor-edits: a shop-floor edit of a pulled NC program. Any signed-in
/// user may report one. A report with an id already recorded answers with that row and
/// `duplicate: true`, and adds no audit event.
pub async fn create_nc_program_floor_edit(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
    Json(body): Json<pdm_db::NcFloorEditIn>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "viewer")?.clone();
    let org = require_org(&authed);
    let (floor_edit, duplicate) =
        pdm_db::record_nc_program_floor_edit(&state.pool, org, id, user.id, &body).await?;
    if !duplicate {
        pdm_db::record_audit(
            &state.pool,
            org,
            Some(user.id),
            "",
            "nc_program.floor_edit",
            "nc_program",
            Some(id),
            Some(serde_json::json!({
                "sha256_after": floor_edit.sha256_after,
                "lines_added": floor_edit.lines_added,
                "lines_removed": floor_edit.lines_removed,
            })),
        )
        .await?;
    }
    Ok(serde_json::json!({ "floor_edit": floor_edit, "duplicate": duplicate }).into())
}

/// GET /nc-programs/{id}/floor-edits: the floor-edit log, newest first. Editors only.
pub async fn list_nc_program_floor_edits(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "editor")?;
    let org = require_org(&authed);
    let floor_edits = pdm_db::list_nc_program_floor_edits(&state.pool, org, id).await?;
    Ok(serde_json::json!({ "floor_edits": floor_edits }).into())
}

/// GET /production-jobs
pub async fn list_production_jobs(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    Ok(serde_json::json!({ "production_jobs": pdm_db::list_production_jobs(&state.pool, org).await? }).into())
}

/// POST /production-jobs
pub async fn create_production_job(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<CreateProductionJobReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "editor")?.clone();
    let org = require_org(&authed);
    let j = pdm_db::create_production_job(
        &state.pool,
        org,
        body.nc_program_id,
        body.machine_id,
        body.operator.as_deref(),
    )
    .await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "production_job.created",
        "production_job",
        Some(j.id),
        Some(serde_json::json!({ "status": j.status })),
    )
    .await?;
    Ok(serde_json::json!({ "production_job": j }).into())
}

/// POST /production-jobs/{id}/status
pub async fn set_production_job_status(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
    Json(body): Json<SetJobStatusReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "operator")?.clone();
    let org = require_org(&authed);
    let j = pdm_db::set_production_job_status(&state.pool, org, id, &body.status).await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "production_job.status_changed",
        "production_job",
        Some(j.id),
        Some(serde_json::json!({ "status": j.status })),
    )
    .await?;
    Ok(serde_json::json!({ "production_job": j }).into())
}

/// GET /inspections
pub async fn list_inspections(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    Ok(
        serde_json::json!({ "inspections": pdm_db::list_inspections(&state.pool, org).await? })
            .into(),
    )
}

/// POST /inspections
pub async fn create_inspection(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<CreateInspectionReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "operator")?;
    let org = require_org(&authed);
    let i = pdm_db::create_inspection(
        &state.pool,
        org,
        body.production_job_id,
        body.item_id,
        body.passed,
        body.notes.as_deref(),
        body.measured.as_ref(),
    )
    .await?;
    Ok(serde_json::json!({ "inspection": i }).into())
}

/// GET /items/{item_id}/manufacturing — the item's MFG chain status (dashboard / robotics workflow).
pub async fn item_manufacturing(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let setups: Vec<_> = pdm_db::list_mfg_setups(&state.pool, org).await?;
    let cam_projects: Vec<_> = pdm_db::list_cam_projects(&state.pool, org).await?;
    let nc_programs: Vec<_> = pdm_db::list_nc_programs(&state.pool, org).await?;
    let jobs: Vec<_> = pdm_db::list_production_jobs(&state.pool, org).await?;
    let inspections: Vec<_> = pdm_db::list_inspections(&state.pool, org).await?;

    let item_setups: Vec<_> = setups
        .into_iter()
        .filter(|s| s.item_id == item_id)
        .collect();
    let item_setup_ids: std::collections::HashSet<Uuid> =
        item_setups.iter().map(|s| s.id).collect();
    let item_cam: Vec<_> = cam_projects
        .into_iter()
        .filter(|c| item_setup_ids.contains(&c.mfg_setup_id))
        .collect();
    let item_nc: Vec<_> = nc_programs
        .into_iter()
        .filter(|n| n.item_id == item_id)
        .collect();
    let sees = sees_unreleased(&authed);
    // The jobs and the status use every program. Only the list shown below hides unreleased ones.
    let shown_nc: Vec<_> = item_nc.iter().filter(|n| sees || n.released).collect();
    let item_nc_ids: std::collections::HashSet<Uuid> = item_nc.iter().map(|n| n.id).collect();
    let item_jobs: Vec<_> = jobs
        .into_iter()
        .filter(|j| item_nc_ids.contains(&j.nc_program_id))
        .collect();
    let item_job_ids: std::collections::HashSet<Uuid> = item_jobs.iter().map(|j| j.id).collect();
    let item_inspections: Vec<_> = inspections
        .into_iter()
        .filter(|i| {
            i.item_id == Some(item_id)
                || i.production_job_id
                    .is_some_and(|j| item_job_ids.contains(&j))
        })
        .collect();

    let in_machining = item_jobs.iter().any(|j| j.status == "in_progress");
    let done = item_jobs.iter().any(|j| j.status == "done");
    let released = item_nc.iter().any(|n| n.released);
    let status: String = if in_machining {
        "being_machined".into()
    } else if done {
        match item_inspections.iter().find(|i| i.passed.is_some()) {
            Some(i) if i.passed == Some(true) => "completed".into(),
            Some(_) => "rejected".into(),
            None => "awaiting_inspection".into(),
        }
    } else if released {
        "ready_for_machining".into()
    } else if !item_cam.is_empty() {
        "in_cam".into()
    } else if !item_setups.is_empty() {
        "needs_cad".into()
    } else {
        "none".into()
    };

    Ok(serde_json::json!({
        "item_id": item_id,
        "status": status,
        "mfg_setups": item_setups,
        "cam_projects": item_cam,
        "nc_programs": shown_nc,
        "production_jobs": item_jobs,
        "inspections": item_inspections,
    })
    .into())
}

/// GET /manufacturing/dashboard — org-wide MFG workflow status (robotics kanban): each part that
/// has any manufacturing activity, bucketed by where it is in the chain.
pub async fn manufacturing_dashboard(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let setups: Vec<_> = pdm_db::list_mfg_setups(&state.pool, org).await?;
    let cam: Vec<_> = pdm_db::list_cam_projects(&state.pool, org).await?;
    let nc: Vec<_> = pdm_db::list_nc_programs(&state.pool, org).await?;
    let jobs: Vec<_> = pdm_db::list_production_jobs(&state.pool, org).await?;
    let inspections: Vec<_> = pdm_db::list_inspections(&state.pool, org).await?;

    let mut item_ids: std::collections::BTreeSet<Uuid> = std::collections::BTreeSet::new();
    for s in &setups {
        item_ids.insert(s.item_id);
    }
    for n in &nc {
        item_ids.insert(n.item_id);
    }

    let sees = sees_unreleased(&authed);
    let mut items: Vec<serde_json::Value> = Vec::new();
    for item_id in &item_ids {
        let i_setups: Vec<_> = setups.iter().filter(|s| &s.item_id == item_id).collect();
        let i_setup_ids: std::collections::HashSet<Uuid> = i_setups.iter().map(|s| s.id).collect();
        let i_cam: Vec<_> = cam
            .iter()
            .filter(|c| i_setup_ids.contains(&c.mfg_setup_id))
            .collect();
        let i_nc: Vec<_> = nc.iter().filter(|n| &n.item_id == item_id).collect();
        let i_nc_ids: std::collections::HashSet<Uuid> = i_nc.iter().map(|n| n.id).collect();
        let i_jobs: Vec<_> = jobs
            .iter()
            .filter(|j| i_nc_ids.contains(&j.nc_program_id))
            .collect();
        let i_job_ids: std::collections::HashSet<Uuid> = i_jobs.iter().map(|j| j.id).collect();
        let i_insp: Vec<_> = inspections
            .iter()
            .filter(|i| {
                i.item_id == Some(*item_id)
                    || i.production_job_id.is_some_and(|j| i_job_ids.contains(&j))
            })
            .collect();

        let in_machining = i_jobs.iter().any(|j| j.status == "in_progress");
        let done = i_jobs.iter().any(|j| j.status == "done");
        let released = i_nc.iter().any(|n| n.released);
        let status: String = if in_machining {
            "being_machined".into()
        } else if done {
            match i_insp.iter().find(|i| i.passed.is_some()) {
                Some(i) if i.passed == Some(true) => "completed".into(),
                Some(_) => "rejected".into(),
                None => "awaiting_inspection".into(),
            }
        } else if released {
            "ready_for_machining".into()
        } else if !i_cam.is_empty() {
            "in_cam".into()
        } else {
            "needs_cad".into()
        };
        items.push(serde_json::json!({
            "item_id": item_id,
            "status": status,
            "nc_programs": i_nc.iter().filter(|n| sees || n.released).count(),
            "production_jobs": i_jobs.len(),
        }));
    }

    let mut buckets: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    for it in &items {
        if let Some(s) = it["status"].as_str() {
            *buckets.entry(s.to_string()).or_insert(0) += 1;
        }
    }
    Ok(serde_json::json!({ "items": items, "buckets": buckets }).into())
}

// ── 3D printing + sheet metal ───────────────────────────────────────────

#[derive(Deserialize)]
pub struct CreatePrintJobReq {
    pub item_id: Uuid,
    pub file_version_id: Option<Uuid>,
    pub printer_id: Option<Uuid>,
    pub material: Option<String>,
    pub slicer_profile: Option<String>,
    pub orientation: Option<String>,
    pub supports: Option<bool>,
    pub layer_height_mm: Option<f64>,
    pub estimated_minutes: Option<i32>,
    pub machine_file_sha: Option<String>,
}

#[derive(Deserialize)]
pub struct SetPrintJobStatusReq {
    pub status: String,
}

#[derive(Deserialize)]
pub struct CreateSheetMetalReq {
    pub item_id: Uuid,
    pub file_version_id: Option<Uuid>,
    pub material: Option<String>,
    pub thickness_mm: Option<f64>,
    pub bend_radius_mm: Option<f64>,
    pub k_factor: Option<f64>,
    pub bend_table: Option<serde_json::Value>,
    pub flat_pattern_sha: Option<String>,
    pub cutting_operation: Option<String>,
    pub forming_operation: Option<String>,
}

/// GET /print-jobs
pub async fn list_print_jobs(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    Ok(
        serde_json::json!({ "print_jobs": pdm_db::list_print_jobs(&state.pool, org).await? })
            .into(),
    )
}

/// POST /print-jobs
pub async fn create_print_job(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<CreatePrintJobReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "editor")?.clone();
    let org = require_org(&authed);
    let p = pdm_db::create_print_job(
        &state.pool,
        org,
        body.item_id,
        body.file_version_id,
        body.printer_id,
        body.material.as_deref(),
        body.slicer_profile.as_deref(),
        body.orientation.as_deref(),
        body.supports.unwrap_or(false),
        body.layer_height_mm,
        body.estimated_minutes,
        body.machine_file_sha.as_deref(),
    )
    .await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "print_job.created",
        "print_job",
        Some(p.id),
        Some(serde_json::json!({ "status": p.status, "item_id": body.item_id })),
    )
    .await?;
    Ok(serde_json::json!({ "print_job": p }).into())
}

/// POST /print-jobs/{id}/status
pub async fn set_print_job_status(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
    Json(body): Json<SetPrintJobStatusReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "operator")?.clone();
    let org = require_org(&authed);
    let p = pdm_db::set_print_job_status(&state.pool, org, id, &body.status).await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "print_job.status_changed",
        "print_job",
        Some(p.id),
        Some(serde_json::json!({ "status": p.status })),
    )
    .await?;
    Ok(serde_json::json!({ "print_job": p }).into())
}

/// GET /sheet-metal
pub async fn list_sheet_metal(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    Ok(
        serde_json::json!({ "sheet_metal": pdm_db::list_sheet_metal(&state.pool, org).await? })
            .into(),
    )
}

/// POST /sheet-metal
pub async fn create_sheet_metal(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<CreateSheetMetalReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "editor")?;
    let org = require_org(&authed);
    let s = pdm_db::create_sheet_metal(
        &state.pool,
        org,
        body.item_id,
        body.file_version_id,
        body.material.as_deref(),
        body.thickness_mm,
        body.bend_radius_mm,
        body.k_factor,
        body.bend_table.as_ref(),
        body.flat_pattern_sha.as_deref(),
        body.cutting_operation.as_deref(),
        body.forming_operation.as_deref(),
    )
    .await?;
    Ok(serde_json::json!({ "sheet_metal_spec": s }).into())
}

// ── Per-item sheet metal: spec editing + flat-pattern DXF ───────────────

/// Marks a 3D model as a sheet-metal part (or edits its spec). The presence
/// of a spec row is what distinguishes sheet-metal parts from other items
/// in the listings and enables flat-pattern export.
#[derive(Deserialize)]
pub struct SaveItemSheetMetalReq {
    pub material: Option<String>,
    pub thickness_mm: Option<f64>,
    pub bend_radius_mm: Option<f64>,
    pub k_factor: Option<f64>,
}

async fn owned_item(
    state: &AppState,
    org: Uuid,
    item_id: Uuid,
) -> Result<pdm_core::Item, AppError> {
    pdm_db::get_item(&state.pool, item_id, org)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("item {item_id}"))))
}

/// GET /items/{item_id}/sheet-metal — the item's sheet-metal spec, if any,
/// plus its router-part state when it is one.
pub async fn item_sheet_metal(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    owned_item(&state, org, item_id).await?;
    let spec = pdm_db::get_item_sheet_metal(&state.pool, org, item_id).await?;
    let router_part = pdm_db::is_onshape_router_part(&state.pool, org, item_id).await?;
    let onshape_origin = pdm_db::list_properties(&state.pool, item_id)
        .await
        .map(|props| {
            props
                .iter()
                .any(|p| {
                    p.prop_key == "onshape.document_id"
                        && p.value.as_str().is_some_and(|v| !v.trim().is_empty())
                })
        })
        .unwrap_or(false);
    let mut out = serde_json::json!({
        "sheet_metal_spec": spec,
        "item_id": item_id,
        "router_part": router_part,
        "onshape_origin": onshape_origin,
        "router_status": null,
        "router_error": null,
    });
    if router_part {
        // Ready when the item carries a flat pattern; generating while a
        // conversion or flat-pattern job for the head runs; failed with the
        // job's reason when the last such job died.
        let file = pdm_db::get_file(&state.pool, item_id).await?;
        let head = match file {
            Some(f) => pdm_db::get_head_version(&state.pool, f.id).await?,
            None => None,
        };
        if spec.as_ref().is_some_and(|s| s.flat_pattern_sha.is_some()) {
            out["router_status"] = serde_json::json!("ready");
        } else if let Some(head) = head {
            if pdm_db::active_job_for_version(&state.pool, org, "sheet.flat-pattern", head.id)
                .await?
                .is_some()
                || pdm_db::active_job_for_version(&state.pool, org, "cad.solidcraft", head.id)
                    .await?
                    .is_some()
            {
                out["router_status"] = serde_json::json!("generating");
            } else if let Some(err) = sqlx::query_scalar::<_, String>(
                "SELECT last_error FROM jobs WHERE org_id = $1 \
                 AND payload->>'version_id' = $2 \
                 AND kind IN ('sheet.flat-pattern', 'cad.solidcraft') \
                 AND status IN ('failed', 'dead') \
                 ORDER BY created_at DESC LIMIT 1",
            )
            .bind(org)
            .bind(head.id.to_string())
            .fetch_optional(&state.pool)
            .await
            .map_err(PdmError::Db)?
            {
                out["router_status"] = serde_json::json!("failed");
                out["router_error"] = serde_json::json!(err);
            } else {
                out["router_status"] = serde_json::json!("none");
            }
        }
    }
    Ok(out.into())
}

/// POST /items/{item_id}/sheet-metal — create or update the spec.
pub async fn save_item_sheet_metal(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
    Json(body): Json<SaveItemSheetMetalReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "editor")?;
    let org = require_org(&authed);
    owned_item(&state, org, item_id).await?;
    let s = pdm_db::upsert_item_sheet_metal(
        &state.pool,
        org,
        item_id,
        body.material.as_deref(),
        body.thickness_mm,
        body.bend_radius_mm,
        body.k_factor,
    )
    .await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "item.sheet_metal",
        "item",
        Some(item_id),
        None,
    )
    .await?;
    Ok(serde_json::json!({ "sheet_metal_spec": s }).into())
}

/// POST /items/{item_id}/flat-pattern — attach a generated flat-pattern DXF
/// (raw bytes). The blob is content-addressed like every other upload.
pub async fn upload_item_flat_pattern(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
    body: Bytes,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "editor")?;
    let org = require_org(&authed);
    owned_item(&state, org, item_id).await?;
    if body.is_empty() {
        return Err(AppError(PdmError::Validation("empty upload".into())));
    }
    if body.len() as u64 > state.max_upload {
        return Err(AppError(PdmError::Validation(format!(
            "flat pattern exceeds the {} byte upload limit",
            state.max_upload
        ))));
    }
    let (sha, size) = state
        .store
        .put_content_addressed(&body)
        .await
        .map_err(|e| AppError(PdmError::Storage(e.to_string())))?;
    pdm_db::upload_blob(
        &state.pool,
        org,
        &sha,
        i64::try_from(size).map_err(|_| PdmError::Validation("file too large".into()))?,
        &sha,
    )
    .await?;
    let s = pdm_db::set_item_flat_pattern(&state.pool, org, item_id, &sha).await?;
    // Pin a revision-bound artifact to the item's head version so nests can
    // reference the exact CAD revision this uploaded DXF belongs to.
    if let Ok(Some(file)) = pdm_db::get_file(&state.pool, item_id).await
        && let Ok(Some(head)) = pdm_db::get_head_version(&state.pool, file.id).await
    {
        let _ = pdm_db::create_flat_pattern_artifact(
            &state.pool,
            org,
            item_id,
            head.id,
            &sha,
            i64::try_from(size).map_err(|_| PdmError::Validation("file too large".into()))?,
            "uploaded",
            "user upload",
            "unknown",
            "uploaded flat pattern",
        )
        .await;
        // Record it in the item's output registry too (issue #86), marked as
        // attached by hand so it is never mistaken for a generated file.
        let _ = pdm_db::create_item_output(
            &state.pool,
            org,
            item_id,
            pdm_core::ItemOutput::KIND_FLAT_PATTERN_DXF,
            &sha,
            i64::try_from(size).map_err(|_| PdmError::Validation("file too large".into()))?,
            head.id,
            "uploaded",
            "user upload",
            &serde_json::json!({}),
        )
        .await;
    }
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "item.flat_pattern",
        "item",
        Some(item_id),
        None,
    )
    .await?;
    Ok(serde_json::json!({ "sheet_metal_spec": s }).into())
}

/// POST /items/{item_id}/flat-pattern/generate — queue a `sheet.flat-pattern`
/// job: run the engine's `sheet.export_dxf` on the head version's design and
/// attach the result to the item's sheet-metal spec.
pub async fn generate_item_flat_pattern(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "editor")?;
    let org = require_org(&authed);
    owned_item(&state, org, item_id).await?;
    let file = pdm_db::get_file(&state.pool, item_id)
        .await?
        .ok_or_else(|| AppError(PdmError::Validation("item has no file yet".into())))?;
    let head = pdm_db::get_head_version(&state.pool, file.id)
        .await?
        .ok_or_else(|| {
            AppError(PdmError::Validation(
                "item has no checked-in version yet".into(),
            ))
        })?;
    let payload = serde_json::json!({
        "version_id": head.id,
        "item_id": item_id,
        "filename": file.filename,
    });
    let job = pdm_db::enqueue_job(&state.pool, org, "sheet.flat-pattern", &payload).await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "item.flat_pattern_generate",
        "item",
        Some(item_id),
        None,
    )
    .await?;
    Ok(serde_json::json!({ "job": job, "item_id": item_id }).into())
}

/// POST /items/{item_id}/router-part — make (or unmake) an existing
/// Onshape-sourced item a router part. Making it queues the head version's
/// conversion or flat pattern, as a router send would.
pub async fn set_item_router_part(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "editor")?;
    let org = require_org(&authed);
    owned_item(&state, org, item_id).await?;
    let make = body
        .get("make")
        .and_then(serde_json::Value::as_bool)
        .ok_or_else(|| AppError(PdmError::Validation("make must be true or false".into())))?;
    if make {
        // Only Onshape-sourced items can be made router parts.
        let origin = pdm_db::list_properties(&state.pool, item_id)
            .await
            .map(|props| {
                props.iter().any(|p| {
                    p.prop_key == "onshape.document_id"
                        && p.value.as_str().is_some_and(|v| !v.trim().is_empty())
                })
            })
            .unwrap_or(false);
        if !origin {
            return Err(AppError(PdmError::BadRequest(
                "only items imported from Onshape can be made router parts".into(),
            )));
        }
        let cli_ready = std::env::var("PDM_SOLVECRAFT_CLI").is_ok_and(|p| !p.trim().is_empty())
            && pdm_db::host_tool_setting(&state.pool, pdm_db::ToolKey::CadCli)
                .await?
                .enabled;
        if !cli_ready {
            return Err(AppError(PdmError::BadRequest(
                "Making a router part requires the SolidCraft CLI to be configured and enabled in Settings › System".into(),
            )));
        }
        let job_id = pdm_db::set_onshape_router_part(&state.pool, org, item_id).await?;
        pdm_db::record_audit(
            &state.pool,
            org,
            Some(user.id),
            "",
            "item.router_part",
            "item",
            Some(item_id),
            None,
        )
        .await?;
        return Ok(serde_json::json!({
            "router_part": true,
            "job": job_id.map(|id| serde_json::json!({"id": id})),
        })
        .into());
    }
    pdm_db::clear_onshape_router_part(&state.pool, org, item_id).await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "item.router_part_unmark",
        "item",
        Some(item_id),
        None,
    )
    .await?;
    Ok(serde_json::json!({ "router_part": false }).into())
}

// ── Export units for flat-pattern DXF (Settings › Units) ─────────────────

/// The export unit the requester gets: their own override where they set one,
/// the organization default otherwise (`pdm_core::units`). A caller without a
/// user identity (a token with no user behind it) gets the organization default.
async fn effective_export_unit(
    state: &AppState,
    authed: &Authed,
) -> Result<pdm_core::units::LengthUnit, AppError> {
    let org = pdm_db::get_org_units(&state.pool, authed.org_id).await?;
    let user = match authed.user_id() {
        Some(id) => pdm_db::get_user_unit_prefs(&state.pool, id).await?,
        None => pdm_core::units::UserUnitPrefs::default(),
    };
    Ok(org.with_user_overrides(&user).export)
}

/// Rescale a stored flat-pattern DXF into the requester's export unit: the
/// geometry and the `$INSUNITS` header follow the unit, so a CAD program reads
/// the file at the right size. `None` means the stored bytes are what the
/// requester gets: millimetres, or a file that cannot be read as DXF (an
/// unsupported entity) — it stays a valid file, in its own units.
fn dxf_rescaled_for_export(data: &[u8], unit: pdm_core::units::LengthUnit) -> Option<Vec<u8>> {
    if unit != pdm_core::units::LengthUnit::Inch {
        return None;
    }
    match pdm_nesting::dxf::convert_units(
        &String::from_utf8_lossy(data),
        pdm_nesting::dxf::Unit::Inch,
    ) {
        Ok(out) => Some(out.into_bytes()),
        Err(_) => None,
    }
}

/// GET /items/{item_id}/flat-pattern — download the item's flat-pattern DXF.
pub async fn download_item_flat_pattern(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
) -> Result<Response, AppError> {
    let org = require_org(&authed);
    let item = owned_item(&state, org, item_id).await?;
    let spec = pdm_db::get_item_sheet_metal(&state.pool, org, item_id)
        .await?
        .and_then(|s| s.flat_pattern_sha)
        .ok_or_else(|| {
            AppError(PdmError::NotFound(format!(
                "item {} has no flat pattern attached",
                item.part_number
            )))
        })?;
    let blob = pdm_db::get_blob_by_sha(&state.pool, org, &spec)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("flat pattern blob".into())))?;
    let data = state
        .store
        .get_by_sha(&blob.sha256)
        .await
        .map_err(|e| AppError(PdmError::Storage(e.to_string())))?;
    // The stored flat pattern is rescaled into the requester's export unit
    // (Settings › Units); a file that cannot be rescaled is served as stored.
    let unit = effective_export_unit(&state, &authed).await?;
    let data = dxf_rescaled_for_export(&data, unit).unwrap_or(data);
    // The digest describes the bytes this response serves, converted or not.
    let digest = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(&data);
        hex::encode(h.finalize())
    };
    axum::http::Response::builder()
        .status(200)
        .header("content-type", "application/dxf")
        .header("content-length", data.len().to_string())
        .header("content-digest", format!("sha-256={digest}"))
        .header(
            "content-disposition",
            format!(
                "attachment; filename=\"{}-flat.dxf\"",
                item.part_number
                    .chars()
                    .map(|c| if matches!(c, '/' | '\\' | ':') {
                        '_'
                    } else {
                        c
                    })
                    .collect::<String>()
            ),
        )
        .body(axum::body::Body::from(data))
        .map_err(|e| AppError(PdmError::Internal(format!("response build: {e}"))))
}

/// Resolve the item's nestable flat-pattern DXF text (latest revision-bound
/// artifact → spec pointer → head DXF version).
async fn flat_pattern_text(state: &AppState, org: Uuid, item_id: Uuid) -> Result<String, AppError> {
    let req = NestPartReq {
        item_id,
        file_version_id: None,
        layer_cut: None,
        layers_mark: None,
        layer_roles: None,
        unit: None,
        quantity: 1,
        mirror: false,
        allow_mirror: true,
        grain: None,
        step_angle: 90.0,
        priority: 1,
        label: None,
        use_bounding_box: false,
        common_edge: false,
        min_qty: 0,
        filler_qty: 0,
        filler: false,
    };
    let src = resolve_part_source(state, org, &req).await?;
    let blob = pdm_db::get_blob_by_sha(&state.pool, org, &src.dxf_sha)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("flat pattern blob".into())))?;
    let data = state
        .store
        .get_by_sha(&blob.sha256)
        .await
        .map_err(|e| AppError(PdmError::Storage(e.to_string())))?;
    String::from_utf8(data).map_err(|e| {
        AppError(PdmError::Validation(format!(
            "flat pattern is not UTF-8: {e}"
        )))
    })
}

/// GET /items/{item_id}/flat-pattern/preview — an SVG preview of the item's
/// flat pattern for the nest part picker (profile / holes / marks).
pub async fn flat_pattern_preview(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
) -> Result<Response, AppError> {
    let org = require_org(&authed);
    owned_item(&state, org, item_id).await?;
    let text = flat_pattern_text(&state, org, item_id).await?;
    let dxf = pdm_nesting::dxf::parse(&text)
        .map_err(|e| AppError(PdmError::Validation(e.to_string())))?;
    let (cuts, marks) = pdm_nesting::part::auto_layers(&dxf, &[]);
    let prims = pdm_nesting::dxf::to_mm(&dxf, "unknown", "unknown");
    let assembled = pdm_nesting::part::assemble(
        &prims,
        &cuts,
        &marks,
        pdm_nesting::part::DEFAULT_CHORD_TOL,
        pdm_nesting::part::DEFAULT_JOIN_TOL,
    )
    .map_err(|e| AppError(PdmError::Validation(format!("{e:?}"))))?;
    let svg = pdm_nesting::sheet::render_parts_preview(&assembled.parts, 320.0, 200.0);
    axum::http::Response::builder()
        .status(200)
        .header("content-type", "image/svg+xml")
        .body(axum::body::Body::from(svg))
        .map_err(|e| AppError(PdmError::Internal(format!("response build: {e}"))))
}

/// GET /items/{item_id}/flat-pattern/layers — the layers of the item's
/// nestable flat pattern, each with the role the nest would guess for it:
/// "cut", "blind" (with the depth a `DEPTH_<mm>` name carries) or "mark".
/// The nest panel lists these as the part line's layer-role options, so a
/// line can pin what each layer is instead of leaving it to the names.
pub async fn flat_pattern_layers(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    owned_item(&state, org, item_id).await?;
    let text = flat_pattern_text(&state, org, item_id).await?;
    let dxf = pdm_nesting::dxf::parse(&text)
        .map_err(|e| AppError(PdmError::Validation(e.to_string())))?;
    let (_cuts, marks) = pdm_nesting::part::auto_layers(&dxf, &[]);
    let mut layers: Vec<String> = Vec::new();
    for p in &dxf.primitives {
        let l = p.layer();
        if !layers.iter().any(|x| x.eq_ignore_ascii_case(&l)) {
            layers.push(l);
        }
    }
    let rows = layers
        .into_iter()
        .map(|l| {
            let depth = pdm_nesting::cnc_layers::blind_depth(&l);
            let auto = if marks.iter().any(|m| m.eq_ignore_ascii_case(&l)) {
                "mark"
            } else if depth.is_some() {
                "blind"
            } else {
                "cut"
            };
            serde_json::json!({ "layer": l, "auto": auto, "depth_mm": depth })
        })
        .collect::<Vec<_>>();
    Ok(serde_json::json!({ "item_id": item_id, "layers": rows }).into())
}

// ── Generated outputs: the item's outputs folder (issue #86) ─────────────

/// GET /items/{item_id}/outputs — the item's generated outputs (its
/// `outputs/` folder): one entry per generated file — flat pattern DXF,
/// converted STEP, PDF drawing — with the exact source version and inputs it
/// came from, the release that pins it (when its source version was
/// released), and its state:
///
/// * `current` — the stored bytes match the recorded SHA-256, the source
///   version is still the head and the inputs have not changed;
/// * `stale` — the source version is no longer the head, or the inputs the
///   generator saw (the router-layers setting, or a redone conversion's
///   design) changed since; the reason says which. Regenerate to refresh it;
/// * `tampered` — the stored blob no longer hashes to the recorded SHA-256:
///   it changed outside the PDM and is not served as a verified file;
/// * `unavailable` — the blob could not be read at all.
///
/// Each flat pattern also carries `in_use`: true when its bytes are the
/// item's current flat pattern (the sheet-metal spec's), so several current
/// rows never leave the reader guessing which one the item resolves to.
///
/// Entries with `origin: "uploaded"` were attached by hand, never generated;
/// they carry no verified-generated claim.
pub async fn list_item_outputs(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let item = owned_item(&state, org, item_id).await?;
    let outputs = pdm_db::list_item_outputs(&state.pool, org, item_id).await?;
    // What "current" is measured against: the head version and the inputs a
    // generator would see today.
    let head = match pdm_db::get_file(&state.pool, item_id).await? {
        Some(file) => pdm_db::get_head_version(&state.pool, file.id).await?,
        None => None,
    };
    let org_defaults = pdm_db::get_org_nest_defaults(&state.pool, org).await?;
    // The same two sources the worker's generation reads, through the same
    // helpers it uses (pdm_core), so the check and the generator cannot drift
    // apart. The server runs the worker in-process, so both see the same
    // environment.
    let env_router_layers =
        pdm_core::env_flag_set(std::env::var("PDM_ROUTER_LAYERS").ok().as_deref());
    let router_layers_now =
        pdm_core::router_layers_enabled(env_router_layers, org_defaults.as_ref());
    // The worker records the effective flag: on for an Onshape router part
    // even when the org setting is off. Compare against that same value.
    let onshape_router = pdm_db::is_onshape_router_part(&state.pool, org, item_id).await?;
    let effective_router_layers = onshape_router || router_layers_now;
    // Which flat pattern the item actually carries today: the sheet-metal
    // spec's `flat_pattern_sha` is what the item's flat-pattern flows resolve
    // to, so the row whose bytes are that pattern is marked in use — several
    // "current" rows never leave the reader guessing which one it is.
    let current_flat = pdm_db::get_item_sheet_metal(&state.pool, org, item_id)
        .await?
        .and_then(|s| s.flat_pattern_sha);
    // The source versions' labels and the releases that pin them.
    let mut versions = std::collections::HashMap::new();
    let mut releases = std::collections::HashMap::new();
    // The release of each row with a release PDF: its label and kind.
    let mut revisions = std::collections::HashMap::new();
    for rev in pdm_db::list_revisions(&state.pool, item_id).await? {
        releases.insert(rev.version_id, rev.label.clone());
        revisions.insert(rev.id, (rev.label, rev.kind));
    }
    let mut rows = Vec::with_capacity(outputs.len());
    for o in &outputs {
        if !versions.contains_key(&o.source_version_id)
            && let Ok(Some(v)) = pdm_db::get_version(&state.pool, o.source_version_id).await
        {
            versions.insert(o.source_version_id, v);
        }
        let source = versions.get(&o.source_version_id);
        // Tamper detection: re-hash the stored bytes against the record.
        let (state, reason) = match state.store.verify_by_sha(&o.sha256).await {
            Ok(()) => {
                let mut reasons = Vec::new();
                // A release PDF belongs to its release, so a newer head never makes it stale.
                match (head.as_ref(), source) {
                    (Some(h), Some(s))
                        if h.id != o.source_version_id && o.revision_id.is_none() =>
                    {
                        reasons.push(format!(
                            "generated from v{}; v{} is the head version",
                            s.seq, h.seq
                        ))
                    }
                    _ => {}
                }
                if o.kind == pdm_core::ItemOutput::KIND_FLAT_PATTERN_DXF {
                    let recorded = o.inputs.get("router_layers").and_then(|v| v.as_bool());
                    if let Some(recorded) = recorded
                        && recorded != effective_router_layers
                    {
                        reasons.push(
                            "the router-layers setting changed since this was generated".into(),
                        );
                    }
                    // A redone conversion replaces the version's .sc artifact
                    // without creating a version, so the head check alone
                    // would miss it: compare the design the generator saw
                    // with the design this version carries now.
                    if o.inputs.get("design_source").and_then(|v| v.as_str()) == Some("converted")
                        && let Some(recorded) =
                            o.inputs.get("design_sha256").and_then(|v| v.as_str())
                        && let Ok(artifact) =
                            pdm_db::get_solidcraft_artifact(&state.pool, o.source_version_id).await
                        && let Some(current) = artifact.sha256
                        && current != recorded
                    {
                        reasons.push(
                            "the design file changed since this was generated (the conversion \
                             was redone)"
                                .into(),
                        );
                    }
                }
                if reasons.is_empty() {
                    ("current".to_string(), None)
                } else {
                    ("stale".to_string(), Some(reasons.join("; ")))
                }
            }
            Err(pdm_storage::StorageError::IntegrityMismatch { .. }) => (
                "tampered".to_string(),
                Some(
                    "the stored file no longer matches its recorded SHA-256: it changed \
                     outside the PDM and must be regenerated"
                        .into(),
                ),
            ),
            Err(e) => (
                "unavailable".to_string(),
                Some(format!("the stored file could not be read: {e}")),
            ),
        };
        // The release of a release PDF, and the drawing it shows.
        let release = o.revision_id.map(|rid| {
            let (label, kind) = revisions.get(&rid).cloned().unwrap_or_default();
            serde_json::json!({ "id": rid, "label": label, "kind": kind })
        });
        let drawing_name = o
            .inputs
            .get("drawing")
            .and_then(|d| d.get("name"))
            .and_then(|n| n.as_str());
        // SolidCraft rebuilt the design of this flat pattern with another body shape. The PDM
        // shows its texts and does not refuse anything.
        let (rebuilt_differently, rebuilt_bodies) = pdm_core::rebuilt_texts(&o.inputs);
        rows.push(serde_json::json!({
            "id": o.id,
            "kind": o.kind,
            "kind_label": pdm_core::ItemOutput::kind_label(&o.kind),
            "sha256": o.sha256,
            "size_bytes": o.size_bytes,
            "source_version_id": o.source_version_id,
            "source_version_seq": source.map(|v| v.seq),
            "origin": o.origin,
            "generator": o.generator,
            "inputs": o.inputs,
            "rebuilt_differently": rebuilt_differently,
            "rebuilt_bodies": rebuilt_bodies,
            "state": state,
            "state_reason": reason,
            "release": release,
            "drawing": o.drawing,
            "drawing_name": drawing_name,
            "in_use": o.kind == pdm_core::ItemOutput::KIND_FLAT_PATTERN_DXF
                && current_flat.as_deref() == Some(o.sha256.as_str()),
            "pinned_release": releases.get(&o.source_version_id),
            "created_at": o.created_at,
        }));
    }
    Ok(serde_json::json!({
        "item_id": item_id,
        "part_number": item.part_number,
        "head_version_seq": head.as_ref().map(|h| h.seq),
        "outputs": rows,
    }).into())
}

/// The verified bytes of one recorded output. The bytes are checked against the recorded
/// SHA-256: an output whose blob changed outside the PDM is refused (409) instead of being
/// served as if it were the verified generated file, and one whose blob is gone answers 404.
/// The bytes are read once: the same read verifies them against the record and returns them.
pub(crate) async fn read_verified_output(
    state: &AppState,
    out: &pdm_core::ItemOutput,
) -> Result<Vec<u8>, AppError> {
    // A recorded output whose blob is gone is not found: say so instead of
    // failing with a storage error.
    if !state.store.exists(&out.sha256).await {
        return Err(AppError(PdmError::NotFound(format!(
            "output {} is recorded, but its stored file is missing",
            out.id
        ))));
    }
    state
        .store
        .get_verified_by_sha(&out.sha256)
        .await
        .map_err(|e| match e {
            // A release PDF is never made again, so the fix is the file from a backup.
            pdm_storage::StorageError::IntegrityMismatch { .. } if out.revision_id.is_some() => {
                AppError(PdmError::Conflict(
                    "this release PDF was changed outside the PDM (it no longer matches its \
                     recorded SHA-256). Restore the stored file from a backup."
                        .into(),
                ))
            }
            pdm_storage::StorageError::IntegrityMismatch { .. } => AppError(PdmError::Conflict(
                "this output was modified outside the PDM (it no longer matches its recorded \
                 SHA-256); regenerate it"
                    .into(),
            )),
            other => AppError(PdmError::Storage(other.to_string())),
        })
}

/// GET /items/{item_id}/outputs/{output_id} — download one recorded output.
/// The stored bytes are checked against the recorded SHA-256 first (see
/// [`read_verified_output`]).
pub async fn download_item_output(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path((item_id, output_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, AppError> {
    let org = require_org(&authed);
    let item = owned_item(&state, org, item_id).await?;
    let out = pdm_db::get_item_output(&state.pool, org, output_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("output {output_id}"))))?;
    if out.item_id != item_id {
        return Err(AppError(PdmError::NotFound(format!(
            "output {output_id} is not on item {item_id}"
        ))));
    }
    let data = read_verified_output(&state, &out).await?;
    // A release PDF is named for its release and drawing, the others for the part.
    let file_name = match out.revision_id {
        Some(rid) => {
            let label = pdm_db::list_revisions(&state.pool, item_id)
                .await?
                .into_iter()
                .find(|rev| rev.id == rid)
                .map(|rev| rev.label)
                .unwrap_or_default();
            let drawing_name = out
                .inputs
                .get("drawing")
                .and_then(|d| d.get("name"))
                .and_then(|n| n.as_str())
                .unwrap_or("");
            pdm_core::ItemOutput::release_download_name(&item.part_number, &label, drawing_name)
        }
        None => pdm_core::ItemOutput::download_name(&item.part_number, &out.kind),
    };
    let content_type = match out.kind.as_str() {
        pdm_core::ItemOutput::KIND_FLAT_PATTERN_DXF => "application/dxf",
        pdm_core::ItemOutput::KIND_STEP => "model/step",
        pdm_core::ItemOutput::KIND_PDF => "application/pdf",
        _ => "application/octet-stream",
    };
    axum::http::Response::builder()
        .status(200)
        .header("content-type", content_type)
        .header("content-length", data.len().to_string())
        .header("content-digest", format!("sha-256={}", out.sha256))
        .header(
            "content-disposition",
            format!("attachment; filename=\"{file_name}\""),
        )
        .body(axum::body::Body::from(data))
        .map_err(|e| AppError(PdmError::Internal(format!("response build: {e}"))))
}

/// POST /items/{item_id}/outputs/regenerate — queue a fresh generation of one
/// output kind for the item's head version. The existing outputs stay: a
/// successful run appends a new recorded output, so an output pinned to an
/// earlier release keeps its own row. A tampered head blob of this kind is
/// reported in `repaired`; the worker replaces that one key after it has the
/// new bytes. The job requires the CAD CLI: with it missing or turned off, the
/// job fails with the reason instead of ending "done" without producing anything.
#[derive(Deserialize)]
pub struct RegenerateOutputReq {
    /// 'flat_pattern_dxf' | 'step' ('pdf' has no generator yet).
    pub kind: String,
}

pub async fn regenerate_item_output(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(item_id): Path<Uuid>,
    Json(body): Json<RegenerateOutputReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "editor")?.clone();
    let org = require_org(&authed);
    owned_item(&state, org, item_id).await?;
    let file = pdm_db::get_file(&state.pool, item_id)
        .await?
        .ok_or_else(|| AppError(PdmError::Validation("item has no file yet".into())))?;
    let head = pdm_db::get_head_version(&state.pool, file.id)
        .await?
        .ok_or_else(|| {
            AppError(PdmError::Validation(
                "item has no checked-in version yet".into(),
            ))
        })?;
    // Report the head's tampered generated rows of this kind. The worker
    // rewrites only the key it is about to store, and only after it has the
    // new bytes, so a historical or shared hash is left alone and a failed
    // job does not drop the file.
    let mut repaired = Vec::new();
    if body.kind == pdm_core::ItemOutput::KIND_FLAT_PATTERN_DXF
        || body.kind == pdm_core::ItemOutput::KIND_STEP
    {
        for o in pdm_db::list_item_outputs(&state.pool, org, item_id).await? {
            if o.kind != body.kind || o.origin != "generated" || o.source_version_id != head.id {
                continue;
            }
            if let Err(pdm_storage::StorageError::IntegrityMismatch { .. }) =
                state.store.verify_by_sha(&o.sha256).await
            {
                repaired.push(o.id);
            }
        }
    }
    let payload = serde_json::json!({
        "version_id": head.id,
        "item_id": item_id,
        "filename": file.filename,
        // An explicit regeneration must not end "done" without producing
        // anything: with the CLI missing or turned off, the worker fails the
        // job with the reason instead of skipping it.
        "require_cli": true,
    });
    let job = match body.kind.as_str() {
        pdm_core::ItemOutput::KIND_FLAT_PATTERN_DXF => {
            pdm_db::enqueue_job(&state.pool, org, "sheet.flat-pattern", &payload).await?
        }
        pdm_core::ItemOutput::KIND_STEP => {
            if !pdm_core::is_cad_convert_path(&file.filename) {
                let ext = file
                    .filename
                    .rsplit_once('.')
                    .map(|(_, e)| e.to_lowercase())
                    .unwrap_or_default();
                return Err(AppError(PdmError::Validation(format!(
                    "the head file (.{ext}) does not convert to STEP"
                ))));
            }
            pdm_db::enqueue_job(&state.pool, org, "cad.convert", &payload).await?
        }
        pdm_core::ItemOutput::KIND_PDF => {
            return Err(AppError(PdmError::Validation(
                "no PDF generator is configured yet".into(),
            )));
        }
        other => {
            return Err(AppError(PdmError::Validation(format!(
                "unknown output kind '{other}'"
            ))));
        }
    };
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "item.output_regenerate",
        "item",
        Some(item_id),
        Some(serde_json::json!({ "kind": body.kind, "repaired": repaired })),
    )
    .await?;
    Ok(
        serde_json::json!({ "job": job, "item_id": item_id, "kind": body.kind, "repaired": repaired })
            .into(),
    )
}

// ── Package for production (issue #187) ──────────────────────────────────

/// The formats `POST /packages` accepts, in the order the manifest lists them.
const PACKAGE_FORMATS: [&str; 4] = ["native", "step", "pdf", "dxf"];
/// The most items one package may hold after assembly expansion — the same
/// limit as the flat-pattern export.
const PACKAGE_MAX_ITEMS: usize = 200;
/// How many levels of references the assembly expansion follows.
const PACKAGE_MAX_DEPTH: usize = 32;

/// Body of `POST /packages`.
#[derive(Deserialize)]
pub struct PackageReq {
    /// The items to package. Duplicates are dropped, the order kept.
    pub items: Vec<Uuid>,
    /// Which formats to include — any of "native", "step", "pdf", "dxf".
    /// Default: the native files.
    #[serde(default)]
    pub formats: Vec<String>,
    /// "latest" (the default) packages each item's head version; "released"
    /// packages each item's latest production release and refuses the whole
    /// package when any item has none.
    #[serde(default)]
    pub version: Option<String>,
    /// Follow the packaged versions' references and package the parts they use
    /// too: an assembly and its children.
    #[serde(default)]
    pub include_children: bool,
}

/// The formats of a package request: validated and deduplicated, in the order
/// they were asked for (the manifest and the ZIP follow that order). An empty
/// list means the native files.
fn package_formats(raw: &[String]) -> Result<Vec<&'static str>, AppError> {
    let mut formats: Vec<&'static str> = Vec::new();
    for name in raw {
        let name = name.trim().to_ascii_lowercase();
        let known = PACKAGE_FORMATS
            .iter()
            .find(|p| **p == name.as_str())
            .copied();
        match known {
            Some(f) => {
                if !formats.contains(&f) {
                    formats.push(f);
                }
            }
            None => {
                return Err(AppError(PdmError::BadRequest(format!(
                    "unknown format '{name}': use native, step, pdf or dxf"
                ))));
            }
        }
    }
    if formats.is_empty() {
        formats.push("native");
    }
    Ok(formats)
}

/// The version policy of a package request: true = released versions only.
fn package_released_only(raw: Option<&str>) -> Result<bool, AppError> {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        None | Some("") | Some("latest") => Ok(false),
        Some("released") => Ok(true),
        Some(other) => Err(AppError(PdmError::BadRequest(format!(
            "unknown version policy '{other}': use latest or released"
        )))),
    }
}

/// A file name made safe for the ZIP: the characters a path cannot hold become
/// underscores, and a name that is empty after that gets a fallback.
fn package_safe_name(name: &str, fallback: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '\0') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        fallback.to_string()
    } else {
        cleaned.to_string()
    }
}

/// One item's place in a package: the version it is packaged at and how it got
/// in (selected, or pulled in as a child of another packaged version).
struct PackageEntry {
    item_id: Uuid,
    part_number: Option<String>,
    description: Option<String>,
    version: Option<pdm_core::VersionDetail>,
    /// Whether the packaged version is the item's head (the item's current
    /// flat pattern, when it has one, belongs to the head).
    is_head: bool,
    /// The production release label of the packaged version, when it has one.
    revision: Option<String>,
    /// Why the item has no version ("the item has no checked-in version", "no
    /// production release yet"), when it could not be packaged.
    unresolved: Option<String>,
    /// The parent version that references this item, when it came in as a
    /// child of another packaged item.
    via: Option<PackageVia>,
}

/// Why a packaged item is in the package beyond the selection: the parent
/// version that references it. The parent's part number is looked up from the
/// package's own entries when the manifest is written.
#[derive(Clone)]
struct PackageVia {
    item_id: Uuid,
    version_seq: i32,
}

/// SolidCraft's texts of a packaged flat pattern: (all texts, texts about a changed body).
/// Only a generated flat pattern whose texts name a changed body gives them. A hand-attached
/// DXF, a flat pattern with no texts and one with texts about sketches only give none.
fn package_rebuilt_texts(
    origin: &str,
    inputs: &serde_json::Value,
) -> Option<(Vec<String>, Vec<String>)> {
    if origin != "generated" {
        return None;
    }
    let (all, bodies) = pdm_core::rebuilt_texts(inputs);
    if bodies.is_empty() {
        return None;
    }
    Some((all, bodies))
}

/// What became of one format of one packaged item.
enum PackageOutcome {
    /// A file going into the ZIP: its blob, the name it gets and where it came
    /// from (the version itself, or a recorded output row).
    File {
        format: &'static str,
        sha256: String,
        size_bytes: i64,
        name: String,
        output_id: Option<Uuid>,
        origin: Option<String>,
        note: Option<String>,
        /// SolidCraft's texts (all, about a changed body) of a generated flat pattern
        /// that it rebuilt with another shape. None for every other file.
        rebuilt: Option<(Vec<String>, Vec<String>)>,
    },
    /// Generation queued for this format — or already running for this exact
    /// version, reported rather than queued a second time.
    Queued {
        format: &'static str,
        job_id: Uuid,
        note: String,
    },
    /// Nothing to package and nothing queued: the reason says why.
    Missing { format: &'static str, reason: String },
}

/// The version an item is packaged at under the policy, with its release label
/// and, when there is none, the reason. "latest" takes the head version;
/// "released" takes the version the latest production release pins.
async fn package_pick_version(
    state: &AppState,
    item_id: Uuid,
    released_only: bool,
) -> Result<(Option<pdm_core::VersionDetail>, Option<String>, Option<String>, bool), AppError> {
    let Some(file) = pdm_db::get_file(&state.pool, item_id).await? else {
        return Ok((None, None, Some("the item has no checked-in version".into()), false));
    };
    let versions = pdm_db::list_version_details(&state.pool, file.id).await?;
    let Some(head) = versions.first() else {
        return Ok((None, None, Some("the item has no checked-in version".into()), false));
    };
    let revisions = pdm_db::list_revisions(&state.pool, item_id).await?;
    // list_revisions orders by release time, so the last production row is
    // the newest production release. Preliminary releases do not count: a
    // released-only package ships production releases.
    let production: Vec<&pdm_core::FileRevision> =
        revisions.iter().filter(|r| r.kind == "production").collect();
    let is_head = |v: &pdm_core::VersionDetail| v.id == head.id;
    if released_only {
        let Some(release) = production.last() else {
            return Ok((None, None, Some("no production release yet".into()), false));
        };
        return match versions.iter().find(|v| v.id == release.version_id) {
            Some(v) => Ok((Some(v.clone()), Some(release.label.clone()), None, is_head(v))),
            None => Ok((
                None,
                None,
                Some("the release's version is no longer on the item".into()),
                false,
            )),
        };
    }
    // The head version, carrying its release label when the head is released.
    let label = production
        .iter()
        .rfind(|r| r.version_id == head.id)
        .map(|r| r.label.clone());
    Ok((Some(head.clone()), label, None, true))
}

/// Resolve the package's item set: the selected items, then — with
/// `include_children` — the items their packaged versions reference, level by
/// level. Every item appears once; the order is the selection first, then the
/// discovery order. A package holds at most [`PACKAGE_MAX_ITEMS`] items.
async fn package_resolve_items(
    state: &AppState,
    org: Uuid,
    seeds: &[Uuid],
    released_only: bool,
    include_children: bool,
) -> Result<Vec<PackageEntry>, AppError> {
    let mut entries: Vec<PackageEntry> = Vec::new();
    let mut seen: std::collections::HashSet<Uuid> = std::collections::HashSet::new();
    let mut queue: std::collections::VecDeque<(Uuid, Option<PackageVia>, usize)> =
        std::collections::VecDeque::new();
    for id in seeds {
        if seen.insert(*id) {
            queue.push_back((*id, None, 0));
        }
    }
    while let Some((item_id, via, depth)) = queue.pop_front() {
        let item = pdm_db::get_item(&state.pool, item_id, org).await?;
        let (part_number, description, version, is_head, revision, unresolved) = match item {
            None => (None, None, None, false, None, Some("item not found in this organization".into())),
            Some(item) => {
                let (version, revision, unresolved, is_head) =
                    package_pick_version(state, item_id, released_only).await?;
                (
                    Some(item.part_number),
                    Some(item.description),
                    version,
                    is_head,
                    revision,
                    unresolved,
                )
            }
        };
        entries.push(PackageEntry {
            item_id,
            part_number,
            description,
            version,
            is_head,
            revision,
            unresolved,
            via,
        });
        if entries.len() > PACKAGE_MAX_ITEMS {
            return Err(AppError(PdmError::BadRequest(format!(
                "the package would hold more than {PACKAGE_MAX_ITEMS} items; narrow the selection \
                 or leave out the assembly children"
            ))));
        }
        // The expansion: the packaged version's references pull in the parts
        // it uses. References point at versions that already exist, so they
        // cannot cycle; the seen set keeps an item in the package once.
        if include_children
            && let Some(version) = entries.last().and_then(|e| e.version.as_ref())
        {
            if depth >= PACKAGE_MAX_DEPTH {
                let (_, total) = pdm_db::version_reference_page(
                    &state.pool,
                    org,
                    version.id,
                    true,
                    0,
                    1,
                )
                .await?;
                if total > 0 {
                    return Err(AppError(PdmError::BadRequest(format!(
                        "the assembly is deeper than {PACKAGE_MAX_DEPTH} levels"
                    ))));
                }
            } else {
                let parent = PackageVia {
                    item_id,
                    version_seq: version.seq,
                };
                let mut offset = 0_i64;
                loop {
                    let (refs, total) = pdm_db::version_reference_page(
                        &state.pool,
                        org,
                        version.id,
                        true,
                        offset,
                        PACKAGE_MAX_ITEMS as i64,
                    )
                    .await?;
                    if refs.is_empty() {
                        break;
                    }
                    for r in refs {
                        if seen.insert(r.item_id) {
                            queue.push_back((r.item_id, Some(parent.clone()), depth + 1));
                        }
                    }
                    offset += PACKAGE_MAX_ITEMS as i64;
                    if offset >= total {
                        break;
                    }
                }
            }
        }
    }
    Ok(entries)
}

/// Why generation cannot run on this server, or `None` when it can: the CAD
/// CLI must be configured and turned on in Settings › System. An unreadable
/// setting reads as on, the way the worker reads it.
async fn package_cli_block(state: &AppState) -> Option<String> {
    let configured = std::env::var("PDM_SOLVECRAFT_CLI")
        .ok()
        .is_some_and(|s| !s.trim().is_empty());
    if !configured {
        return Some("the SolidCraft CLI is not configured (Settings › System)".into());
    }
    match pdm_db::host_tool_setting(&state.pool, pdm_db::ToolKey::CadCli).await {
        Ok(setting) if !setting.enabled => {
            Some("the SolidCraft CLI is turned off in Settings › System".into())
        }
        Ok(_) | Err(_) => None,
    }
}

/// Why a blob could not be read for a package.
enum BlobRead {
    /// The bytes no longer match the recorded SHA-256: the file changed
    /// outside the PDM. Never packaged as a verified file.
    Tampered,
    /// The blob could not be read at all (gone, or a storage fault).
    Unreadable(String),
}

impl BlobRead {
    /// The reason the manifest reports for this failure.
    fn reason(&self) -> String {
        match self {
            Self::Tampered => "the stored file no longer matches its recorded SHA-256: it \
                               changed outside the PDM, so it is not packaged; regenerate it"
                .into(),
            Self::Unreadable(e) => format!("the stored file could not be read: {e}"),
        }
    }
}

/// Read a blob once per package: verified against its recorded SHA-256 and
/// kept in the request's cache, so a file shared by two items (or by two
/// formats of one item) is read once. Returns the byte count.
async fn read_package_blob(
    state: &AppState,
    bytes: &mut std::collections::HashMap<String, Vec<u8>>,
    sha: &str,
) -> Result<usize, BlobRead> {
    if let Some(data) = bytes.get(sha) {
        return Ok(data.len());
    }
    match state.store.get_verified_by_sha(sha).await {
        Ok(data) => {
            let len = data.len();
            bytes.insert(sha.to_string(), data);
            Ok(len)
        }
        Err(pdm_storage::StorageError::IntegrityMismatch { .. }) => Err(BlobRead::Tampered),
        Err(e) => Err(BlobRead::Unreadable(e.to_string())),
    }
}

/// Queue the generation of one missing output, or report why it cannot be
/// queued: the caller's role, the server's CLI, or a job already running for
/// this exact version (reported, not queued a second time).
#[allow(clippy::too_many_arguments)]
async fn package_queue_generation(
    state: &AppState,
    org: Uuid,
    entry: &PackageEntry,
    version: &pdm_core::VersionDetail,
    format: &'static str,
    job_kind: &str,
    what: &str,
    can_generate: bool,
    cli_block: Option<&str>,
) -> Result<PackageOutcome, AppError> {
    // A job already queued or running for this version: report it instead of
    // queueing the same generation twice (a re-packaged package must not pile
    // up conversions of one version).
    if let Some(job_id) =
        pdm_db::active_job_for_version(&state.pool, org, job_kind, version.id).await?
    {
        return Ok(PackageOutcome::Queued {
            format,
            job_id,
            note: "already running".into(),
        });
    }
    if !can_generate {
        return Ok(PackageOutcome::Missing {
            format,
            reason: format!("no {what} output, and generating one needs the editor role"),
        });
    }
    if let Some(block) = cli_block {
        return Ok(PackageOutcome::Missing {
            format,
            reason: format!("no {what} output; {block}"),
        });
    }
    let payload = serde_json::json!({
        "version_id": version.id,
        "item_id": entry.item_id,
        "filename": version.filename,
        // An explicit generation must not end "done" without producing
        // anything: with the CLI gone by now, the job fails with the reason.
        "require_cli": true,
    });
    let job = pdm_db::enqueue_job(&state.pool, org, job_kind, &payload).await?;
    Ok(PackageOutcome::Queued {
        format,
        job_id: job.id,
        note: "queued".into(),
    })
}

/// Rescale a packaged flat-pattern DXF into the export unit and store the result
/// as its own content-addressed blob, so the manifest can name the file the ZIP
/// actually holds. `None` means the stored file goes in as it is (millimetres,
/// or a file that cannot be read as DXF).
async fn package_dxf_rescaled(
    state: &AppState,
    bytes: &mut std::collections::HashMap<String, Vec<u8>>,
    sha: &str,
    unit: pdm_core::units::LengthUnit,
) -> Result<Option<(String, i64)>, AppError> {
    let Some(data) = bytes.get(sha) else {
        return Ok(None);
    };
    let Some(rescaled) = dxf_rescaled_for_export(data, unit) else {
        return Ok(None);
    };
    let (new_sha, len) = state
        .store
        .put_content_addressed(&rescaled)
        .await
        .map_err(|e| AppError(PdmError::Storage(e.to_string())))?;
    bytes.insert(new_sha.clone(), rescaled);
    Ok(Some((new_sha, len as i64)))
}

/// Resolve one format of one packaged item to a file, a queued generation or
/// a missing output with its reason.
#[allow(clippy::too_many_arguments)]
async fn package_resolve_format(
    state: &AppState,
    org: Uuid,
    entry: &PackageEntry,
    format: &'static str,
    can_generate: bool,
    cli_block: Option<&str>,
    export_unit: pdm_core::units::LengthUnit,
    bytes: &mut std::collections::HashMap<String, Vec<u8>>,
) -> Result<PackageOutcome, AppError> {
    let Some(version) = &entry.version else {
        return Ok(PackageOutcome::Missing {
            format,
            reason: entry
                .unresolved
                .clone()
                .unwrap_or_else(|| "the item has no version to package".into()),
        });
    };
    let part = package_safe_name(entry.part_number.as_deref().unwrap_or("item"), "item");
    let ext = version
        .filename
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match format {
        "native" => match read_package_blob(state, bytes, &version.sha256).await {
            Ok(_) => Ok(PackageOutcome::File {
                format,
                sha256: version.sha256.clone(),
                size_bytes: version.size_bytes,
                name: package_safe_name(
                    std::path::Path::new(&version.filename)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&part),
                    &part,
                ),
                output_id: None,
                origin: None,
                note: None,
                rebuilt: None,
            }),
            Err(e) => Ok(PackageOutcome::Missing {
                format,
                reason: e.reason(),
            }),
        },
        "step" => {
            // A STEP file is its own STEP: the checked-in bytes go in as they
            // are, and the ZIP writer folds them onto the native file.
            if matches!(ext.as_str(), "step" | "stp") {
                return match read_package_blob(state, bytes, &version.sha256).await {
                    Ok(_) => Ok(PackageOutcome::File {
                        format,
                        sha256: version.sha256.clone(),
                        size_bytes: version.size_bytes,
                        name: format!("{part}.step"),
                        output_id: None,
                        origin: None,
                        note: Some("the checked-in file is already STEP".into()),
                        rebuilt: None,
                    }),
                    Err(e) => Ok(PackageOutcome::Missing {
                        format,
                        reason: e.reason(),
                    }),
                };
            }
            // A recorded conversion of this exact version, newest first: the
            // outputs registry is the provenance view (issue #86). A blob
            // that changed outside the PDM is not used; the next candidate
            // (or the version's own pointer) is tried.
            let outputs = pdm_db::list_item_outputs(&state.pool, org, entry.item_id).await?;
            let mut tampered = false;
            for o in outputs.iter().filter(|o| {
                o.kind == pdm_core::ItemOutput::KIND_STEP && o.source_version_id == version.id
            }) {
                match read_package_blob(state, bytes, &o.sha256).await {
                    Ok(_) => {
                        return Ok(PackageOutcome::File {
                            format,
                            sha256: o.sha256.clone(),
                            size_bytes: o.size_bytes,
                            name: format!("{part}.step"),
                            output_id: Some(o.id),
                            origin: Some(o.origin.clone()),
                            note: None,
                            rebuilt: None,
                        })
                    }
                    Err(BlobRead::Tampered) => tampered = true,
                    Err(BlobRead::Unreadable(_)) => {}
                }
            }
            // The version's own converted-STEP pointer (a check-in from before
            // the outputs registry recorded conversions).
            if let Some(sha) = &version.derived_step_sha256
                && read_package_blob(state, bytes, sha).await.is_ok()
            {
                return Ok(PackageOutcome::File {
                    format,
                    sha256: sha.clone(),
                    size_bytes: version.derived_step_size_bytes.unwrap_or_default(),
                    name: format!("{part}.step"),
                    output_id: None,
                    origin: Some("generated".into()),
                    note: Some("the version's converted STEP".into()),
                    rebuilt: None,
                });
            }
            // A tampered conversion cannot queue its way out: the generator is
            // deterministic, so fresh bytes hash to the same key. The worker
            // replaces that one key only after it has the new bytes.
            if tampered {
                return Ok(PackageOutcome::Missing {
                    format,
                    reason: "the recorded STEP changed outside the PDM (it no longer matches its \
                             recorded SHA-256); regenerate it from the item's Outputs tab"
                        .into(),
                });
            }
            // Nothing recorded: queue a conversion when the file converts and
            // this server may run it, else say why there is no STEP.
            if pdm_core::is_cad_convert_path(&version.filename) {
                return package_queue_generation(
                    state,
                    org,
                    entry,
                    version,
                    format,
                    "cad.convert",
                    "STEP model",
                    can_generate,
                    cli_block,
                )
                .await;
            }
            Ok(PackageOutcome::Missing {
                format,
                reason: format!(
                    "no STEP model: the checked-in file (.{ext}) has no STEP conversion — check \
                     in a convertible CAD file (Inventor, FreeCAD, Rhino, IGES) or attach a STEP"
                ),
            })
        }
        "dxf" => {
            // A recorded flat pattern of this exact version, newest first
            // (generated or hand-attached: both are real flat patterns, and
            // the manifest records which one it is).
            let outputs = pdm_db::list_item_outputs(&state.pool, org, entry.item_id).await?;
            let mut tampered = false;
            for o in outputs.iter().filter(|o| {
                o.kind == pdm_core::ItemOutput::KIND_FLAT_PATTERN_DXF
                    && o.source_version_id == version.id
            }) {
                match read_package_blob(state, bytes, &o.sha256).await {
                    Ok(_) => {
                        // Rescale into the requester's export unit (Settings ›
                        // Units): the rescaled DXF becomes its own blob and the
                        // manifest points at it, still naming the recorded
                        // output. A file that cannot be rescaled goes in as it
                        // is.
                        let rescaled =
                            package_dxf_rescaled(state, bytes, &o.sha256, export_unit).await?;
                        let (sha_out, size_out, note) = match rescaled {
                            Some((sha_new, size_new)) => (
                                sha_new,
                                size_new,
                                Some(format!(
                                    "rescaled to the export unit (in); source flat pattern {}",
                                    o.sha256.get(..12).unwrap_or(&o.sha256)
                                )),
                            ),
                            None => (o.sha256.clone(), o.size_bytes, None),
                        };
                        return Ok(PackageOutcome::File {
                            format,
                            sha256: sha_out,
                            size_bytes: size_out,
                            name: format!("{part}-flat.dxf"),
                            output_id: Some(o.id),
                            origin: Some(o.origin.clone()),
                            note,
                            rebuilt: package_rebuilt_texts(&o.origin, &o.inputs),
                        })
                    }
                    Err(BlobRead::Tampered) => tampered = true,
                    Err(BlobRead::Unreadable(_)) => {}
                }
            }
            // The item's current flat pattern, when the packaged version is
            // the head (the spec's pattern belongs to the current design).
            if entry.is_head
                && let Some(spec) =
                    pdm_db::get_item_sheet_metal(&state.pool, org, entry.item_id).await?
                && let Some(sha) = &spec.flat_pattern_sha
                && let Ok(size) = read_package_blob(state, bytes, sha).await
            {
                let rescaled = package_dxf_rescaled(state, bytes, sha, export_unit).await?;
                let (sha_out, size_out, note) = match rescaled {
                    Some((sha_new, size_new)) => (
                        sha_new,
                        size_new,
                        "the item's current flat pattern, rescaled to the export unit (in)"
                            .to_string(),
                    ),
                    None => (
                        sha.clone(),
                        size as i64,
                        "the item's current flat pattern".to_string(),
                    ),
                };
                return Ok(PackageOutcome::File {
                    format,
                    sha256: sha_out,
                    size_bytes: size_out,
                    name: format!("{part}-flat.dxf"),
                    output_id: None,
                    origin: None,
                    note: Some(note),
                    rebuilt: None,
                });
            }
            if tampered {
                return Ok(PackageOutcome::Missing {
                    format,
                    reason: "the recorded flat pattern changed outside the PDM (it no longer \
                             matches its recorded SHA-256); regenerate it from the item's \
                             Outputs tab"
                        .into(),
                });
            }
            // Nothing recorded: queue a generation when the version has a
            // design to flatten, else say why.
            let design_ready = matches!(
                version.native_format.as_str(),
                "sc" | "solidcraft" | "solvecraft"
            ) || version.derived_solidcraft_sha256.is_some();
            if design_ready {
                return package_queue_generation(
                    state,
                    org,
                    entry,
                    version,
                    format,
                    "sheet.flat-pattern",
                    "flat pattern",
                    can_generate,
                    cli_block,
                )
                .await;
            }
            Ok(PackageOutcome::Missing {
                format,
                reason: format!(
                    "no flat pattern: generation needs a SolidCraft design, and .{ext} has no \
                     converted .sc artifact — run Convert to SolidCraft first, or attach the DXF"
                ),
            })
        }
        "pdf" => {
            // A recorded PDF drawing of this exact version, if there is one.
            // Release PDFs belong to their release, and the package does not take them yet.
            // No generator exists yet, so anything else is reported missing.
            let outputs = pdm_db::list_item_outputs(&state.pool, org, entry.item_id).await?;
            let mut tampered = false;
            for o in outputs.iter().filter(|o| {
                o.kind == pdm_core::ItemOutput::KIND_PDF
                    && o.source_version_id == version.id
                    && o.revision_id.is_none()
            }) {
                match read_package_blob(state, bytes, &o.sha256).await {
                    Ok(_) => {
                        return Ok(PackageOutcome::File {
                            format,
                            sha256: o.sha256.clone(),
                            size_bytes: o.size_bytes,
                            name: format!("{part}.pdf"),
                            output_id: Some(o.id),
                            origin: Some(o.origin.clone()),
                            note: None,
                            rebuilt: None,
                        })
                    }
                    Err(BlobRead::Tampered) => tampered = true,
                    Err(BlobRead::Unreadable(_)) => {}
                }
            }
            if tampered {
                return Ok(PackageOutcome::Missing {
                    format,
                    reason: "the recorded PDF drawing changed outside the PDM (it no longer \
                             matches its recorded SHA-256)"
                        .into(),
                });
            }
            Ok(PackageOutcome::Missing {
                format,
                reason: "no PDF drawing output for this version — no PDF generator is \
                         configured yet"
                    .into(),
            })
        }
        // The formats are validated before resolution, so this arm is not
        // reached; a defensive missing keeps a future format from panicking.
        _ => Ok(PackageOutcome::Missing {
            format,
            reason: "unknown format".to_string(),
        }),
    }
}

/// POST /packages — build one production package: a ZIP of the chosen formats
/// for a list of items (or an assembly and its children), with a manifest
/// naming every file's part number, revision, version and SHA-256.
///
/// The version policy picks what each item is packaged at: `latest` (the
/// default) the head version, `released` the version the item's latest
/// production release pins — and a released-only package refuses the whole
/// request when any item has no released version. `include_children` follows
/// the packaged versions' references and packages the parts they use too.
///
/// A format with nothing to package is generated by the worker when this
/// server may run it (the caller holds the editor role and the CAD CLI is on):
/// the package then answers with what exists and the manifest lists the
/// queued generations, to be in a re-built package once they finish. When it
/// cannot be generated, the manifest reports it missing with the reason. A
/// file whose blob changed outside the PDM is never packaged as verified: it
/// is reported missing until it is regenerated.
pub async fn create_package(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<PackageReq>,
) -> Result<Response, AppError> {
    let org = require_org(&authed);
    // 1. The request: items, formats and the version policy.
    let formats = package_formats(&body.formats)?;
    let released_only = package_released_only(body.version.as_deref())?;
    let mut seeds: Vec<Uuid> = Vec::new();
    for id in &body.items {
        if !seeds.contains(id) {
            seeds.push(*id);
        }
    }
    if seeds.is_empty() {
        return Err(AppError(PdmError::BadRequest("no items given".into())));
    }
    if seeds.len() > PACKAGE_MAX_ITEMS {
        return Err(AppError(PdmError::BadRequest(format!(
            "at most {PACKAGE_MAX_ITEMS} items per package"
        ))));
    }
    // 2. The item set: the selection, then the assembly children.
    let entries =
        package_resolve_items(&state, org, &seeds, released_only, body.include_children).await?;
    // 3. A released-only package refuses items without a released version.
    if released_only {
        let unreleased: Vec<&PackageEntry> =
            entries.iter().filter(|e| e.version.is_none()).collect();
        if !unreleased.is_empty() {
            let names: Vec<String> = unreleased
                .iter()
                .map(|e| match (&e.part_number, &e.unresolved) {
                    (Some(pn), Some(reason)) => format!("{pn} ({reason})"),
                    (Some(pn), None) => pn.clone(),
                    (None, _) => "an item".to_string(),
                })
                .collect();
            return Err(AppError(PdmError::conflict_because(
                "unreleased_items",
                format!(
                    "released-only package: {} item(s) have no released version: {}",
                    unreleased.len(),
                    names.join(", ")
                ),
            )));
        }
    }
    // 4. Resolve every format of every item. Generating is an editor action:
    // a viewer packages what exists and sees the rest reported missing.
    let can_generate = authed
        .user
        .as_ref()
        .is_some_and(|u| role_level(&u.role) >= role_level("editor"));
    let cli_block = package_cli_block(&state).await;
    // Flat-pattern DXFs are rescaled into the requester's export unit
    // (Settings › Units): their own override where they set one, the
    // organization default otherwise.
    let export_unit = effective_export_unit(&state, &authed).await?;
    let mut bytes: std::collections::HashMap<String, Vec<u8>> = std::collections::HashMap::new();
    let mut all_outcomes: Vec<Vec<PackageOutcome>> = Vec::with_capacity(entries.len());
    for entry in &entries {
        let mut row = Vec::with_capacity(formats.len());
        for format in formats.iter().copied() {
            row.push(
                package_resolve_format(
                    &state,
                    org,
                    entry,
                    format,
                    can_generate,
                    cli_block.as_deref(),
                    export_unit,
                    &mut bytes,
                )
                .await?,
            );
        }
        all_outcomes.push(row);
    }
    // 5. The ZIP: one folder per item, one file per resolved format, the
    // manifest last. A format whose blob is another format's (a STEP file
    // packaged as STEP) folds onto the file already written.
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let mut used_folders: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut manifest_items: Vec<serde_json::Value> = Vec::new();
    let (mut total_files, mut total_bytes, mut total_queued, mut total_missing) =
        (0usize, 0i64, 0usize, 0usize);
    for (entry, outcomes) in entries.iter().zip(&all_outcomes) {
        let base = entry
            .part_number
            .as_deref()
            .map(|pn| package_safe_name(pn, "item"))
            .unwrap_or_else(|| "item".to_string());
        let mut folder = base.clone();
        if !used_folders.insert(folder.clone()) {
            folder = format!("{base}-{}", entry.item_id);
        }
        let seq = entry.version.as_ref().map(|v| v.seq).unwrap_or(0);
        // The blob sha of each path already written, and the paths taken: one
        // file per blob, and no path ever written twice.
        let mut written: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        let mut taken: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut files_json: Vec<serde_json::Value> = Vec::new();
        let mut queued_json: Vec<serde_json::Value> = Vec::new();
        let mut missing_json: Vec<serde_json::Value> = Vec::new();
        for outcome in outcomes {
            match outcome {
                PackageOutcome::File {
                    format,
                    sha256,
                    size_bytes,
                    name,
                    output_id,
                    origin,
                    note,
                    rebuilt,
                } => {
                    let (path, is_new) = match written.get(sha256) {
                        // The same bytes under another format: the file
                        // already written, listed once more in the manifest.
                        Some(path) => (path.clone(), false),
                        None => {
                            // A name another file already holds gets a suffix
                            // before its extension, so no file is overwritten.
                            let safe = package_safe_name(name, "file");
                            let mut path = format!("{folder}/v{seq}/{safe}");
                            let mut n = 2;
                            while taken.contains(&path) {
                                let (stem, ext): (String, String) = match safe.rsplit_once('.') {
                                    Some((s, e)) => (s.to_string(), format!(".{e}")),
                                    None => (safe.clone(), String::new()),
                                };
                                path = format!("{folder}/v{seq}/{stem}-{n}{ext}");
                                n += 1;
                            }
                            taken.insert(path.clone());
                            written.insert(sha256.clone(), path.clone());
                            (path, true)
                        }
                    };
                    // The bytes go in the first time the path is reached; the
                    // blob itself was read and verified during resolution.
                    if is_new
                        && let Some(data) = bytes.get(sha256)
                    {
                        let opts = zip::write::FileOptions::<()>::default();
                        zip.start_file(&path, opts)
                            .map_err(|err| AppError(PdmError::Internal(format!("zip: {err}"))))?;
                        std::io::Write::write_all(&mut zip, data)
                            .map_err(|err| AppError(PdmError::Internal(format!("zip: {err}"))))?;
                    }
                    let mut file_json = serde_json::json!({
                        "format": format,
                        "file": path,
                        "sha256": sha256,
                        "size_bytes": size_bytes,
                    });
                    if let Some(id) = output_id {
                        file_json["output_id"] = serde_json::json!(id);
                    }
                    if let Some(origin) = origin {
                        file_json["origin"] = serde_json::json!(origin);
                    }
                    if let Some(note) = note {
                        file_json["note"] = serde_json::json!(note);
                    }
                    if let Some((all, bodies)) = rebuilt {
                        file_json["rebuilt_differently"] = serde_json::json!(all);
                        file_json["rebuilt_bodies"] = serde_json::json!(bodies);
                    }
                    files_json.push(file_json);
                    // One entry per resolved format; a format folded onto
                    // another's file still counts (the manifest lists it).
                    total_files += 1;
                    total_bytes += size_bytes;
                }
                PackageOutcome::Queued { format, job_id, note } => {
                    queued_json.push(serde_json::json!({
                        "format": format,
                        "job_id": job_id,
                        "note": note,
                    }));
                    total_queued += 1;
                }
                PackageOutcome::Missing { format, reason } => {
                    missing_json.push(serde_json::json!({
                        "format": format,
                        "reason": reason,
                    }));
                    total_missing += 1;
                }
            }
        }
        let via_json = entry.via.as_ref().map(|via| {
            let parent_pn = entries
                .iter()
                .find(|e| e.item_id == via.item_id)
                .and_then(|e| e.part_number.clone());
            serde_json::json!({
                "item_id": via.item_id,
                "part_number": parent_pn,
                "version_seq": via.version_seq,
            })
        });
        manifest_items.push(serde_json::json!({
            "item_id": entry.item_id,
            "part_number": entry.part_number,
            "description": entry.description,
            "revision": entry.revision,
            "version_seq": entry.version.as_ref().map(|v| v.seq),
            "version_id": entry.version.as_ref().map(|v| v.id),
            "via": via_json,
            "files": files_json,
            "queued": queued_json,
            "missing": missing_json,
        }));
    }
    let manifest = serde_json::to_vec_pretty(&serde_json::json!({
        "generated_at": chrono::Utc::now(),
        "version_policy": if released_only { "released" } else { "latest" },
        "formats": formats,
        "include_children": body.include_children,
        "totals": {
            "items": entries.len(),
            "files": total_files,
            "bytes": total_bytes,
            "queued": total_queued,
            "missing": total_missing,
        },
        "items": manifest_items,
    }))
    .map_err(|err| AppError(PdmError::Internal(format!("manifest: {err}"))))?;
    let opts = zip::write::FileOptions::<()>::default();
    zip.start_file("manifest.json", opts)
        .map_err(|err| AppError(PdmError::Internal(format!("zip: {err}"))))?;
    std::io::Write::write_all(&mut zip, &manifest)
        .map_err(|err| AppError(PdmError::Internal(format!("zip: {err}"))))?;
    let zip_bytes = zip
        .finish()
        .map_err(|err| AppError(PdmError::Internal(format!("zip: {err}"))))?
        .into_inner();
    // 6. The audit trail: a production handoff is traceable.
    if let Some(user) = &authed.user {
        pdm_db::record_audit(
            &state.pool,
            org,
            Some(user.id),
            "",
            "package.created",
            "package",
            None,
            Some(serde_json::json!({
                "items": entries.len(),
                "formats": formats,
                "version": if released_only { "released" } else { "latest" },
                "include_children": body.include_children,
                "files": total_files,
                "bytes": total_bytes,
                "queued": total_queued,
                "missing": total_missing,
            })),
        )
        .await?;
    }
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S");
    let summary = format!(
        "items={};files={};queued={};missing={};bytes={}",
        entries.len(), total_files, total_queued, total_missing, total_bytes
    );
    axum::http::Response::builder()
        .status(200)
        .header("content-type", "application/zip")
        .header("content-length", zip_bytes.len().to_string())
        .header(
            "content-disposition",
            format!("attachment; filename=\"package-{stamp}.zip\""),
        )
        .header("x-package-summary", summary)
        .body(axum::body::Body::from(zip_bytes))
        .map_err(|e| AppError(PdmError::Internal(format!("response build: {e}"))))
}

/// GET /sheet-metal/flat-patterns?items=id1,id2,… — export the flat patterns
/// of several items as a single ZIP (one DXF per part plus a manifest
/// listing what was included and what was missing).
pub async fn export_flat_patterns(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Query(q): Query<FlatPatternExportQuery>,
) -> Result<Response, AppError> {
    let org = require_org(&authed);
    let ids: Vec<Uuid> = q
        .items
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.parse())
        .collect::<Result<Vec<Uuid>, _>>()
        .map_err(|_| {
            AppError(PdmError::BadRequest(
                "items must be comma-separated UUIDs".into(),
            ))
        })?;
    if ids.is_empty() {
        return Err(AppError(PdmError::BadRequest("no items given".into())));
    }
    if ids.len() > 200 {
        return Err(AppError(PdmError::BadRequest(
            "at most 200 items per export".into(),
        )));
    }
    let entries = pdm_db::list_flat_patterns(&state.pool, org, &ids).await?;
    let by_item: std::collections::HashMap<Uuid, _> =
        entries.iter().map(|e| (e.item_id, e)).collect();
    // Every DXF in the ZIP is rescaled into this unit (Settings › Units); the
    // manifest records what each file actually holds.
    let export_unit = effective_export_unit(&state, &authed).await?;

    let mut included = Vec::new();
    let mut missing = Vec::new();
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let mut used_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    for id in &ids {
        match by_item.get(id) {
            None => missing.push(serde_json::json!({
                "item_id": id,
                "reason": "item not found in this organization",
            })),
            Some(e) => match e.flat_pattern_sha.clone() {
                None => missing.push(serde_json::json!({
                    "item_id": id,
                    "part_number": e.part_number,
                    "reason": "no flat pattern attached",
                })),
                Some(sha) => {
                    // POST /sheet-metal takes the sha from the client: only this
                    // organization's blobs.
                    if pdm_db::get_blob_by_sha(&state.pool, org, &sha)
                        .await?
                        .is_none()
                    {
                        missing.push(serde_json::json!({
                            "item_id": id,
                            "part_number": e.part_number,
                            "reason": "flat pattern blob not found in this organization",
                        }));
                        continue;
                    }
                    let data = match state.store.get_by_sha(&sha).await {
                        Ok(data) => data,
                        Err(err) => {
                            missing.push(serde_json::json!({
                                "item_id": id,
                                "part_number": e.part_number,
                                "reason": format!("flat pattern blob not found ({err})"),
                            }));
                            continue;
                        }
                    };
                    // Rescale into the export unit; the manifest then records
                    // the rescaled file and names the stored one it came from.
                    let (data, sha_out, size_out, rescaled_note) =
                        match dxf_rescaled_for_export(&data, export_unit) {
                            Some(rescaled) => {
                                use sha2::{Digest, Sha256};
                                let mut h = Sha256::new();
                                h.update(&rescaled);
                                let sha_new = hex::encode(h.finalize());
                                let size_new = rescaled.len() as i64;
                                (
                                    rescaled,
                                    sha_new,
                                    Some(size_new),
                                    Some(serde_json::json!({
                                        "export_units": "in",
                                        "source_sha256": sha,
                                    })),
                                )
                            }
                            None => (data, sha.clone(), e.flat_pattern_size, None),
                        };
                    let safe_part: String = e
                        .part_number
                        .chars()
                        .map(|c| {
                            if matches!(c, '/' | '\\' | ':') {
                                '_'
                            } else {
                                c
                            }
                        })
                        .collect();
                    let mut name = format!("{safe_part}-flat.dxf");
                    while !used_names.insert(name.clone()) {
                        name = format!("{safe_part}-flat-{item}.dxf", item = e.item_id);
                    }
                    let opts = zip::write::FileOptions::<()>::default();
                    zip.start_file(&name, opts)
                        .map_err(|err| AppError(PdmError::Internal(format!("zip: {err}"))))?;
                    std::io::Write::write_all(&mut zip, &data)
                        .map_err(|err| AppError(PdmError::Internal(format!("zip: {err}"))))?;
                    let mut included_entry = serde_json::json!({
                        "item_id": e.item_id,
                        "part_number": e.part_number,
                        "revision": e.revision,
                        "file": name,
                        "sha256": sha_out,
                        "size_bytes": size_out,
                    });
                    if let (Some(extra), Some(obj)) =
                        (rescaled_note.as_ref(), included_entry.as_object_mut())
                    {
                        if let Some(fields) = extra.as_object() {
                            for (k, v) in fields {
                                obj.insert(k.clone(), v.clone());
                            }
                        }
                    }
                    included.push(included_entry);
                }
            },
        }
    }
    let manifest = serde_json::to_vec_pretty(&serde_json::json!({
        "generated_at": chrono::Utc::now(),
        "included": included,
        "missing": missing,
    }))
    .map_err(|err| AppError(PdmError::Internal(format!("manifest: {err}"))))?;
    let opts = zip::write::FileOptions::<()>::default();
    zip.start_file("manifest.json", opts)
        .map_err(|err| AppError(PdmError::Internal(format!("zip: {err}"))))?;
    std::io::Write::write_all(&mut zip, &manifest)
        .map_err(|err| AppError(PdmError::Internal(format!("zip: {err}"))))?;
    let bytes = zip
        .finish()
        .map_err(|err| AppError(PdmError::Internal(format!("zip: {err}"))))?
        .into_inner();
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S");
    axum::http::Response::builder()
        .status(200)
        .header("content-type", "application/zip")
        .header("content-length", bytes.len().to_string())
        .header(
            "content-disposition",
            format!("attachment; filename=\"flat-patterns-{stamp}.zip\""),
        )
        .body(axum::body::Body::from(bytes))
        .map_err(|e| AppError(PdmError::Internal(format!("response build: {e}"))))
}

// ── Sheet-metal standards library (MFG reference data) ──────────────────

#[derive(Deserialize)]
pub struct CreateSheetMaterialStandardReq {
    pub material_group: String,
    pub material: String,
    pub thickness_mm: f64,
    pub thickness_gauge: Option<String>,
    pub density_g_cm3: Option<f64>,
    pub min_bend_radius_mm: Option<f64>,
    pub k_factor: Option<f64>,
    pub bend_deduction_mm: Option<f64>,
    pub bend_allowance_mm: Option<f64>,
    pub notes: Option<String>,
}

/// GET /sheet-materials — the org's sheet-metal standards library (seeded
/// from the global catalog on first access). Rows are grouped by material so
/// each material carries its density once and lists its thickness rows.
///
/// `?unit=metric` (default) returns the full catalog; `?unit=saes` (or
/// `imperial`) returns only the rows that carry a US gauge label, i.e. the
/// SAE/imperial sheet set. Every thickness row reports `thickness_mm` and
/// `thickness_in` so the client can render the active unit system.
#[derive(Deserialize)]
pub struct SheetMaterialsQuery {
    pub unit: Option<String>,
}

pub async fn list_sheet_materials(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Query(q): Query<SheetMaterialsQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let unit = q.unit.as_deref().map(str::trim);
    let is_saes = matches!(
        unit.map(str::to_ascii_lowercase).as_deref(),
        Some("saes") | Some("imperial") | Some("in")
    );
    pdm_db::ensure_sheet_material_standards(&state.pool, org).await?;
    let rows = pdm_db::list_sheet_material_standards(&state.pool, org, unit).await?;
    // Group by (material_group, material): keep first-seen order.
    let thickness_json = |row: &pdm_core::SheetMaterialStandard| {
        serde_json::json!({
            "id": row.id,
            "thickness_mm": row.thickness_mm,
            "thickness_in": row.thickness_mm / 25.4,
            "thickness_gauge": row.thickness_gauge,
            "min_bend_radius_mm": row.min_bend_radius_mm,
            "k_factor": row.k_factor,
            "bend_deduction_mm": row.bend_deduction_mm,
            "bend_allowance_mm": row.bend_allowance_mm,
            "notes": row.notes,
        })
    };
    let mut materials: Vec<serde_json::Value> = Vec::new();
    for row in &rows {
        let entry = materials
            .iter_mut()
            .find(|m| m["material"] == row.material && m["group"] == row.material_group);
        match entry {
            Some(m) => {
                if let Some(arr) = m["thicknesses"].as_array_mut() {
                    arr.push(thickness_json(row));
                }
            }
            None => materials.push(serde_json::json!({
                "group": row.material_group,
                "material": row.material,
                "density_g_cm3": row.density_g_cm3,
                "thicknesses": [ thickness_json(row) ],
            })),
        }
    }
    Ok(serde_json::json!({
        "unit": if is_saes { "saes" } else { "metric" },
        "materials": materials,
    })
    .into())
}

/// POST /sheet-materials — add one standard (material x thickness) to the org.
pub async fn create_sheet_material_standard(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<CreateSheetMaterialStandardReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_role(&authed, "editor")?;
    let org = require_org(&authed);
    let row = pdm_db::create_sheet_material_standard(
        &state.pool,
        org,
        &body.material_group,
        &body.material,
        body.thickness_mm,
        body.thickness_gauge.as_deref(),
        body.density_g_cm3,
        body.min_bend_radius_mm,
        body.k_factor,
        body.bend_deduction_mm,
        body.bend_allowance_mm,
        body.notes.as_deref(),
    )
    .await?;
    Ok(serde_json::json!({ "standard": row }).into())
}

// ── G-code parsing (MFG/CAM read-only preview) ───────────────────────────

#[derive(Deserialize)]
pub struct ParseGcodeReq {
    pub gcode: String,
}

/// POST /gcode/parse — read-only parse of G-code into a summary + 2.5D toolpath for visualization.
pub async fn parse_gcode_endpoint(
    Extension(authed): Extension<Authed>,
    Json(body): Json<ParseGcodeReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _org = require_org(&authed);
    let summary = pdm_core::gcode::parse_gcode(&body.gcode);
    Ok(serde_json::json!({ "summary": summary }).into())
}

// ── Laser nesting (Sparrow) ─────────────────────────────────────────────

#[derive(Deserialize)]
pub struct NestPartReq {
    pub item_id: Uuid,
    /// Exact CAD version to nest; omitted → the item's newest flat pattern.
    pub file_version_id: Option<Uuid>,
    #[serde(default = "default_qty")]
    pub quantity: i32,
    /// Cut layer. "auto" (default) follows flat-pattern conventions:
    /// CUT/OUTLINE/contour layers are cut, BEND_*/mark/etch layers are
    /// marking. A specific layer name restricts cutting to that layer.
    pub layer_cut: Option<String>,
    pub layers_mark: Option<Vec<String>>,
    /// A plan of what each layer of the part's flat pattern does on this nest:
    /// "cut" (through), "blind" (needs `depth_mm`, a router cut that leaves
    /// material under it), "mark" (follows the part, not nested) or "ignore".
    /// Layer names are the file's own, case-sensitive. Layers the plan does
    /// not name fall back to the name-based detection; when the plan is
    /// absent, `layer_cut` / `layers_mark` apply instead.
    #[serde(default)]
    pub layer_roles: Option<Vec<pdm_core::NestLayerRole>>,
    /// Source unit override: "mm" | "in" | "unknown" (defer to the file).
    pub unit: Option<String>,
    /// Use a mirror of the original geometry for this line (default false).
    #[serde(default)]
    pub mirror: bool,
    /// Allow the solver to flip copies of this line (default false). A flipped copy is cut with
    /// the sheet's bottom face up, which is wrong for sheet with one good face, so flipping is
    /// something a line asks for.
    #[serde(default)]
    pub allow_mirror: bool,
    /// This part's grain preference: "along_length" | "along_width" | "any"
    /// (default "any"). Drives rotation restriction with the sheet grain.
    #[serde(default)]
    pub grain: Option<String>,
    /// Rotation increment in degrees (90 default => 0/90/180/270; 45 => 8;
    /// 180 => 0/180).
    #[serde(default = "default_step_angle")]
    pub step_angle: f64,
    /// Nesting priority (lower number placed first). Default 1.
    #[serde(default = "default_priority")]
    pub priority: i32,
    /// Part label drawn when the nest has "add part labels" on.
    #[serde(default)]
    pub label: Option<String>,
    /// Nest by the part's bounding box instead of its outline.
    #[serde(default)]
    pub use_bounding_box: bool,
    /// Request common-edge alignment (preference).
    #[serde(default)]
    pub common_edge: bool,
    /// Minimum placed quantity (preference; quantity is the primary demand).
    #[serde(default)]
    pub min_qty: i32,
    /// Filler copies on top of `quantity`, placed only where the sheets have space left.
    #[serde(default)]
    pub filler_qty: i32,
    /// A filler part: its copies only take the cut-outs and gaps the other parts leave, and
    /// `quantity` is the most copies placed. It never adds a sheet.
    #[serde(default)]
    pub filler: bool,
}

/// Filler parts only use leftover space, so a nest needs at least one ordinary part.
fn require_ordinary_part(parts: &[NestPartReq]) -> Result<(), AppError> {
    if parts.is_empty() {
        return Err(AppError(PdmError::BadRequest("no parts".into())));
    }
    if parts.iter().all(|p| p.filler) {
        return Err(AppError(PdmError::Validation(
            "a nest needs at least one part that is not a filler part".into(),
        )));
    }
    Ok(())
}

fn default_step_angle() -> f64 {
    90.0
}
fn default_priority() -> i32 {
    1
}

fn default_qty() -> i32 {
    1
}

fn default_true() -> bool {
    true
}

/// One sheet-size definition for a multi-size nest (dimensions in `units`).
#[derive(Deserialize)]
pub struct SheetDefReq {
    pub width_mm: f64,
    pub length_mm: f64,
    /// Number of physical sheets of this size; `None` = as many as needed.
    #[serde(default)]
    pub quantity: Option<i32>,
}

#[derive(Deserialize)]
pub struct CreateLaserNestReq {
    pub name: String,
    pub project_id: Option<Uuid>,
    pub machine_id: Option<Uuid>,
    pub material: Option<String>,
    pub thickness_mm: Option<f64>,
    /// The unit the user entered `stock_width_mm`, `stock_height_mm`,
    /// `edge_margin_mm` and `part_gap_mm` in: "mm" (default) or "in". All
    /// dimensions are stored internally in millimetres; "in" inputs are
    /// converted (×25.4) at create time. The org's nest defaults use the
    /// org's own units, not this field.
    #[serde(default)]
    pub units: Option<String>,
    /// Sheet width, in `units`. When omitted, the first sheet's width applies
    /// if `sheets` is sent, then the org's nest default `width`.
    #[serde(default)]
    pub stock_width_mm: Option<f64>,
    /// Sheet height, in `units`. When omitted, the first sheet's length
    /// applies if `sheets` is sent, then the org's nest default `length`.
    #[serde(default)]
    pub stock_height_mm: Option<f64>,
    /// Sheet-size definitions to work through in order. When present and
    /// non-empty, these (converted to mm) replace the single stock size;
    /// `stock_width_mm`/`stock_height_mm` then record the primary sheet.
    #[serde(default)]
    pub sheets: Vec<SheetDefReq>,
    /// Edge margin, in `units`. When omitted, the org's nest default
    /// `margin` applies, then 10 mm.
    pub edge_margin_mm: Option<f64>,
    /// Uniform part spacing (legacy): used for both axes when the separate
    /// `spacing_*_mm` values are absent. When omitted too, the org's
    /// `spacingX` and `spacingY` apply, then 5 mm.
    pub part_gap_mm: Option<f64>,
    /// Horizontal (x-axis) spacing between parts, in `units`. When omitted,
    /// `part_gap_mm` applies, then the org's `spacingX`, then 5 mm.
    pub spacing_x_mm: Option<f64>,
    /// Vertical (y-axis) spacing between parts, in `units`. When omitted,
    /// `part_gap_mm` applies, then the org's `spacingY`, then 5 mm.
    pub spacing_y_mm: Option<f64>,
    /// Sheet grain direction: "along_length" | "along_width" | "any". When
    /// omitted, the org's nest default `grainDirection` applies, then
    /// "along_length". Drives per-part rotation restriction.
    #[serde(default)]
    pub grain_direction: Option<String>,
    /// Which corner the fill starts from. When omitted, the org's nest
    /// default `nestingCorner` applies, then "lower_left".
    #[serde(default)]
    pub nesting_corner: Option<String>,
    /// Nesting origin offset from the stock lower-left corner, in `units`
    /// (default 0).
    #[serde(default)]
    pub origin_x_mm: Option<f64>,
    #[serde(default)]
    pub origin_y_mm: Option<f64>,
    /// Reference gap between sheets, in `units` (for the manifest/package).
    #[serde(default)]
    pub sheet_sheet_distance_mm: Option<f64>,
    /// Request a guillotine-cuttable layout (preference). When omitted, the
    /// org's nest default `guillotine` applies, then false.
    #[serde(default)]
    pub guillotine: Option<bool>,
    /// Draw part labels on the sheet DXF + preview. When omitted, the org's
    /// nest default `addPartLabels` applies, then false.
    #[serde(default)]
    pub add_part_labels: Option<bool>,
    /// Fill direction preference ("auto" default).
    #[serde(default)]
    pub fill_direction: Option<String>,
    /// Use automatic sheet origins (default true).
    #[serde(default = "default_true")]
    pub auto_sheet_origins: bool,
    /// Fill all requested sheets even if not needed (preference).
    #[serde(default)]
    pub fill_all_sheets: bool,
    /// Optimize part pairs (preference).
    #[serde(default)]
    pub optimized_pairs: bool,
    /// Seat remaining copies in the cut-outs of already-placed parts, which
    /// saves material (fewer sheets).
    #[serde(default)]
    pub nest_in_cutouts: bool,
    /// Source unit for part DXFs that declare no `$INSUNITS` and have no
    /// per-part override: "mm", "in", or "auto" (default — honour the file's
    /// `$INSUNITS`, falling back to mm when the file is unitless). When
    /// omitted, the org's nest default `partUnit` applies, then "mm".
    #[serde(default)]
    pub default_part_unit: Option<String>,
    pub allowed_rotations: Option<Vec<f64>>,
    pub seed: Option<i64>,
    #[serde(default)]
    pub parts: Vec<NestPartReq>,
    /// When set, parts that don't all share the same material/thickness are
    /// allowed in one run: the user was asked and confirmed to nest them
    /// together anyway.
    #[serde(default)]
    pub mixed_ok: bool,
}

#[derive(Deserialize)]
pub struct ListLaserNestsQuery {
    pub project_id: Option<Uuid>,
    pub limit: Option<i32>,
}

/// Resolved, version-pinned source for one nest part.
struct PartSource {
    item_id: Uuid,
    file_version_id: Uuid,
    artifact_id: Option<Uuid>,
    dxf_sha: String,
    dxf_size: i64,
    part_number: String,
    revision_label: String,
    layer_cut: String,
    layers_mark: Vec<String>,
    /// The part line's layer-role plan; empty when the line relies on the
    /// name-based detection or the legacy `layer_cut` / `layers_mark`.
    layer_roles: Vec<pdm_core::NestLayerRole>,
    unit: String,
    mirror: bool,
    allow_mirror: bool,
    part_grain: String,
    step_angle: f64,
    priority: i32,
    label: String,
    use_bounding_box: bool,
    common_edge: bool,
    min_qty: i32,
    filler_qty: i32,
    material: Option<String>,
    thickness_mm: Option<f64>,
}

fn is_dxf_filename(name: &str) -> bool {
    name.rsplit('.')
        .next()
        .map(|e| e.eq_ignore_ascii_case("dxf"))
        .unwrap_or(false)
}

/// Millimetres-per-unit factor for the nest's dimensional inputs (stock,
/// margin, gap). "in"/"inch" -> 25.4, otherwise 1.0.
fn stock_unit_factor(units: &Option<String>) -> f64 {
    match units
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("in") | Some("inch") | Some("inches") | Some("imperial") => 25.4,
        _ => 1.0,
    }
}

/// Where one nest margin or spacing value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValueSource {
    /// The create request sent the value.
    Request,
    /// The org's nest defaults supplied the value.
    OrgNestDefaults,
    /// Neither the request nor the org set it, so the server fallback applies.
    ServerDefault,
}

impl ValueSource {
    /// The name shown in the create answer.
    fn label(self) -> &'static str {
        match self {
            ValueSource::Request => "request",
            ValueSource::OrgNestDefaults => "org nest defaults",
            ValueSource::ServerDefault => "server default",
        }
    }
}

/// The margin and spacing a new nest stores, in mm, with the source of each.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ResolvedSpacing {
    margin_mm: f64,
    gap_x_mm: f64,
    gap_y_mm: f64,
    part_gap_mm: f64,
    margin_from: ValueSource,
    spacing_x_from: ValueSource,
    spacing_y_from: ValueSource,
}

/// Picks the edge margin and the part spacing for a new nest. The request
/// wins over the org's nest defaults, and the org's defaults win over the
/// server fallbacks (10 mm margin, 5 mm spacing).
///
/// Order for spacing in X: the request's `spacing_x`, the request's legacy
/// `part_gap`, the org's `spacingX`, then 5 mm. Spacing in Y uses the same
/// order with `spacing_y` and `spacingY`. Request values are in
/// `req_unit_factor` millimetres per unit. Org values are in the org's
/// `units`, read with `stock_unit_factor`.
///
/// A value the org supplies must be finite and 0 or more. Only the values
/// the choice uses are checked. An error names the org setting to fix.
///
/// The stored `part_gap` is the request's `part_gap` when it is given. It is
/// 0 when both chosen spacings are 0, so the worker does not fall back to
/// 5 mm. Otherwise it is 5 mm.
fn resolve_nest_spacing(
    req_margin: Option<f64>,
    req_spacing_x: Option<f64>,
    req_spacing_y: Option<f64>,
    req_part_gap: Option<f64>,
    req_unit_factor: f64,
    org: Option<&pdm_core::NestDefaults>,
) -> Result<ResolvedSpacing, String> {
    let org_factor = stock_unit_factor(&org.and_then(|d| d.units.clone()));
    let org_value = |get: fn(&pdm_core::NestDefaults) -> Option<f64>,
                     name: &str|
     -> Result<Option<f64>, String> {
        match org.and_then(get) {
            Some(v) if v.is_finite() && v >= 0.0 => Ok(Some(v * org_factor)),
            Some(v) => Err(format!(
                "the org's nest defaults have {name} {v}: fix it in Settings"
            )),
            None => Ok(None),
        }
    };

    let (margin_mm, margin_from) = match req_margin {
        Some(m) => (m * req_unit_factor, ValueSource::Request),
        None => match org_value(|d| d.margin, "margin")? {
            Some(m) => (m, ValueSource::OrgNestDefaults),
            None => (10.0, ValueSource::ServerDefault),
        },
    };

    let req_gap = req_part_gap.map(|g| g * req_unit_factor);
    let (gap_x_mm, spacing_x_from) = match (req_spacing_x, req_gap) {
        (Some(s), _) => (s * req_unit_factor, ValueSource::Request),
        (None, Some(g)) => (g, ValueSource::Request),
        (None, None) => match org_value(|d| d.spacing_x, "spacing X")? {
            Some(s) => (s, ValueSource::OrgNestDefaults),
            None => (5.0, ValueSource::ServerDefault),
        },
    };
    let (gap_y_mm, spacing_y_from) = match (req_spacing_y, req_gap) {
        (Some(s), _) => (s * req_unit_factor, ValueSource::Request),
        (None, Some(g)) => (g, ValueSource::Request),
        (None, None) => match org_value(|d| d.spacing_y, "spacing Y")? {
            Some(s) => (s, ValueSource::OrgNestDefaults),
            None => (5.0, ValueSource::ServerDefault),
        },
    };

    let part_gap_mm = match req_gap {
        Some(g) => g,
        None if gap_x_mm == 0.0 && gap_y_mm == 0.0 => 0.0,
        None => 5.0,
    };

    Ok(ResolvedSpacing {
        margin_mm,
        gap_x_mm,
        gap_y_mm,
        part_gap_mm,
        margin_from,
        spacing_x_from,
        spacing_y_from,
    })
}

/// The choices a laser-nest create request makes. A `None` leaves the choice
/// to the org's nest defaults, then to the server default.
#[derive(Debug, Default)]
struct NestChoiceReq {
    /// Millimetres per unit of the request's own lengths.
    unit_factor: f64,
    /// Sheet width and height, in the request's units.
    stock_width: Option<f64>,
    stock_height: Option<f64>,
    /// The first `sheets` entry's width and length, in the request's units.
    first_sheet: Option<(f64, f64)>,
    margin: Option<f64>,
    spacing_x: Option<f64>,
    spacing_y: Option<f64>,
    part_gap: Option<f64>,
    grain: Option<String>,
    corner: Option<String>,
    guillotine: Option<bool>,
    add_part_labels: Option<bool>,
    part_unit: Option<String>,
}

/// Every value a new laser nest stores. Lengths are in mm. Each `*_from`
/// field says where its value came from.
#[derive(Debug)]
struct ResolvedNest {
    stock_width_mm: f64,
    stock_height_mm: f64,
    spacing: ResolvedSpacing,
    grain: String,
    corner: String,
    guillotine: bool,
    add_part_labels: bool,
    part_unit: String,
    sheet_width_from: ValueSource,
    sheet_height_from: ValueSource,
    grain_from: ValueSource,
    corner_from: ValueSource,
    guillotine_from: ValueSource,
    labels_from: ValueSource,
    part_unit_from: ValueSource,
}

impl ResolvedNest {
    /// The `sources` object of the create answer. Its keys are fixed.
    fn sources_json(&self) -> serde_json::Value {
        serde_json::json!({
            "margin": self.spacing.margin_from.label(),
            "spacing_x": self.spacing.spacing_x_from.label(),
            "spacing_y": self.spacing.spacing_y_from.label(),
            "sheet_width": self.sheet_width_from.label(),
            "sheet_height": self.sheet_height_from.label(),
            "grain": self.grain_from.label(),
            "corner": self.corner_from.label(),
            "guillotine": self.guillotine_from.label(),
            "labels": self.labels_from.label(),
            "part_unit": self.part_unit_from.label(),
        })
    }
}

/// Drops a blank string, so a blank value counts as not set.
fn set_text(v: Option<&str>) -> Option<&str> {
    v.filter(|s| !s.trim().is_empty())
}

/// The request's value when it is set, else the org's value, else nothing.
fn chosen<T>(req: Option<T>, org: Option<T>) -> (Option<T>, ValueSource) {
    match (req, org) {
        (Some(v), _) => (Some(v), ValueSource::Request),
        (None, Some(v)) => (Some(v), ValueSource::OrgNestDefaults),
        (None, None) => (None, ValueSource::ServerDefault),
    }
}

/// Picks one sheet dimension in mm. The request wins. Then the first sheet
/// applies, when `sheets` is sent. Then the org's size applies, and it must
/// be above 0. A size with no source is an error.
///
/// `names` is (the request field, the org setting, the label in messages).
fn sheet_dimension(
    req_value: Option<f64>,
    first_sheet: Option<f64>,
    org_value: Option<f64>,
    unit_factor: f64,
    org_factor: f64,
    names: (&str, &str, &str),
) -> Result<(f64, ValueSource), String> {
    let (field, setting, label) = names;
    if let Some(v) = req_value.or(first_sheet) {
        return Ok((v * unit_factor, ValueSource::Request));
    }
    match org_value {
        Some(v) if v.is_finite() && v > 0.0 => Ok((v * org_factor, ValueSource::OrgNestDefaults)),
        Some(v) => Err(format!(
            "the org's nest defaults have {setting} {v}: fix it in Settings"
        )),
        None => Err(format!(
            "no {label}: send {field}, or set the {setting} in the org's nest defaults in Settings"
        )),
    }
}

/// Picks every value a new laser nest stores. For each value the request
/// wins, then the org's nest defaults, then the server default.
///
/// The org's lengths (sheet size, margin and spacing) are read in the org's
/// own `units`. The request's lengths are read with `unit_factor`. A sheet
/// size the request leaves out comes from the first sheet when `sheets` is
/// sent, and that size counts as "request".
///
/// Blank text counts as not set. Presence decides the source, so an unknown
/// grain, corner or part unit from the request still counts as "request",
/// and it takes the fixed value as before.
fn resolve_nest_choices(
    req: &NestChoiceReq,
    org: Option<&pdm_core::NestDefaults>,
) -> Result<ResolvedNest, String> {
    let spacing = resolve_nest_spacing(
        req.margin,
        req.spacing_x,
        req.spacing_y,
        req.part_gap,
        req.unit_factor,
        org,
    )?;
    let org_factor = stock_unit_factor(&org.and_then(|d| d.units.clone()));
    let (stock_width_mm, sheet_width_from) = sheet_dimension(
        req.stock_width,
        req.first_sheet.map(|s| s.0),
        org.and_then(|d| d.width),
        req.unit_factor,
        org_factor,
        ("stock_width_mm", "width", "sheet width"),
    )?;
    let (stock_height_mm, sheet_height_from) = sheet_dimension(
        req.stock_height,
        req.first_sheet.map(|s| s.1),
        org.and_then(|d| d.length),
        req.unit_factor,
        org_factor,
        ("stock_height_mm", "length", "sheet height"),
    )?;
    let (grain_in, grain_from) = chosen(
        set_text(req.grain.as_deref()),
        set_text(org.and_then(|d| d.grain_direction.as_deref())),
    );
    let (corner_in, corner_from) = chosen(
        set_text(req.corner.as_deref()),
        set_text(org.and_then(|d| d.nesting_corner.as_deref())),
    );
    let (guillotine_in, guillotine_from) = chosen(req.guillotine, org.and_then(|d| d.guillotine));
    let (labels_in, labels_from) = chosen(req.add_part_labels, org.and_then(|d| d.add_part_labels));
    let (part_unit_in, part_unit_from) = chosen(
        set_text(req.part_unit.as_deref()),
        set_text(org.and_then(|d| d.part_unit.as_deref())),
    );
    Ok(ResolvedNest {
        stock_width_mm,
        stock_height_mm,
        spacing,
        grain: sheet_grain_value(&grain_in.map(str::to_string)),
        corner: corner_value(&corner_in.map(str::to_string)),
        guillotine: guillotine_in.unwrap_or(false),
        add_part_labels: labels_in.unwrap_or(false),
        part_unit: default_part_unit_of(&part_unit_in.map(str::to_string)),
        sheet_width_from,
        sheet_height_from,
        grain_from,
        corner_from,
        guillotine_from,
        labels_from,
        part_unit_from,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod nest_spacing_tests {
    use super::{ResolvedSpacing, ValueSource, resolve_nest_spacing};

    fn org(set: impl FnOnce(&mut pdm_core::NestDefaults)) -> pdm_core::NestDefaults {
        let mut d = pdm_core::NestDefaults::default();
        set(&mut d);
        d
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn request_values_win_over_org_values() {
        let d = org(|d| {
            d.margin = Some(8.0);
            d.spacing_x = Some(6.0);
            d.spacing_y = Some(7.0);
        });
        let r = resolve_nest_spacing(Some(3.0), Some(1.0), Some(2.0), None, 1.0, Some(&d)).unwrap();
        assert!(close(r.margin_mm, 3.0));
        assert!(close(r.gap_x_mm, 1.0));
        assert!(close(r.gap_y_mm, 2.0));
        assert!(close(r.part_gap_mm, 5.0));
        assert_eq!(r.margin_from, ValueSource::Request);
        assert_eq!(r.spacing_x_from, ValueSource::Request);
        assert_eq!(r.spacing_y_from, ValueSource::Request);
    }

    #[test]
    fn org_values_apply_in_millimetres() {
        let d = org(|d| {
            d.units = Some("mm".into());
            d.margin = Some(4.0);
            d.spacing_x = Some(1.5);
            d.spacing_y = Some(2.5);
        });
        let r = resolve_nest_spacing(None, None, None, None, 1.0, Some(&d)).unwrap();
        assert!(close(r.margin_mm, 4.0));
        assert!(close(r.gap_x_mm, 1.5));
        assert!(close(r.gap_y_mm, 2.5));
        assert!(close(r.part_gap_mm, 5.0));
        assert_eq!(r.margin_from, ValueSource::OrgNestDefaults);
        assert_eq!(r.spacing_x_from, ValueSource::OrgNestDefaults);
        assert_eq!(r.spacing_y_from, ValueSource::OrgNestDefaults);
    }

    #[test]
    fn org_values_apply_in_inches() {
        let d = org(|d| {
            d.units = Some("in".into());
            d.margin = Some(0.5);
            d.spacing_x = Some(0.1);
            d.spacing_y = Some(0.2);
        });
        let r = resolve_nest_spacing(None, None, None, None, 1.0, Some(&d)).unwrap();
        assert!(close(r.margin_mm, 12.7));
        assert!(close(r.gap_x_mm, 2.54));
        assert!(close(r.gap_y_mm, 5.08));
        assert!(close(r.part_gap_mm, 5.0));
    }

    #[test]
    fn request_values_use_request_units() {
        let r = resolve_nest_spacing(Some(0.4), Some(0.1), Some(0.2), None, 25.4, None).unwrap();
        assert!(close(r.margin_mm, 10.16));
        assert!(close(r.gap_x_mm, 2.54));
        assert!(close(r.gap_y_mm, 5.08));
        assert!(close(r.part_gap_mm, 5.0));
    }

    #[test]
    fn legacy_part_gap_wins_over_org_spacing() {
        let d = org(|d| {
            d.spacing_x = Some(6.0);
            d.spacing_y = Some(7.0);
        });
        let r = resolve_nest_spacing(None, None, None, Some(2.0), 1.0, Some(&d)).unwrap();
        assert!(close(r.gap_x_mm, 2.0));
        assert!(close(r.gap_y_mm, 2.0));
        assert!(close(r.part_gap_mm, 2.0));
        assert_eq!(r.spacing_x_from, ValueSource::Request);
        assert_eq!(r.spacing_y_from, ValueSource::Request);
        assert_eq!(r.margin_from, ValueSource::ServerDefault);

        let inches = resolve_nest_spacing(None, None, None, Some(0.1), 25.4, None).unwrap();
        assert!(close(inches.gap_x_mm, 2.54));
        assert!(close(inches.part_gap_mm, 2.54));
    }

    #[test]
    fn server_defaults_apply_when_nothing_is_set() {
        let expected = ResolvedSpacing {
            margin_mm: 10.0,
            gap_x_mm: 5.0,
            gap_y_mm: 5.0,
            part_gap_mm: 5.0,
            margin_from: ValueSource::ServerDefault,
            spacing_x_from: ValueSource::ServerDefault,
            spacing_y_from: ValueSource::ServerDefault,
        };
        let none = resolve_nest_spacing(None, None, None, None, 1.0, None).unwrap();
        assert_eq!(none, expected);
        let empty = pdm_core::NestDefaults::default();
        let blank = resolve_nest_spacing(None, None, None, None, 1.0, Some(&empty)).unwrap();
        assert_eq!(blank, expected);
    }

    #[test]
    fn zero_chosen_spacing_stores_zero_part_gap() {
        let r = resolve_nest_spacing(None, Some(0.0), Some(0.0), None, 1.0, None).unwrap();
        assert!(close(r.gap_x_mm, 0.0));
        assert!(close(r.gap_y_mm, 0.0));
        assert!(close(r.part_gap_mm, 0.0));

        let d = org(|d| {
            d.spacing_x = Some(0.0);
            d.spacing_y = Some(0.0);
        });
        let from_org = resolve_nest_spacing(None, None, None, None, 1.0, Some(&d)).unwrap();
        assert!(close(from_org.part_gap_mm, 0.0));
        assert_eq!(from_org.spacing_x_from, ValueSource::OrgNestDefaults);
    }

    #[test]
    fn one_nonzero_spacing_keeps_part_gap_at_five() {
        let r = resolve_nest_spacing(None, Some(0.0), Some(2.0), None, 1.0, None).unwrap();
        assert!(close(r.part_gap_mm, 5.0));
    }

    #[test]
    fn org_zero_margin_is_valid() {
        let d = org(|d| d.margin = Some(0.0));
        let r = resolve_nest_spacing(None, None, None, None, 1.0, Some(&d)).unwrap();
        assert!(close(r.margin_mm, 0.0));
        assert_eq!(r.margin_from, ValueSource::OrgNestDefaults);
    }

    #[test]
    fn org_negative_value_is_refused_with_its_name() {
        let d = org(|d| d.margin = Some(-1.0));
        let msg = resolve_nest_spacing(None, None, None, None, 1.0, Some(&d)).unwrap_err();
        assert!(msg.contains("margin -1"), "message: {msg}");
        assert!(msg.contains("fix it in Settings"), "message: {msg}");

        let d = org(|d| d.spacing_x = Some(-2.0));
        let msg = resolve_nest_spacing(None, None, None, None, 1.0, Some(&d)).unwrap_err();
        assert!(msg.contains("spacing X -2"), "message: {msg}");
    }

    #[test]
    fn org_value_not_finite_is_refused() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let d = org(|d| d.spacing_y = Some(bad));
            let msg = resolve_nest_spacing(None, None, None, None, 1.0, Some(&d)).unwrap_err();
            assert!(msg.contains("spacing Y"), "message: {msg}");
        }
    }

    #[test]
    fn unused_org_value_is_not_checked() {
        let d = org(|d| {
            d.margin = Some(-1.0);
            d.spacing_x = Some(-2.0);
        });
        let r = resolve_nest_spacing(Some(3.0), Some(1.0), None, None, 1.0, Some(&d)).unwrap();
        assert!(close(r.margin_mm, 3.0));
        assert!(close(r.gap_x_mm, 1.0));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod nest_choice_tests {
    use super::{
        CreateLaserNestReq, NestChoiceReq, ResolvedNest, ValueSource, resolve_nest_choices,
    };

    fn org(set: impl FnOnce(&mut pdm_core::NestDefaults)) -> pdm_core::NestDefaults {
        let mut d = pdm_core::NestDefaults::default();
        set(&mut d);
        d
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    /// A request in mm that sends nothing but the unit.
    fn bare() -> NestChoiceReq {
        NestChoiceReq {
            unit_factor: 1.0,
            ..Default::default()
        }
    }

    /// A request in mm with a sheet size and nothing else.
    fn sized(width: f64, height: f64) -> NestChoiceReq {
        NestChoiceReq {
            stock_width: Some(width),
            stock_height: Some(height),
            ..bare()
        }
    }

    /// The ten sources in the order of the `sources` object.
    fn sources(n: &ResolvedNest) -> Vec<ValueSource> {
        vec![
            n.spacing.margin_from,
            n.spacing.spacing_x_from,
            n.spacing.spacing_y_from,
            n.sheet_width_from,
            n.sheet_height_from,
            n.grain_from,
            n.corner_from,
            n.guillotine_from,
            n.labels_from,
            n.part_unit_from,
        ]
    }

    #[test]
    fn request_values_win_over_org_values() {
        let d = org(|d| {
            d.units = Some("in".into());
            d.width = Some(96.0);
            d.length = Some(48.0);
            d.margin = Some(8.0);
            d.spacing_x = Some(6.0);
            d.spacing_y = Some(7.0);
            d.grain_direction = Some("along_width".into());
            d.nesting_corner = Some("upper_right".into());
            d.guillotine = Some(true);
            d.add_part_labels = Some(true);
            d.part_unit = Some("in".into());
        });
        let r = NestChoiceReq {
            margin: Some(3.0),
            spacing_x: Some(1.0),
            spacing_y: Some(2.0),
            grain: Some("any".into()),
            corner: Some("lower_right".into()),
            guillotine: Some(false),
            add_part_labels: Some(false),
            part_unit: Some("mm".into()),
            ..sized(300.0, 200.0)
        };
        let n = resolve_nest_choices(&r, Some(&d)).unwrap();
        assert!(close(n.stock_width_mm, 300.0));
        assert!(close(n.stock_height_mm, 200.0));
        assert!(close(n.spacing.margin_mm, 3.0));
        assert!(close(n.spacing.gap_x_mm, 1.0));
        assert!(close(n.spacing.gap_y_mm, 2.0));
        assert_eq!(n.grain, "any");
        assert_eq!(n.corner, "lower_right");
        assert!(!n.guillotine);
        assert!(!n.add_part_labels);
        assert_eq!(n.part_unit, "mm");
        assert_eq!(sources(&n), vec![ValueSource::Request; 10]);
    }

    #[test]
    fn guillotine_false_in_request_wins_over_org_true() {
        let d = org(|d| d.guillotine = Some(true));
        let r = NestChoiceReq {
            guillotine: Some(false),
            ..sized(600.0, 400.0)
        };
        let n = resolve_nest_choices(&r, Some(&d)).unwrap();
        assert!(!n.guillotine);
        assert_eq!(n.guillotine_from, ValueSource::Request);

        let n = resolve_nest_choices(&sized(600.0, 400.0), Some(&d)).unwrap();
        assert!(n.guillotine);
        assert_eq!(n.guillotine_from, ValueSource::OrgNestDefaults);
    }

    #[test]
    fn org_defaults_apply_when_request_leaves_choices_out() {
        let d = org(|d| {
            d.units = Some("mm".into());
            d.width = Some(1200.0);
            d.length = Some(600.0);
            d.margin = Some(4.0);
            d.spacing_x = Some(1.5);
            d.spacing_y = Some(2.5);
            d.grain_direction = Some("along_width".into());
            d.nesting_corner = Some("upper_left".into());
            d.guillotine = Some(true);
            d.add_part_labels = Some(true);
            d.part_unit = Some("in".into());
        });
        let n = resolve_nest_choices(&bare(), Some(&d)).unwrap();
        assert!(close(n.stock_width_mm, 1200.0));
        assert!(close(n.stock_height_mm, 600.0));
        assert!(close(n.spacing.margin_mm, 4.0));
        assert!(close(n.spacing.gap_x_mm, 1.5));
        assert!(close(n.spacing.gap_y_mm, 2.5));
        assert_eq!(n.grain, "along_width");
        assert_eq!(n.corner, "upper_left");
        assert!(n.guillotine);
        assert!(n.add_part_labels);
        assert_eq!(n.part_unit, "in");
        assert_eq!(sources(&n), vec![ValueSource::OrgNestDefaults; 10]);
    }

    #[test]
    fn server_defaults_apply_when_request_and_org_leave_choices_out() {
        let n = resolve_nest_choices(&sized(600.0, 400.0), None).unwrap();
        assert!(close(n.spacing.margin_mm, 10.0));
        assert!(close(n.spacing.gap_x_mm, 5.0));
        assert!(close(n.spacing.gap_y_mm, 5.0));
        assert_eq!(n.grain, "along_length");
        assert_eq!(n.corner, "lower_left");
        assert!(!n.guillotine);
        assert!(!n.add_part_labels);
        assert_eq!(n.part_unit, "mm");
        // The sheet size came from the request. The other values fell back.
        assert_eq!(
            sources(&n),
            vec![
                ValueSource::ServerDefault,
                ValueSource::ServerDefault,
                ValueSource::ServerDefault,
                ValueSource::Request,
                ValueSource::Request,
                ValueSource::ServerDefault,
                ValueSource::ServerDefault,
                ValueSource::ServerDefault,
                ValueSource::ServerDefault,
                ValueSource::ServerDefault,
            ]
        );
    }

    #[test]
    fn blank_org_text_counts_as_unset() {
        let d = org(|d| {
            d.grain_direction = Some("  ".into());
            d.nesting_corner = Some(String::new());
            d.part_unit = Some(" ".into());
        });
        let n = resolve_nest_choices(&sized(600.0, 400.0), Some(&d)).unwrap();
        assert_eq!(n.grain, "along_length");
        assert_eq!(n.corner, "lower_left");
        assert_eq!(n.part_unit, "mm");
        assert_eq!(n.grain_from, ValueSource::ServerDefault);
        assert_eq!(n.corner_from, ValueSource::ServerDefault);
        assert_eq!(n.part_unit_from, ValueSource::ServerDefault);
    }

    #[test]
    fn unknown_request_text_keeps_request_source() {
        let r = NestChoiceReq {
            grain: Some("sideways".into()),
            ..sized(600.0, 400.0)
        };
        let n = resolve_nest_choices(&r, None).unwrap();
        assert_eq!(n.grain, "along_length");
        assert_eq!(n.grain_from, ValueSource::Request);
    }

    #[test]
    fn org_sheet_size_in_inches_is_scaled() {
        let d = org(|d| {
            d.units = Some("in".into());
            d.width = Some(96.0);
            d.length = Some(48.0);
        });
        let n = resolve_nest_choices(&bare(), Some(&d)).unwrap();
        assert!(close(n.stock_width_mm, 2438.4));
        assert!(close(n.stock_height_mm, 1219.2));
        assert_eq!(n.sheet_width_from, ValueSource::OrgNestDefaults);
        assert_eq!(n.sheet_height_from, ValueSource::OrgNestDefaults);

        // The request's own lengths still use the request's units.
        let n = resolve_nest_choices(&sized(100.0, 50.0), Some(&d)).unwrap();
        assert!(close(n.stock_width_mm, 100.0));
        assert!(close(n.stock_height_mm, 50.0));
    }

    #[test]
    fn first_sheet_fills_missing_stock_size() {
        let d = org(|d| {
            d.width = Some(1000.0);
            d.length = Some(500.0);
        });
        let r = NestChoiceReq {
            unit_factor: 25.4,
            first_sheet: Some((48.0, 96.0)),
            ..Default::default()
        };
        let n = resolve_nest_choices(&r, Some(&d)).unwrap();
        assert!(close(n.stock_width_mm, 1219.2));
        assert!(close(n.stock_height_mm, 2438.4));
        assert_eq!(n.sheet_width_from, ValueSource::Request);
        assert_eq!(n.sheet_height_from, ValueSource::Request);

        // A stock width from the request still wins over the first sheet.
        let r = NestChoiceReq {
            stock_width: Some(20.0),
            ..r
        };
        let n = resolve_nest_choices(&r, Some(&d)).unwrap();
        assert!(close(n.stock_width_mm, 508.0));
    }

    #[test]
    fn missing_sheet_size_without_org_size_is_refused() {
        let msg = resolve_nest_choices(&bare(), None).unwrap_err();
        assert!(msg.contains("no sheet width"), "message: {msg}");
        assert!(msg.contains("stock_width_mm"), "message: {msg}");
        assert!(msg.contains("Settings"), "message: {msg}");

        let r = NestChoiceReq {
            stock_width: Some(600.0),
            ..bare()
        };
        let msg = resolve_nest_choices(&r, None).unwrap_err();
        assert!(msg.contains("no sheet height"), "message: {msg}");
        assert!(msg.contains("stock_height_mm"), "message: {msg}");
        assert!(msg.contains("length"), "message: {msg}");
    }

    #[test]
    fn org_sheet_size_must_be_finite_and_above_zero() {
        for bad in [0.0, -5.0, f64::NAN, f64::INFINITY] {
            let d = org(|d| d.width = Some(bad));
            let msg = resolve_nest_choices(&bare(), Some(&d)).unwrap_err();
            assert!(msg.contains("have width"), "message: {msg}");
            assert!(msg.contains("fix it in Settings"), "message: {msg}");

            // The request sends the width, so only the height uses the org.
            let d = org(|d| d.length = Some(bad));
            let r = NestChoiceReq {
                stock_width: Some(600.0),
                ..bare()
            };
            let msg = resolve_nest_choices(&r, Some(&d)).unwrap_err();
            assert!(msg.contains("have length"), "message: {msg}");
            assert!(msg.contains("fix it in Settings"), "message: {msg}");
        }
    }

    #[test]
    fn unused_org_sheet_size_is_not_checked() {
        let d = org(|d| {
            d.width = Some(-5.0);
            d.length = Some(f64::NAN);
        });
        let n = resolve_nest_choices(&sized(600.0, 400.0), Some(&d)).unwrap();
        assert!(close(n.stock_width_mm, 600.0));
        assert!(close(n.stock_height_mm, 400.0));

        // With `sheets` sent, the org's sizes are not used at all.
        let r = NestChoiceReq {
            first_sheet: Some((600.0, 400.0)),
            ..bare()
        };
        let n = resolve_nest_choices(&r, Some(&d)).unwrap();
        assert!(close(n.stock_width_mm, 600.0));
        assert!(close(n.stock_height_mm, 400.0));
    }

    #[test]
    fn sources_json_has_the_ten_keys() {
        let n = resolve_nest_choices(&sized(600.0, 400.0), None).unwrap();
        let j = n.sources_json();
        let obj = j.as_object().unwrap();
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "corner",
                "grain",
                "guillotine",
                "labels",
                "margin",
                "part_unit",
                "sheet_height",
                "sheet_width",
                "spacing_x",
                "spacing_y",
            ]
        );
        assert_eq!(j["sheet_width"], "request");
        assert_eq!(j["margin"], "server default");
    }

    #[test]
    fn absent_choices_stay_none_in_the_request() {
        let req: CreateLaserNestReq = serde_json::from_str(r#"{"name":"n"}"#).unwrap();
        assert!(req.stock_width_mm.is_none());
        assert!(req.stock_height_mm.is_none());
        assert!(req.guillotine.is_none());
        assert!(req.add_part_labels.is_none());

        let req: CreateLaserNestReq =
            serde_json::from_str(r#"{"name":"n","guillotine":false,"add_part_labels":true}"#)
                .unwrap();
        assert_eq!(req.guillotine, Some(false));
        assert_eq!(req.add_part_labels, Some(true));
    }
}

/// The nest-level default part source unit (a concrete "mm"/"in"). Files that
/// declare `$INSUNITS` are still honoured first; this only applies to
/// unit-less files. Defaults to mm.
fn default_part_unit_of(v: &Option<String>) -> String {
    match v
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("in") | Some("inch") | Some("inches") | Some("imperial") => "in".into(),
        _ => "mm".into(),
    }
}

/// Resolve the exact flat-pattern DXF + metadata for a requested nest part.
async fn resolve_part_source(
    state: &AppState,
    org: Uuid,
    req: &NestPartReq,
) -> Result<PartSource, AppError> {
    let item = pdm_db::get_item(&state.pool, req.item_id, org)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("item {}", req.item_id))))?;
    let spec = pdm_db::get_item_sheet_metal(&state.pool, org, req.item_id).await?;

    // Router parts follow the head by default even while its DXF is pending.
    let selected_version = match req.file_version_id {
        None if pdm_db::is_onshape_router_part(&state.pool, org, req.item_id).await? => {
            let file = pdm_db::get_file(&state.pool, req.item_id).await?
                .ok_or_else(|| AppError(PdmError::Validation("item has no file".into())))?;
            let head = pdm_db::get_head_version(&state.pool, file.id).await?
                .ok_or_else(|| AppError(PdmError::Validation("item has no version".into())))?;
            Some(head.id)
        }
        explicit => explicit,
    };
    // An explicit version, the newest artifact, or the legacy pointer.
    let (version_id, dxf_sha, dxf_size, unit, artifact_id): (
        Uuid,
        String,
        i64,
        String,
        Option<Uuid>,
    ) = if let Some(v) = selected_version {
        // The version must be one of this item's (and so this organization's).
        let source = pdm_db::version_source(&state.pool, org, v)
            .await?
            .filter(|source| source.item_id == req.item_id)
            .ok_or_else(|| AppError(PdmError::NotFound(format!("version {v}"))))?;
        // Prefer a revision-bound artifact for this version.
        if let Some(art) =
            pdm_db::latest_flat_pattern_artifact(&state.pool, org, req.item_id, v).await?
        {
            (v, art.sha256, art.size_bytes, art.unit, Some(art.id))
        } else if is_dxf_filename(&source.filename) {
            // The version itself is a DXF.
            let version = pdm_db::get_version(&state.pool, v)
                .await?
                .ok_or_else(|| AppError(PdmError::NotFound(format!("version {v}"))))?;
            let blob = pdm_db::get_blob_by_id(&state.pool, version.blob_id)
                .await?
                .ok_or_else(|| AppError(PdmError::Validation("version has no blob".into())))?;
            (
                v,
                blob.sha256,
                blob.size_bytes,
                req.unit.clone().unwrap_or_else(|| "unknown".into()),
                None,
            )
        } else {
            return Err(AppError(PdmError::Validation(
                "the selected version has no flat-pattern DXF".into(),
            )));
        }
    } else if let Some(art) = pdm_db::list_flat_pattern_artifacts(&state.pool, org, req.item_id)
        .await?
        .into_iter()
        .next()
    {
        (
            art.file_version_id,
            art.sha256,
            art.size_bytes,
            art.unit,
            Some(art.id),
        )
    } else if let Some(sha) = spec.as_ref().and_then(|s| s.flat_pattern_sha.clone()) {
        let file = pdm_db::get_file(&state.pool, req.item_id)
            .await?
            .ok_or_else(|| AppError(PdmError::Validation("item has no file".into())))?;
        let head = pdm_db::get_head_version(&state.pool, file.id)
            .await?
            .ok_or_else(|| AppError(PdmError::Validation("item has no version".into())))?;
        // POST /sheet-metal takes this sha from the client: only this organization's blobs.
        let size = pdm_db::get_blob_by_sha(&state.pool, org, &sha)
            .await?
            .map(|b| b.size_bytes)
            .ok_or_else(|| {
                AppError(PdmError::Validation(
                    "the flat-pattern DXF is not in this organization".into(),
                ))
            })?;
        (head.id, sha, size, "unknown".into(), None)
    } else if let Some(head) = head_dxf_version(&state.pool, org, req.item_id).await? {
        // The item's head version is itself a DXF flat pattern.
        let blob = pdm_db::get_blob_by_id(&state.pool, head.blob_id)
            .await?
            .ok_or_else(|| AppError(PdmError::Validation("version has no blob".into())))?;
        (
            head.id,
            blob.sha256,
            blob.size_bytes,
            req.unit.clone().unwrap_or_else(|| "unknown".into()),
            None,
        )
    } else {
        return Err(AppError(PdmError::Validation(
            "no flat-pattern DXF for this part; generate or attach one first".into(),
        )));
    };

    let version = pdm_db::get_version(&state.pool, version_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("version".into())))?;
    let revision_label = format!("V{}-R{}", version.version, version.revision);

    Ok(PartSource {
        item_id: req.item_id,
        file_version_id: version_id,
        artifact_id,
        dxf_sha,
        dxf_size,
        part_number: item.part_number,
        revision_label,
        layer_cut: req
            .layer_cut
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| pdm_nesting::part::LAYER_CUT_AUTO.to_string()),
        layers_mark: req.layers_mark.clone().unwrap_or_default(),
        layer_roles: validate_layer_roles(&req.layer_roles)?,
        unit: req.unit.clone().unwrap_or(unit),
        mirror: req.mirror,
        allow_mirror: req.allow_mirror,
        part_grain: grain_value(req.grain.as_deref()),
        step_angle: req.step_angle,
        priority: req.priority,
        label: req.label.clone().unwrap_or_default(),
        use_bounding_box: req.use_bounding_box,
        common_edge: req.common_edge,
        min_qty: req.min_qty,
        filler_qty: req.filler_qty.max(0),
        material: spec.as_ref().and_then(|s| s.material.clone()),
        thickness_mm: spec.as_ref().and_then(|s| s.thickness_mm),
    })
}

/// Normalise a part line's layer-role plan: reject unknown roles, blind
/// entries without a positive depth (mm), and layers named more than once.
/// An absent plan comes back empty (the worker keeps the legacy behaviour).
fn validate_layer_roles(
    roles: &Option<Vec<pdm_core::NestLayerRole>>,
) -> Result<Vec<pdm_core::NestLayerRole>, AppError> {
    let Some(roles) = roles else {
        return Ok(Vec::new());
    };
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for r in roles {
        if r.layer.trim().is_empty() {
            return Err(AppError(PdmError::Validation(
                "a layer role needs a layer name".into(),
            )));
        }
        let key = r.layer.trim().to_ascii_lowercase();
        if !seen.insert(key.clone()) {
            return Err(AppError(PdmError::Validation(format!(
                "layer {} appears more than once in the layer roles",
                key
            ))));
        }
        if !r.is_valid() {
            return Err(AppError(PdmError::Validation(format!(
                "layer {}: the role must be cut, blind, mark or ignore, and a blind layer \
                 needs a positive depth in mm",
                r.layer
            ))));
        }
    }
    Ok(roles
        .iter()
        .map(|r| pdm_core::NestLayerRole {
            layer: r.layer.trim().to_string(),
            ..r.clone()
        })
        .collect())
}

/// Normalise a part grain direction to the stored canonical form (default
/// "any": no preference).
fn grain_value(v: Option<&str>) -> String {
    match v.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("along_width") | Some("across") | Some("width") => "along_width".into(),
        Some("along_length") | Some("length") => "along_length".into(),
        _ => "any".into(),
    }
}

/// Normalise the sheet grain direction (default "along_length").
fn sheet_grain_value(v: &Option<String>) -> String {
    match v
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("along_width") | Some("across") | Some("width") => "along_width".into(),
        Some("any") => "any".into(),
        _ => "along_length".into(),
    }
}

/// Normalise the nesting corner (default "lower_left").
fn corner_value(v: &Option<String>) -> String {
    match v
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("lower_right") | Some("bottom_right") => "lower_right".into(),
        Some("upper_left") | Some("top_left") => "upper_left".into(),
        Some("upper_right") | Some("top_right") => "upper_right".into(),
        _ => "lower_left".into(),
    }
}

/// The item's head version, if its file is a DXF flat pattern.
async fn head_dxf_version(
    pool: &sqlx::PgPool,
    _org: Uuid,
    item_id: Uuid,
) -> Result<Option<pdm_core::FileVersion>, AppError> {
    let file = match pdm_db::get_file(pool, item_id).await? {
        Some(f) => f,
        None => return Ok(None),
    };
    if !is_dxf_filename(&file.filename) {
        return Ok(None);
    }
    pdm_db::get_head_version(pool, file.id)
        .await
        .map_err(AppError)
}

/// One nest part for the rebuilt-design lookup: item, source version, DXF sha, part number.
type RebuiltPartLine = (Uuid, Uuid, String, String);

/// The rebuilt-design texts by (item, version, DXF sha). See `pdm_db::flat_pattern_rebuilt_texts`.
type RebuiltTexts =
    std::collections::HashMap<(Uuid, Uuid, String), (Vec<String>, Vec<String>)>;

/// The texts of one nest part: (all of SolidCraft's texts, the texts about a changed body).
/// Both lists are empty when SolidCraft rebuilt nothing for this flat pattern.
fn rebuilt_texts_of(
    texts: &RebuiltTexts,
    item_id: Uuid,
    version_id: Uuid,
    dxf_sha: &str,
) -> (Vec<String>, Vec<String>) {
    texts
        .get(&(item_id, version_id, dxf_sha.to_string()))
        .cloned()
        .unwrap_or_default()
}

/// Read the rebuilt-design texts for the nest part lines of one request.
async fn rebuilt_texts_for_lines(
    state: &AppState,
    org: Uuid,
    lines: &[RebuiltPartLine],
) -> Result<RebuiltTexts, PdmError> {
    let keys: Vec<(Uuid, Uuid, String)> = lines
        .iter()
        .map(|(item_id, version_id, sha, _)| (*item_id, *version_id, sha.clone()))
        .collect();
    pdm_db::flat_pattern_rebuilt_texts(&state.pool, org, &keys).await
}

/// The parts of a nest that SolidCraft rebuilt with a changed body: one entry per (item,
/// version), in part order. A part whose texts are about a sketch only is left out.
fn rebuilt_nest_parts_of(
    texts: &RebuiltTexts,
    lines: &[RebuiltPartLine],
) -> Vec<pdm_core::RebuiltNestPart> {
    let mut out: Vec<pdm_core::RebuiltNestPart> = Vec::new();
    for (item_id, version_id, sha, part_number) in lines {
        if out
            .iter()
            .any(|p| p.item_id == *item_id && p.file_version_id == *version_id)
        {
            continue;
        }
        let (rebuilt_differently, rebuilt_bodies) =
            rebuilt_texts_of(texts, *item_id, *version_id, sha);
        if rebuilt_bodies.is_empty() {
            continue;
        }
        out.push(pdm_core::RebuiltNestPart {
            item_id: *item_id,
            file_version_id: *version_id,
            part_number: part_number.clone(),
            rebuilt_differently,
            rebuilt_bodies,
        });
    }
    out
}

/// Preflight: resolve every part and report structured readiness without creating
/// the run.
pub async fn validate_laser_nest(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<CreateLaserNestReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    require_ordinary_part(&body.parts)?;
    let mut problems: Vec<serde_json::Value> = Vec::new();
    let mut parts = Vec::new();
    for p in &body.parts {
        match resolve_part_source(&state, org, p).await {
            Ok(src) => parts.push(src),
            Err(e) => problems.push(serde_json::json!({
                "item_id": p.item_id,
                "problem": e.0.to_string(),
            })),
        }
    }
    // Mixed-material / thickness check.
    let materials: Vec<&Option<String>> = parts.iter().map(|p| &p.material).collect();
    let thickness: Vec<Option<f64>> = parts.iter().map(|p| p.thickness_mm).collect();
    let material_ok = materials
        .windows(2)
        .all(|w| w[0].as_deref() == w[1].as_deref());
    let thickness_ok = thickness.windows(2).all(|w| w[0] == w[1]);
    // The same rule as the create: the nest's thickness is the entered one, else its first part's.
    if body.thickness_mm.is_none() && parts.first().is_some_and(|p| p.thickness_mm.is_none()) {
        for p in &parts {
            if pdm_db::is_onshape_router_part(&state.pool, org, p.item_id).await? {
                problems.push(serde_json::json!({
                    "item_id": p.item_id,
                    "problem": "a router nest needs a sheet thickness: enter the thickness, or set it on the part's sheet-metal spec",
                }));
                break;
            }
        }
    }
    // SolidCraft rebuilt the design of some parts with another body shape. The PDM warns
    // about them and does not refuse the nest, so `ok` and `problems` do not change.
    let lines: Vec<RebuiltPartLine> = parts
        .iter()
        .map(|p| {
            (
                p.item_id,
                p.file_version_id,
                p.dxf_sha.clone(),
                p.part_number.clone(),
            )
        })
        .collect();
    let rebuilt = rebuilt_texts_for_lines(&state, org, &lines).await?;
    Ok(serde_json::json!({
        "ok": problems.is_empty() && material_ok && thickness_ok,
        "problems": problems,
        "mixed_material": !material_ok,
        "mixed_thickness": !thickness_ok,
        "material": body.material.clone().or_else(|| parts.first().and_then(|p| p.material.clone())),
        "thickness_mm": body.thickness_mm.or_else(|| parts.first().and_then(|p| p.thickness_mm)),
        "parts": parts.iter().zip(body.parts.iter()).map(|(p, req)| {
            let (rebuilt_differently, rebuilt_bodies) =
                rebuilt_texts_of(&rebuilt, p.item_id, p.file_version_id, &p.dxf_sha);
            serde_json::json!({
                "item_id": p.item_id,
                "part_number": p.part_number,
                "revision": p.revision_label,
                "file_version_id": p.file_version_id,
                "dxf_sha": p.dxf_sha,
                "quantity": req.quantity,
                "filler": req.filler,
                "unit": p.unit,
                "rebuilt_differently": rebuilt_differently,
                "rebuilt_bodies": rebuilt_bodies,
            })
        }).collect::<Vec<_>>(),
        "rebuilt_parts": rebuilt_nest_parts_of(&rebuilt, &lines),
    })
    .into())
}

pub async fn create_laser_nest(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<CreateLaserNestReq>,
) -> Result<Response, AppError> {
    let user = require_role(&authed, "editor")?;
    let org = require_org(&authed);
    require_ordinary_part(&body.parts)?;
    // Interpret the dimensional inputs in the user's chosen unit; store mm.
    let um = stock_unit_factor(&body.units);
    let org_defaults = pdm_db::get_org_nest_defaults(&state.pool, org).await?;
    let origin_x = body.origin_x_mm.map(|v| v * um).unwrap_or(0.0);
    let origin_y = body.origin_y_mm.map(|v| v * um).unwrap_or(0.0);
    let sheet_sheet_distance = body.sheet_sheet_distance_mm.map(|v| v * um).unwrap_or(0.0);
    let fill_direction = body.fill_direction.clone().unwrap_or_else(|| "auto".into());
    // Sheet-size definitions (mm). Empty = the legacy single stock size.
    let sheet_defs: Vec<pdm_core::SheetDef> = if body.sheets.is_empty() {
        vec![]
    } else {
        for s in &body.sheets {
            if s.width_mm <= 0.0 || s.length_mm <= 0.0 {
                return Err(AppError(PdmError::BadRequest(
                    "each sheet definition needs positive width and length".into(),
                )));
            }
            if let Some(q) = s.quantity
                && q < 1
            {
                return Err(AppError(PdmError::BadRequest(
                    "sheet quantity must be at least 1 (or omitted for 'as many as needed')".into(),
                )));
            }
        }
        body.sheets
            .iter()
            .map(|s| pdm_core::SheetDef {
                width_mm: s.width_mm * um,
                length_mm: s.length_mm * um,
                quantity: s.quantity,
            })
            .collect()
    };
    // Each choice the request leaves out comes from the org's nest defaults,
    // then from the server default. A sheet size with no source is refused.
    let choices = NestChoiceReq {
        unit_factor: um,
        stock_width: body.stock_width_mm,
        stock_height: body.stock_height_mm,
        first_sheet: body.sheets.first().map(|s| (s.width_mm, s.length_mm)),
        margin: body.edge_margin_mm,
        spacing_x: body.spacing_x_mm,
        spacing_y: body.spacing_y_mm,
        part_gap: body.part_gap_mm,
        grain: body.grain_direction.clone(),
        corner: body.nesting_corner.clone(),
        guillotine: body.guillotine,
        add_part_labels: body.add_part_labels,
        part_unit: body.default_part_unit.clone(),
    };
    let resolved_nest = resolve_nest_choices(&choices, org_defaults.as_ref())
        .map_err(|msg| AppError(PdmError::Validation(msg)))?;
    let spacing = resolved_nest.spacing;
    let sources = resolved_nest.sources_json();
    let mut resolved: Vec<PartSource> = Vec::new();
    for p in &body.parts {
        resolved.push(resolve_part_source(&state, org, p).await?);
    }
    // Mixed material/thickness within one run is rejected unless the user
    // confirmed to nest the different parts together anyway (mixed_ok).
    if !body.mixed_ok {
        for w in resolved.windows(2) {
            if w[0].material != w[1].material {
                return Err(AppError(PdmError::Validation(
                    "all parts in a nest must share the same material (use separate runs)".into(),
                )));
            }
            if w[0].thickness_mm != w[1].thickness_mm {
                return Err(AppError(PdmError::Validation(
                    "all parts in a nest must share the same thickness (use separate runs)".into(),
                )));
            }
        }
    }
    // SolidCraft rebuilt the design of some parts with another body shape. The PDM warns
    // about them and does not refuse the nest. The read runs before the nest is written.
    let lines: Vec<RebuiltPartLine> = resolved
        .iter()
        .map(|p| {
            (
                p.item_id,
                p.file_version_id,
                p.dxf_sha.clone(),
                p.part_number.clone(),
            )
        })
        .collect();
    let rebuilt = rebuilt_texts_for_lines(&state, org, &lines).await?;
    let rebuilt_parts = rebuilt_nest_parts_of(&rebuilt, &lines);
    let material = body
        .material
        .clone()
        .or_else(|| resolved.first().and_then(|p| p.material.clone()));
    let thickness = body
        .thickness_mm
        .or_else(|| resolved.first().and_then(|p| p.thickness_mm));
    if thickness.is_none() {
        for p in &resolved {
            if pdm_db::is_onshape_router_part(&state.pool, org, p.item_id).await? {
                return Err(AppError(PdmError::Validation(
                    "a router nest needs a sheet thickness: enter the thickness, or set it on the part's sheet-metal spec".into(),
                )));
            }
        }
    }

    let params = pdm_db::LaserNestParams {
        name: body.name,
        project_id: body.project_id,
        machine_id: body.machine_id,
        material,
        thickness_mm: thickness,
        stock_width_mm: resolved_nest.stock_width_mm,
        stock_height_mm: resolved_nest.stock_height_mm,
        edge_margin_mm: spacing.margin_mm,
        part_gap_mm: spacing.part_gap_mm,
        spacing_x_mm: spacing.gap_x_mm,
        spacing_y_mm: spacing.gap_y_mm,
        grain_direction: resolved_nest.grain,
        nesting_corner: resolved_nest.corner,
        origin_x_mm: origin_x,
        origin_y_mm: origin_y,
        sheet_sheet_distance_mm: sheet_sheet_distance,
        guillotine: resolved_nest.guillotine,
        add_part_labels: resolved_nest.add_part_labels,
        fill_direction,
        auto_sheet_origins: body.auto_sheet_origins,
        fill_all_sheets: body.fill_all_sheets,
        optimized_pairs: body.optimized_pairs,
        nest_in_cutouts: body.nest_in_cutouts,
        sheet_defs,
        chord_tol_mm: pdm_nesting::part::DEFAULT_CHORD_TOL,
        join_tol_mm: pdm_nesting::part::DEFAULT_JOIN_TOL,
        default_part_unit: resolved_nest.part_unit,
        // Empty = derive rotations from the grain settings.
        allowed_rotations: body.allowed_rotations.clone().unwrap_or_default(),
        time_budget_sec: 600,
        attempt_limit_sec: 60,
        max_sheets: 16,
        seed: body.seed,
        solver_version: Some("sparrow 0.3.0 / jagua-rs 2.0.0".into()),
        engine_build: Some("pinned sparrow b8ef033".into()),
        created_by: Some(user.id),
        parent_nest_id: None,
    };
    let part_inputs: Vec<pdm_db::LaserNestPartInput> = resolved
        .iter()
        .zip(body.parts.iter())
        .enumerate()
        .map(|(ordinal, (src, req))| pdm_db::LaserNestPartInput {
            item_id: src.item_id,
            file_version_id: src.file_version_id,
            artifact_id: src.artifact_id,
            dxf_sha: src.dxf_sha.clone(),
            dxf_size: src.dxf_size,
            part_number: src.part_number.clone(),
            revision_label: Some(src.revision_label.clone()),
            quantity: req.quantity.max(1),
            layer_cut: src.layer_cut.clone(),
            layers_mark: src.layers_mark.clone(),
            layer_roles: if src.layer_roles.is_empty() {
                None
            } else {
                Some(src.layer_roles.clone())
            },
            unit: src.unit.clone(),
            mirror: src.mirror,
            allow_mirror: src.allow_mirror,
            part_grain: src.part_grain.clone(),
            step_angle: src.step_angle,
            priority: src.priority,
            label: src.label.clone(),
            use_bounding_box: src.use_bounding_box,
            common_edge: src.common_edge,
            min_qty: src.min_qty,
            filler_qty: src.filler_qty,
            filler: req.filler,
            ordinal: ordinal as i32,
        })
        .collect();

    let (nest, job) =
        pdm_db::create_laser_nest_run(&state.pool, org, &params, &part_inputs).await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "laser_nest.create",
        "laser_nest",
        None,
        Some(serde_json::json!(nest.id)),
    )
    .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "nest": nest,
            "job": job,
            "sources": sources,
            "rebuilt_parts": rebuilt_parts,
        })),
    )
        .into_response())
}

pub async fn list_laser_nests(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Query(q): Query<ListLaserNestsQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let nests =
        pdm_db::list_laser_nests(&state.pool, org, q.project_id, q.limit.unwrap_or(50)).await?;
    // Each nest carries its rebuilt parts. SolidCraft rebuilt their designs with another body
    // shape. The PDM warns and does not refuse.
    let ids: Vec<Uuid> = nests.iter().map(|n| n.id).collect();
    let mut rebuilt = pdm_db::laser_nest_rebuilt_parts(&state.pool, org, &ids).await?;
    let mut rows = Vec::with_capacity(nests.len());
    for nest in &nests {
        let mut row = serde_json::to_value(nest)
            .map_err(|e| AppError(PdmError::Internal(e.to_string())))?;
        row["rebuilt_parts"] = serde_json::json!(rebuilt.remove(&nest.id).unwrap_or_default());
        rows.push(row);
    }
    Ok(serde_json::json!({ "nests": rows }).into())
}

pub async fn get_laser_nest(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let org = require_org(&authed);
    let detail = pdm_db::get_laser_nest_detail(&state.pool, id, org)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("laser nest".into())))?;
    let mut out = serde_json::to_value(&detail)
        .map_err(|e| AppError(PdmError::Internal(e.to_string())))?;
    // The mounting holes the run placed on each sheet, from the run's manifest (nests from
    // before it kept none have none). A manifest that cannot be read leaves the detail
    // without them: the sheet DXFs and the pull are unaffected.
    if let Some(sha) = &detail.nest.manifest_sha
        && let Ok(Some(blob)) = pdm_db::get_blob_by_sha(&state.pool, org, sha).await
        && let Ok(data) = state.store.get_by_sha(&blob.sha256).await
        && let Ok(manifest) = serde_json::from_slice::<serde_json::Value>(&data)
        && let (Some(msheets), Some(sheets)) =
            (manifest["sheets"].as_array(), out["sheets"].as_array_mut())
    {
        for sheet in sheets.iter_mut() {
            let index = sheet["sheet_index"].as_i64().unwrap_or(-1);
            let mount = msheets
                .iter()
                .find(|m| m["sheet_index"].as_i64() == Some(index))
                .and_then(|m| (!m["mounts"].is_null()).then(|| m["mounts"].clone()));
            if let Some(mount) = mount {
                sheet["mounts"] = mount;
            }
        }
    }
    // SolidCraft rebuilt the design of some parts with another body shape. The PDM warns
    // about them and does not refuse. Each part entry carries its own texts.
    let lines: Vec<RebuiltPartLine> = detail
        .parts
        .iter()
        .map(|p| {
            (
                p.item_id,
                p.file_version_id,
                p.dxf_sha.clone(),
                p.part_number.clone(),
            )
        })
        .collect();
    let rebuilt = rebuilt_texts_for_lines(&state, org, &lines).await?;
    if let Some(parts) = out["parts"].as_array_mut() {
        for (entry, p) in parts.iter_mut().zip(detail.parts.iter()) {
            let (rebuilt_differently, rebuilt_bodies) =
                rebuilt_texts_of(&rebuilt, p.item_id, p.file_version_id, &p.dxf_sha);
            entry["rebuilt_differently"] = serde_json::json!(rebuilt_differently);
            entry["rebuilt_bodies"] = serde_json::json!(rebuilt_bodies);
        }
    }
    out["rebuilt_parts"] = serde_json::json!(rebuilt_nest_parts_of(&rebuilt, &lines));
    Ok(serde_json::json!({ "detail": out }).into())
}

/// POST /laser-nests/{id}/cancel — cancel a queued/running nest.
pub async fn cancel_laser_nest(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, AppError> {
    let user = require_role(&authed, "editor")?;
    let org = require_org(&authed);
    let nest = pdm_db::get_laser_nest(&state.pool, id, org)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("laser nest".into())))?;
    if !matches!(nest.status.as_str(), "queued" | "running") {
        return Err(AppError(PdmError::Conflict(format!(
            "nest is {}/can't be cancelled",
            nest.status
        ))));
    }
    let nest = pdm_db::set_laser_nest_status(&state.pool, org, id, "cancelled", None)
        .await?
        .ok_or_else(|| AppError(PdmError::Conflict("nest already terminal".into())))?;
    // Its queued run settles at once; its running run is ended by the worker's
    // watchdog, which kills the solver and settles the job (the nest row is
    // already cancelled, so the settle is a no-op for it).
    let nest_id = id.to_string();
    let _ = sqlx::query(
        "UPDATE jobs SET status = 'cancelled', cancel_requested = false, last_error = '',
                 progress = NULL, progress_note = 'Ended', updated_at = now()
          WHERE org_id = $1 AND kind = 'laser.nest' AND status = 'queued'
            AND payload->>'nest_id' = $2",
    )
    .bind(org)
    .bind(&nest_id)
    .execute(&state.pool)
    .await;
    let _ = sqlx::query(
        "UPDATE jobs SET cancel_requested = true, progress_note = 'Ending…', updated_at = now()
          WHERE org_id = $1 AND kind = 'laser.nest' AND status = 'running'
            AND payload->>'nest_id' = $2",
    )
    .bind(org)
    .bind(&nest_id)
    .execute(&state.pool)
    .await;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "laser_nest.cancel",
        "laser_nest",
        None,
        Some(serde_json::json!(id)),
    )
    .await?;
    Ok(serde_json::json!({ "nest": nest }).into())
}

/// POST /laser-nests/{id}/rerun — a new linked run from the same source parts.
pub async fn rerun_laser_nest(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
) -> Result<Response, AppError> {
    let user = require_role(&authed, "editor")?;
    let org = require_org(&authed);
    let parent = pdm_db::get_laser_nest(&state.pool, id, org)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("laser nest".into())))?;
    let parts = pdm_db::list_laser_nest_parts(&state.pool, id, org).await?;
    let params = pdm_db::LaserNestParams {
        name: format!("{} (rerun)", parent.name),
        project_id: parent.project_id,
        machine_id: parent.machine_id,
        material: parent.material.clone(),
        thickness_mm: parent.thickness_mm,
        stock_width_mm: parent.stock_width_mm,
        stock_height_mm: parent.stock_height_mm,
        edge_margin_mm: parent.edge_margin_mm,
        part_gap_mm: parent.part_gap_mm,
        spacing_x_mm: parent.spacing_x_mm,
        spacing_y_mm: parent.spacing_y_mm,
        grain_direction: parent.grain_direction.clone(),
        nesting_corner: parent.nesting_corner.clone(),
        origin_x_mm: parent.origin_x_mm,
        origin_y_mm: parent.origin_y_mm,
        sheet_sheet_distance_mm: parent.sheet_sheet_distance_mm,
        guillotine: parent.guillotine,
        add_part_labels: parent.add_part_labels,
        fill_direction: parent.fill_direction.clone(),
        auto_sheet_origins: parent.auto_sheet_origins,
        fill_all_sheets: parent.fill_all_sheets,
        optimized_pairs: parent.optimized_pairs,
        nest_in_cutouts: parent.nest_in_cutouts,
        sheet_defs: parent.sheet_defs.0.clone(),
        chord_tol_mm: parent.chord_tol_mm,
        join_tol_mm: parent.join_tol_mm,
        default_part_unit: parent.default_part_unit.clone(),
        allowed_rotations: parent.allowed_rotations.0.clone(),
        time_budget_sec: parent.time_budget_sec,
        attempt_limit_sec: parent.attempt_limit_sec,
        max_sheets: parent.max_sheets,
        seed: None,
        solver_version: parent.solver_version.clone(),
        engine_build: parent.engine_build.clone(),
        created_by: Some(user.id),
        parent_nest_id: Some(parent.id),
    };
    let inputs: Vec<pdm_db::LaserNestPartInput> = parts
        .iter()
        .map(|p| pdm_db::LaserNestPartInput {
            item_id: p.item_id,
            file_version_id: p.file_version_id,
            artifact_id: p.artifact_id,
            dxf_sha: p.dxf_sha.clone(),
            dxf_size: p.dxf_size,
            part_number: p.part_number.clone(),
            revision_label: p.revision_label.clone(),
            quantity: p.quantity,
            layer_cut: p.layer_cut.clone(),
            layers_mark: p.layers_mark.0.clone(),
            layer_roles: p.layer_roles.as_ref().map(|j| j.0.clone()),
            unit: p.unit.clone(),
            mirror: p.mirror,
            allow_mirror: p.allow_mirror,
            part_grain: p.part_grain.clone(),
            step_angle: p.step_angle,
            priority: p.priority,
            label: p.label.clone(),
            use_bounding_box: p.use_bounding_box,
            common_edge: p.common_edge,
            min_qty: p.min_qty,
            filler_qty: p.filler_qty,
            filler: p.filler,
            ordinal: p.ordinal,
        })
        .collect();
    let (nest, job) = pdm_db::create_laser_nest_run(&state.pool, org, &params, &inputs).await?;
    // SolidCraft rebuilt the design of some parts with another body shape. The PDM warns
    // about them and does not refuse. The rerun exists already, so a failed read gives no
    // list and the detail still shows the parts.
    let rebuilt_parts = match pdm_db::laser_nest_rebuilt_parts(&state.pool, org, &[nest.id]).await
    {
        Ok(mut map) => map.remove(&nest.id).unwrap_or_default(),
        Err(e) => {
            tracing::warn!(nest = %nest.id, error = %e, "rerun: rebuilt parts not read");
            Vec::new()
        }
    };
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(user.id),
        "",
        "laser_nest.rerun",
        "laser_nest",
        None,
        Some(serde_json::json!(nest.id)),
    )
    .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "nest": nest,
            "job": job,
            "rebuilt_parts": rebuilt_parts,
        })),
    )
        .into_response())
}

/// GET /laser-nests/{id}/sheets/{index}/dxf — download one sheet's DXF.
pub async fn download_laser_nest_sheet_dxf(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path((id, index)): Path<(Uuid, i32)>,
) -> Result<Response, AppError> {
    let org = require_org(&authed);
    let nest = pdm_db::get_laser_nest(&state.pool, id, org)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("laser nest".into())))?;
    let sheet = pdm_db::get_laser_nest_sheet(&state.pool, id, org, index)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("sheet".into())))?;
    let sha = sheet
        .dxf_sha
        .ok_or_else(|| AppError(PdmError::NotFound("sheet DXF not produced".into())))?;
    let blob = pdm_db::get_blob_by_sha(&state.pool, org, &sha)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("sheet DXF blob".into())))?;
    let (size, body) = crate::blob_download::stored_body(&state.store, &blob.sha256).await?;
    let safe: String = nest
        .name
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | ' ') {
                '_'
            } else {
                c
            }
        })
        .collect();
    axum::http::Response::builder()
        .status(200)
        .header("content-type", "application/dxf")
        .header("content-length", size.to_string())
        .header(
            "content-disposition",
            format!("attachment; filename=\"{safe}-sheet{index}.dxf\""),
        )
        .body(body)
        .map_err(|e| AppError(PdmError::Internal(e.to_string())))
}

/// GET /laser-nests/{id}/sheets/{index}/preview — one sheet's SVG preview.
pub async fn download_laser_nest_sheet_preview(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path((id, index)): Path<(Uuid, i32)>,
) -> Result<Response, AppError> {
    let org = require_org(&authed);
    pdm_db::get_laser_nest(&state.pool, id, org)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("laser nest".into())))?;
    let sheet = pdm_db::get_laser_nest_sheet(&state.pool, id, org, index)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("sheet".into())))?;
    let sha = sheet
        .preview_sha
        .ok_or_else(|| AppError(PdmError::NotFound("sheet preview not produced".into())))?;
    let blob = pdm_db::get_blob_by_sha(&state.pool, org, &sha)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("preview blob".into())))?;
    let (size, body) = crate::blob_download::stored_body(&state.store, &blob.sha256).await?;
    axum::http::Response::builder()
        .status(200)
        .header("content-type", "image/svg+xml")
        .header("content-length", size.to_string())
        .body(body)
        .map_err(|e| AppError(PdmError::Internal(e.to_string())))
}

/// GET /laser-nests/{id}/package — ZIP of every sheet's DXF + preview + manifest.
pub async fn download_laser_nest_package(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(id): Path<Uuid>,
) -> Result<Response, AppError> {
    let org = require_org(&authed);
    let nest = pdm_db::get_laser_nest(&state.pool, id, org)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound("laser nest".into())))?;
    if nest.status != "completed" {
        return Err(AppError(PdmError::Conflict(format!(
            "nest is {}/; only completed nests export",
            nest.status
        ))));
    }
    let sheets = pdm_db::list_laser_nest_sheets(&state.pool, id, org).await?;
    let safe: String = nest
        .name
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | ' ') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let mut manifest_lines = vec![format!("{safe} laser nest — {} sheets", sheets.len())];
    for sheet in &sheets {
        if let Some(sha) = &sheet.dxf_sha {
            let blob = pdm_db::get_blob_by_sha(&state.pool, org, sha)
                .await?
                .ok_or_else(|| AppError(PdmError::NotFound("sheet DXF blob".into())))?;
            let data = state
                .store
                .get_by_sha(&blob.sha256)
                .await
                .map_err(|e| AppError(PdmError::Storage(e.to_string())))?;
            let name = format!("{safe}-sheet{}.dxf", sheet.sheet_index);
            zip.start_file(&name, zip::write::FileOptions::<()>::default())
                .map_err(|e| AppError(PdmError::Internal(e.to_string())))?;
            std::io::Write::write_all(&mut zip, &data)
                .map_err(|e| AppError(PdmError::Internal(e.to_string())))?;
            manifest_lines.push(format!(
                "{} ({} bytes) — {} placements",
                name,
                data.len(),
                sheet.placed_count
            ));
        }
        if let Some(sha) = &sheet.preview_sha {
            let blob = pdm_db::get_blob_by_sha(&state.pool, org, sha)
                .await?
                .ok_or_else(|| AppError(PdmError::NotFound("preview blob".into())))?;
            let data = state
                .store
                .get_by_sha(&blob.sha256)
                .await
                .map_err(|e| AppError(PdmError::Storage(e.to_string())))?;
            let name = format!("{safe}-sheet{}.svg", sheet.sheet_index);
            zip.start_file(&name, zip::write::FileOptions::<()>::default())
                .map_err(|e| AppError(PdmError::Internal(e.to_string())))?;
            std::io::Write::write_all(&mut zip, &data)
                .map_err(|e| AppError(PdmError::Internal(e.to_string())))?;
        }
    }
    // The run's full manifest (settings, parts with their item and version, every placement),
    // when the run recorded one; nests from before it was kept have none.
    if let Some(sha) = &nest.manifest_sha {
        let blob = pdm_db::get_blob_by_sha(&state.pool, org, sha)
            .await?
            .ok_or_else(|| AppError(PdmError::NotFound("nest manifest blob".into())))?;
        let data = state
            .store
            .get_by_sha(&blob.sha256)
            .await
            .map_err(|e| AppError(PdmError::Storage(e.to_string())))?;
        zip.start_file("manifest.json", zip::write::FileOptions::<()>::default())
            .map_err(|e| AppError(PdmError::Internal(e.to_string())))?;
        std::io::Write::write_all(&mut zip, &data)
            .map_err(|e| AppError(PdmError::Internal(e.to_string())))?;
        manifest_lines.push("manifest.json — settings, parts and placements".to_string());
    }
    let manifest = manifest_lines.join("\n");
    zip.start_file("MANIFEST.txt", zip::write::FileOptions::<()>::default())
        .map_err(|e| AppError(PdmError::Internal(e.to_string())))?;
    std::io::Write::write_all(&mut zip, manifest.as_bytes())
        .map_err(|e| AppError(PdmError::Internal(e.to_string())))?;
    let buf = zip
        .finish()
        .map_err(|e| AppError(PdmError::Internal(e.to_string())))?
        .into_inner();
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S");
    axum::http::Response::builder()
        .status(200)
        .header("content-type", "application/zip")
        .header("content-length", buf.len().to_string())
        .header(
            "content-disposition",
            format!("attachment; filename=\"{safe}-nest-{stamp}.zip\""),
        )
        .body(axum::body::Body::from(buf))
        .map_err(|e| AppError(PdmError::Internal(e.to_string())))
}

// ── Router ──────────────────────────────────────────────────────────────

pub fn api_router() -> Router<AppState> {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/version", get(version))
        .route("/capabilities", get(capabilities))
        .route("/system-info", get(system_info))
        .route(
            "/public/design/{version_id}/{filename}",
            get(public_design_download),
        )
        .route("/me", get(me))
        .route(
            "/me/settings",
            get(client_settings_get).put(client_settings_put),
        )
        .route("/me/password", post(change_own_password))
        .route("/me/menu", crate::menu::method_router())
        .route(
            "/settings/gpu-policy",
            get(get_gpu_policy).put(put_gpu_policy),
        )
        .route(
            "/settings/worker-limits",
            get(get_worker_limits).put(put_worker_limits),
        )
        .route(
            "/settings/reading-font",
            crate::reading_font::method_router(),
        )
        .route("/settings/units", crate::units::method_router())
        .route("/me/units", crate::units::me_router())
        .route(
            "/settings/preview-style",
            get(get_preview_style).put(put_preview_style),
        )
        .route(
            "/settings/retention",
            get(get_retention_settings).put(put_retention_settings),
        )
        .route("/settings/retention/prune", post(run_retention_prune))
        .route(
            "/settings/release-approval",
            get(crate::release_approval::get_release_approval)
                .put(crate::release_approval::put_release_approval),
        )
        .route(
            "/settings/release-bom",
            get(crate::release_bom_check::get_release_bom_check)
                .put(crate::release_bom_check::put_release_bom_check),
        )
        .route(
            "/settings/release-drawing-pdf",
            get(crate::release_drawing_pdf::get_release_drawing_pdf)
                .put(crate::release_drawing_pdf::put_release_drawing_pdf),
        )
        .route(
            "/settings/release-properties",
            get(crate::release_properties::get_release_properties)
                .put(crate::release_properties::put_release_properties),
        )
        .route(
            "/settings/revision-scheme",
            get(crate::revision_scheme::get_revision_scheme)
                .put(crate::revision_scheme::put_revision_scheme),
        )
        .route("/settings/cad-cli", get(get_cad_cli))
        .route("/settings/cad-cli/update", post(update_cad_cli))
        .route("/settings/dutchman", get(get_dutchman).put(save_dutchman))
        .route("/settings/dutchman/update", post(update_dutchman))
        .route(
            "/settings/nest-defaults",
            get(get_nest_defaults).put(save_nest_defaults),
        )
        .route("/settings/solidcraft-web", get(get_solidcraft_web))
        .route(
            "/settings/solidcraft-web/update",
            post(update_solidcraft_web),
        )
        .route("/settings/artcraft", get(get_artcraft))
        .route("/settings/artcraft/update", post(update_artcraft))
        // Per-tool install settings (Settings › System): the version menu, the
        // Install switch + repo + version, an install now, and removing the
        // installed files. Host admins only; the handlers check it too.
        .route("/settings/tools/{tool}/versions", get(tool_versions_menu))
        .route("/settings/tools/{tool}/install", post(install_tool_now))
        .route("/settings/tools/{tool}/files", delete(remove_tool_files))
        .route("/settings/tools/{tool}", put(save_tool_setting))
        .route("/settings/auto-update", put(save_auto_update))
        .route("/settings/pdm-release-repo", put(save_pdm_release_repo))
        .route(
            "/settings/mail",
            get(get_mail_settings).put(put_mail_settings),
        )
        .route("/settings/mail/test", post(test_mail_settings))
        .route("/settings/mail/oauth", delete(crate::mail_oauth_routes::disconnect))
        .route("/settings/mail/oauth/start", post(crate::mail_oauth_routes::start))
        .route("/settings/mail/oauth/collect", post(crate::mail_oauth_routes::collect))
        .route(
            "/settings/onshape",
            get(get_onshape_settings).put(put_onshape_settings),
        )
        .route(
            "/projects/{project_id}/onshape-import",
            post(onshape_import_request),
        )
        .route("/integrations/onshape/send", post(onshape_send))
        .route("/integrations/onshape/config", get(onshape_config))
        .route("/integrations/onshape/picker", get(onshape_picker))
        .route("/integrations/onshape/preview", get(onshape_preview))
        .route("/integrations/onshape/lookup", get(onshape_lookup))
        .route(
            "/settings/part-number-prefixes",
            get(list_part_number_prefixes).post(upsert_part_number_prefix),
        )
        .route(
            "/settings/part-number-prefixes/{category}",
            delete(delete_part_number_prefix),
        )
        .route("/projects", get(list_projects).post(create_project))
        .route("/projects/item-counts", get(list_project_item_counts))
        .route("/projects/lookup", get(lookup_project))
        .route("/paths/problems", get(list_name_problems))
        .route(
            "/projects/{project_id}/onshape-folder",
            get(get_folder_sync).put(put_folder_sync),
        )
        .route(
            "/projects/{project_id}/onshape-folder/sync",
            post(start_folder_sync),
        )
        .route("/projects/{project_id}/cover", get(download_project_cover))
        .route(
            "/projects/{project_id}/onshape-folder/sync/end",
            post(end_folder_sync),
        )
        .route(
            "/projects/{project_id}",
            get(get_project_handler)
                .patch(update_project)
                .delete(delete_project),
        )
        .route(
            "/projects/{project_id}/external-ids/{system}",
            put(set_external_id).delete(remove_external_id),
        )
        .route(
            "/projects/{project_id}/releases",
            get(list_project_releases_handler),
        )
        // The ERP feed (issue #156): the organization's releases, oldest first, and one entry.
        .route("/releases", get(releases::list_releases))
        .route("/releases/{revision_id}", get(releases::get_release))
        .route("/releases/{revision_id}/bom", get(releases::get_release_bom))
        .route(
            "/releases/{revision_id}/drawings",
            get(releases::list_release_drawings).post(releases::make_release_drawings),
        )
        .route(
            "/releases/{revision_id}/drawings/{output_id}",
            get(releases::download_release_drawing),
        )
        // The ERP write-back (issue #156 part 3): the item's external IDs and the sync status
        // of each release. An editor user or an integration token with `erp.write` writes them.
        .route(
            "/items/{item_id}/external-ids",
            get(erp_writeback::list_item_external_ids),
        )
        .route(
            "/items/{item_id}/external-ids/{system}",
            put(erp_writeback::set_item_external_id).delete(erp_writeback::remove_item_external_id),
        )
        .route(
            "/releases/{revision_id}/sync",
            get(erp_writeback::list_release_sync),
        )
        .route(
            "/releases/{revision_id}/sync/{system}",
            put(erp_writeback::set_release_sync),
        )
        .route(
            "/projects/{project_id}/jobs",
            get(list_project_jobs_handler),
        )
        .route("/projects/{project_id}/archive", patch(archive_project))
        .route("/projects/{project_id}/unarchive", patch(unarchive_project))
        .route(
            "/projects/{project_id}/restore-as-of",
            post(restore_as_of),
        )
        .route("/projects/{project_id}/members", get(list_project_members_handler))
        .route(
            "/projects/{project_id}/members/{user_id}",
            put(add_project_member_handler).delete(remove_project_member_handler),
        )
        .route(
            "/projects/{project_id}/main-assembly",
            put(set_main_assembly),
        )
        .route(
            "/projects/{project_id}/items",
            get(list_items).post(create_item),
        )
        .route(
            "/projects/{project_id}/folders",
            get(list_folders).post(create_folder),
        )
        .route("/items", get(list_items_org))
        .route("/items/lookup", get(lookup_items))
        .route("/items/by-path", get(find_item_by_path).post(add_item_by_path))
        .route("/items/paths", get(list_item_paths))
        .route(
            "/items/{item_id}",
            get(get_item).put(update_item).delete(delete_item),
        )
        .route(
            "/items/{item_id}/lifecycle",
            patch(transition_lifecycle_handler),
        )
        .route("/items/{item_id}/archive", patch(archive_item))
        .route("/items/{item_id}/unarchive", patch(unarchive_item))
        .route(
            "/items/{item_id}/checkout",
            post(checkout).delete(undo_checkout),
        )
        .route("/items/{item_id}/checkin", post(checkin))
        // Handoff requests (issue #189): ask the holder to hand a checked-out item over.
        .route("/items/{item_id}/handoff", post(handoff::request_handoff))
        .route("/items/{item_id}/handoffs", get(handoff::list_handoffs))
        .route(
            "/items/{item_id}/handoffs/{request_id}/reply",
            post(handoff::reply_handoff),
        )
        .route(
            "/items/{item_id}/handoffs/{request_id}",
            delete(handoff::cancel_handoff),
        )
        .route("/items/{item_id}/versions", get(list_item_versions))
        .route(
            "/items/{item_id}/versions/compare",
            get(compare_versions),
        )
        .route("/items/{item_id}/properties", get(get_properties))
        .route(
            "/items/{item_id}/properties/{key}",
            put(set_property).delete(delete_property),
        )
        .route("/items/{item_id}/release", post(release))
        .route("/items/{item_id}/revisions", get(list_revisions))
        .route("/items/{item_id}/revisions/next", get(next_revision))
        .route("/items/{item_id}/revisions/compare", get(compare_revisions))
        .route(
            "/items/{item_id}/revisions/{label}/blob",
            get(download_revision_blob),
        )
        .route("/items/{item_id}/where-used", get(item_where_used))
        .route("/items/{item_id}/impact", get(item_impact))
        .route("/items/{item_id}/relink", post(relink_item))
        .route(
            "/items/{item_id}/documents",
            get(list_item_documents).post(create_item_document),
        )
        .route(
            "/items/{item_id}/documents/{document_id}",
            delete(delete_item_document),
        )
        .route("/items/{item_id}/document-links", post(link_item_document))
        .route(
            "/items/{item_id}/document-links/{document_id}",
            delete(unlink_item_document),
        )
        .route(
            "/items/{item_id}/comments",
            get(list_comments).post(add_comment),
        )
        .route("/blobs", put(upload_blob))
        .route("/versions/{version_id}", get(get_version))
        .route("/versions/{version_id}/bom", get(get_version_bom))
        .route("/versions/{version_id}/references", get(get_version_references))
        .route(
            "/versions/{version_id}/release-properties",
            get(crate::release_properties::get_version_release_properties),
        )
        .route("/versions/{version_id}/used-by", get(get_version_used_by))
        .route("/versions/{version_id}/unresolved-references", get(get_version_unresolved_references))
        .route("/versions/{version_id}/blob", get(download_version_blob))
        .route(
            "/versions/{version_id}/model",
            get(download_version_model).post(request_version_model),
        )
        .route(
            "/versions/{version_id}/derived-step",
            get(download_version_derived_step),
        )
        .route(
            "/versions/{version_id}/thumbnail",
            get(download_version_thumbnail).put(upload_version_thumbnail),
        )
        .route("/items/{item_id}/thumbnail", get(download_item_thumbnail))
        .route(
            "/versions/{version_id}/solidcraft",
            get(solidcraft_conversion_status).post(request_solidcraft_conversion),
        )
        .route(
            "/versions/{version_id}/solidcraft/blob",
            get(download_solidcraft_artifact),
        )
        .route(
            "/versions/{version_id}/design-link",
            post(create_design_link),
        )
        .route("/versions/{version_id}/preview", post(regenerate_preview))
        .route("/jobs/{id}", get(get_job_handler))
        .route("/jobs/{id}/cancel", post(cancel_job_handler))
        .route("/jobs/claim", post(claim_agent_job_handler))
        .route("/runners/report", post(report_cam_runner))
        .route("/runners", get(list_cam_runners))
        .route("/jobs/{id}/progress", post(agent_job_progress_handler))
        .route("/jobs/{id}/finish", post(finish_agent_job_handler))
        .route("/search", get(search))
        .route("/audit", get(audit))
        .route("/events/stream", get(crate::events::stream))
        .route("/home", get(home))
        .route("/users", get(list_users_handler).post(create_user_handler))
        .route("/scim/status", get(scim_status_handler))
        .route("/users/invite", post(invite_user_handler))
        .route("/users/{user_id}", put(update_user_handler))
        .route("/users/{user_id}/password", post(set_user_password_handler))
        .route("/users/{user_id}/password-link", post(create_password_link_handler))
        .route("/users/{user_id}/sign-in-lock", delete(clear_sign_in_lock_handler))
        .route("/users/{user_id}/tokens", post(create_token_handler))
        // Service accounts: the accounts outside systems sign in with (issue #156 part 4).
        .route(
            "/service-accounts",
            get(releases::list_service_accounts).post(releases::create_service_account),
        )
        .route(
            "/service-accounts/{service_account_id}",
            delete(releases::delete_service_account),
        )
        .route(
            "/service-accounts/{service_account_id}/tokens",
            get(releases::list_service_tokens).post(releases::create_service_token),
        )
        .route(
            "/service-accounts/{service_account_id}/tokens/{token_id}",
            delete(releases::delete_service_token),
        )
        // Release messages (issue #156 part 2): the admin endpoints and deliveries.
        .route(
            "/release-messages/endpoints",
            get(release_messages::list_endpoints).post(release_messages::create_endpoint),
        )
        .route(
            "/release-messages/endpoints/{endpoint_id}",
            patch(release_messages::update_endpoint).delete(release_messages::delete_endpoint),
        )
        .route(
            "/release-messages/endpoints/{endpoint_id}/secret",
            post(release_messages::new_endpoint_secret),
        )
        .route(
            "/release-messages/endpoints/{endpoint_id}/test",
            post(release_messages::test_endpoint),
        )
        .route(
            "/release-messages/deliveries",
            get(release_messages::list_deliveries),
        )
        .route(
            "/release-messages/deliveries/{delivery_id}/retry",
            post(release_messages::retry_delivery),
        )
        .route("/users/{user_id}/kind", put(set_user_kind_handler))
        .route("/users/{user_id}/sign-in", put(set_sign_in_handler))
        .route("/users/{user_id}/sso-link", delete(remove_sso_link_handler))
        .route("/users/{user_id}/sso-link/confirm", post(confirm_sso_link_handler))
        .route("/users/{user_id}/host-admin", put(set_host_admin_handler))
        .route("/host-admins", get(list_host_admins_handler))
        .route("/host/vault-check", post(host_vault_check))
        .route("/jobs", get(list_jobs_handler).post(create_agent_job_handler))
        .route(
            "/approvals",
            get(list_approvals_handler).post(create_approval_request_handler),
        )
        .route(
            "/approvals/{request_id}/decide",
            post(decide_approval_handler),
        )
        .route("/machines", get(list_machines).post(create_machine))
        .route("/tools", get(list_tools).post(create_tool))
        .route(
            "/tools/{id}",
            get(get_tool).put(update_tool).delete(delete_tool),
        )
        .route(
            "/tools/{id}/cutting-data",
            get(list_tool_cutting_data).post(create_tool_cutting_data),
        )
        .route(
            "/tools/{id}/cutting-data/{cid}",
            put(update_tool_cutting_data).delete(delete_tool_cutting_data),
        )
        .route(
            "/tools/{id}/documents",
            get(list_tool_documents).post(add_tool_document),
        )
        .route(
            "/tools/{id}/documents/{doc_id}/download",
            get(download_tool_document),
        )
        .route(
            "/tools/{id}/documents/{doc_id}",
            delete(delete_tool_document),
        )
        .route(
            "/post-processors",
            get(list_post_processors).post(create_post_processor),
        )
        .route("/mfg-setups", get(list_mfg_setups).post(create_mfg_setup))
        .route(
            "/cam-projects",
            get(list_cam_projects).post(create_cam_project),
        )
        .route(
            "/cam-projects/{id}/events",
            get(list_cam_project_events).post(create_cam_project_event),
        )
        .route(
            "/nc-programs",
            get(list_nc_programs).post(create_nc_program),
        )
        .route("/nc-programs/{id}", get(get_nc_program))
        .route("/nc-programs/{id}/release", post(release_nc_program))
        .route("/nc-programs/{id}/withdraw", post(withdraw_nc_program))
        .route("/nc-programs/{id}/releases", get(list_nc_program_releases))
        .route("/nc-programs/{id}/inputs", get(list_nc_program_inputs))
        .route("/nc-programs/{id}/file", get(download_nc_program_file))
        .route("/nc-programs/{id}/pulls", get(list_nc_program_pulls))
        .route(
            "/nc-programs/{id}/floor-edits",
            get(list_nc_program_floor_edits).post(create_nc_program_floor_edit),
        )
        .route(
            "/production-jobs",
            get(list_production_jobs).post(create_production_job),
        )
        .route(
            "/production-jobs/{id}/status",
            post(set_production_job_status),
        )
        .route(
            "/inspections",
            get(list_inspections).post(create_inspection),
        )
        .route("/items/{item_id}/manufacturing", get(item_manufacturing))
        .route("/manufacturing/dashboard", get(manufacturing_dashboard))
        .route("/print-jobs", get(list_print_jobs).post(create_print_job))
        .route("/print-jobs/{id}/status", post(set_print_job_status))
        .route(
            "/sheet-metal",
            get(list_sheet_metal).post(create_sheet_metal),
        )
        .route("/sheet-metal/flat-patterns", get(export_flat_patterns))
        .route(
            "/items/{item_id}/sheet-metal",
            get(item_sheet_metal).post(save_item_sheet_metal),
        )
        .route(
            "/items/{item_id}/flat-pattern",
            get(download_item_flat_pattern).post(upload_item_flat_pattern),
        )
        .route(
            "/items/{item_id}/router-part",
            post(set_item_router_part),
        )
        .route(
            "/items/{item_id}/flat-pattern/generate",
            post(generate_item_flat_pattern),
        )
        .route(
            "/items/{item_id}/flat-pattern/preview",
            get(flat_pattern_preview),
        )
        .route(
            "/items/{item_id}/flat-pattern/layers",
            get(flat_pattern_layers),
        )
        .route("/items/{item_id}/outputs", get(list_item_outputs))
        .route(
            "/items/{item_id}/outputs/regenerate",
            post(regenerate_item_output),
        )
        .route(
            "/items/{item_id}/outputs/{output_id}",
            get(download_item_output),
        )
        .route("/packages", post(create_package))
        .route(
            "/sheet-materials",
            get(list_sheet_materials).post(create_sheet_material_standard),
        )
        .route("/gcode/parse", post(parse_gcode_endpoint))
        .route("/laser-nests/validate", post(validate_laser_nest))
        .route(
            "/laser-nests",
            get(list_laser_nests).post(create_laser_nest),
        )
        .route("/laser-nests/{id}", get(get_laser_nest))
        .route("/laser-nests/{id}/cancel", post(cancel_laser_nest))
        .route("/laser-nests/{id}/rerun", post(rerun_laser_nest))
        .route(
            "/laser-nests/{id}/sheets/{index}/dxf",
            get(download_laser_nest_sheet_dxf),
        )
        .route(
            "/laser-nests/{id}/sheets/{index}/preview",
            get(download_laser_nest_sheet_preview),
        )
        .route(
            "/laser-nests/{id}/package",
            get(download_laser_nest_package),
        )
        .route("/auth/login", post(login))
        // First-run setup: the browser makes the organization and the first admin (setup.rs).
        .route("/setup", post(crate::setup::complete))
        .route("/setup/status", get(crate::setup::status))
        .route("/auth/oidc/config", get(oidc_routes::config))
        .route("/auth/oidc/start", post(oidc_routes::start))
        .route("/auth/oidc/callback", get(oidc_routes::callback))
        .route("/auth/oauth/mail/callback", get(crate::mail_oauth_routes::callback))
        .route("/auth/oidc/collect", post(oidc_routes::collect))
        .route("/auth/logout", post(logout))
        .route("/auth/device/start", post(device_start))
        .route("/auth/device/token", post(device_token))
        .route("/auth/device/{user_code}", get(device_show))
        .route("/auth/device/{user_code}/approve", post(device_approve))
        .route("/auth/device/{user_code}/deny", post(device_deny))
        .route("/me/tokens", get(my_tokens))
        .route("/me/tokens/{token_id}", delete(revoke_my_token))
        .route("/auth/password-link/check", post(password_link_check))
        .route("/auth/password-link", post(password_link_use))
}

#[cfg(test)]
mod password_link_tests {
    use super::{link_hash, new_link_token, well_formed_link_token};

    #[test]
    fn a_link_token_is_64_hex_characters_and_only_its_hash_is_kept() {
        let token = new_link_token();
        assert!(well_formed_link_token(&token), "{token}");
        assert_ne!(new_link_token(), token, "each link is new");
        let hash = link_hash(&token);
        assert_eq!(hash.len(), 64);
        assert_ne!(hash, token, "the stored value is not the token");
        assert_eq!(link_hash(&token), hash, "the same token gives the same hash");
        assert_ne!(link_hash(&new_link_token()), hash);
    }

    #[test]
    fn a_token_that_is_not_64_hex_characters_is_refused_before_any_lookup() {
        assert!(!well_formed_link_token(""));
        assert!(!well_formed_link_token(&"a".repeat(63)));
        assert!(!well_formed_link_token(&"a".repeat(65)));
        assert!(!well_formed_link_token(&format!("{}g", "a".repeat(63))));
        assert!(well_formed_link_token(&"0f".repeat(32)));
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_onshape_part_studio_url, version_info};
    use serde::Deserialize;

    #[test]
    fn onshape_part_studio_url_parsing() {
        const DOC: &str = "0f3ca7ede7ca9aebc175ccaf";
        const ELEM: &str = "de5d16d475ff6db2d0a55436";
        let parsed = parse_onshape_part_studio_url(
            "https://cad.onshape.com/documents/0f3ca7ede7ca9aebc175ccaf/w/857a2d7bfb309c433ed57d15/e/de5d16d475ff6db2d0a55436",
        );
        assert!(
            matches!(&parsed, Ok((d, seg, _, e)) if d.as_str() == DOC && seg.as_str() == "w" && e.as_str() == ELEM),
            "workspace link: {parsed:?}"
        );
        // The immutable version-pinned variant is accepted too.
        let parsed = parse_onshape_part_studio_url(
            "https://cad.onshape.com/documents/0f3ca7ede7ca9aebc175ccaf/v/abc000000000000000000000/e/de5d16d475ff6db2d0a55436",
        );
        assert!(
            matches!(&parsed, Ok((d, seg, _, e)) if d.as_str() == DOC && seg.as_str() == "v" && e.as_str() == ELEM),
            "version link: {parsed:?}"
        );
        // Anything that is not a Part Studio link is refused.
        for url in [
            "https://cad.onshape.com/documents/0f3ca7ede7ca9aebc175ccaf",
            "http://cad.onshape.com/documents/0f3ca7ede7ca9aebc175ccaf/w/857a2d7bfb309c433ed57d15/e/de5d16d475ff6db2d0a55436",
            "https://cad.onshape.com/documents/0f3ca7ede7ca9aebc175ccaf/w/857a2d7bfb309c433ed57d15",
            "https://cad.onshape.com/documents/0f3ca7ede7ca9aebc175ccaf/w/857a2d7bfb309c433ed57d15/e/de5d16d475ff6db2d0a554",
            "https://other.example/documents/0f3ca7ede7ca9aebc175ccaf/w/857a2d7bfb309c433ed57d15/e/de5d16d475ff6db2d0a55436",
            "not a url",
        ] {
            assert!(parse_onshape_part_studio_url(url).is_err(), "{url}");
        }
    }

    #[test]
    fn agent_job_kinds_and_pools_are_checked() {
        for ok in ["cam.build", "design.analyze", "a1.b-2_c.d"] {
            assert!(super::check_agent_kind(ok).is_ok(), "{ok}");
        }
        for bad in ["", "CAM.build", "cam", ".cam", "-cam.build", "cam build.x", "cam.Build"] {
            assert!(super::check_agent_kind(bad).is_err(), "{bad}");
        }
        assert!(super::check_agent_kind(&format!("a.{}", "b".repeat(62))).is_ok());
        assert!(super::check_agent_kind(&format!("a.{}", "b".repeat(63))).is_err());
        assert!(super::check_agent_pool("cam-e2e-1.a").is_ok());
        assert!(super::check_agent_pool("").is_err());
        assert!(super::check_agent_pool("Cam").is_err());
        assert!(super::check_agent_pool("cam pool").is_err());
        assert!(super::check_agent_pool(&"p".repeat(65)).is_err());
        let err = super::check_agent_kind("CAM").err().map(|e| e.to_string()).unwrap_or_default();
        assert!(err.contains("kind"), "the message names the field: {err}");
    }

    #[test]
    fn agent_job_kind_lists_and_json_are_checked() {
        let one = vec!["cam.build".to_string()];
        assert!(super::check_agent_kinds(&one).is_ok());
        assert!(super::check_agent_kinds(&[]).is_err());
        assert!(super::check_agent_kinds(&vec!["cam.build".to_string(); 21]).is_err());
        assert!(super::check_agent_kinds(&["CAM".to_string()]).is_err());
        assert!(super::check_agent_json_object("payload", &serde_json::json!({"a": 1})).is_ok());
        assert!(super::check_agent_json_object("payload", &serde_json::json!([1])).is_err());
        assert!(super::check_agent_json_object("payload", &serde_json::json!("x")).is_err());
        let big = serde_json::json!({ "s": "x".repeat(super::AGENT_JOB_JSON_MAX_BYTES) });
        let err = super::check_agent_json_object("result", &big).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(err.contains("result"), "the message names the field: {err}");
    }

    #[test]
    fn agent_job_leases_and_progress_are_checked() {
        assert_eq!(super::check_agent_lease(None).ok(), Some(300));
        assert_eq!(super::check_agent_lease(Some(10)).ok(), Some(10));
        assert_eq!(super::check_agent_lease(Some(3600)).ok(), Some(3600));
        assert!(super::check_agent_lease(Some(9)).is_err());
        assert!(super::check_agent_lease(Some(3601)).is_err());
        assert_eq!(super::check_agent_progress(None).ok(), Some(None));
        assert_eq!(super::check_agent_progress(Some(100)).ok(), Some(Some(100)));
        assert!(super::check_agent_progress(Some(101)).is_err());
        assert!(super::check_agent_progress(Some(-1)).is_err());
    }

    /// Company sign-in is listed only when it is configured. Both lists are sorted, have no
    /// duplicates and always name `events_stream`.
    #[test]
    fn capability_features_lists_version_references() {
        for company in [false, true] {
            assert!(super::capability_features(company).contains(&"version_references"));
        }
    }

    #[test]
    fn capability_features_lists_release_bom() {
        for company in [false, true] {
            assert!(super::capability_features(company).contains(&"release_bom"));
        }
    }

    #[test]
    fn capability_features_lists_release_required_properties() {
        for company in [false, true] {
            assert!(super::capability_features(company).contains(&"release_required_properties"));
        }
    }

    #[test]
    fn capability_features_lists_release_bom_check() {
        for company in [false, true] {
            assert!(super::capability_features(company).contains(&"release_bom_check"));
        }
    }

    #[test]
    fn capability_features_lists_bom_types() {
        for company in [false, true] {
            assert!(super::capability_features(company).contains(&"bom_types"));
        }
    }

    #[test]
    fn capability_features_lists_release_bom_flat() {
        for company in [false, true] {
            assert!(super::capability_features(company).contains(&"release_bom_flat"));
        }
    }

    #[test]
    fn capability_features_lists_release_bom_compare() {
        for company in [false, true] {
            assert!(super::capability_features(company).contains(&"release_bom_compare"));
        }
    }

    #[test]
    fn capability_features_lists_references_reported() {
        for company in [false, true] {
            assert!(super::capability_features(company).contains(&"references_reported"));
        }
    }

    #[test]
    fn capability_features_lists_release_drawing_pdf() {
        for company in [false, true] {
            assert!(super::capability_features(company).contains(&"release_drawing_pdf"));
        }
    }

    #[test]
    fn capability_features_lists_release_messages() {
        for company in [false, true] {
            assert!(super::capability_features(company).contains(&"release_messages"));
        }
    }

    #[test]
    fn capability_features_lists_unresolved_references() {
        for company in [false, true] {
            assert!(super::capability_features(company).contains(&"unresolved_references"));
        }
    }

    #[test]
    fn capability_features_lists_item_impact_and_item_relink() {
        for company in [false, true] {
            let features = super::capability_features(company);
            assert!(features.contains(&"item_impact"), "{features:?}");
            assert!(features.contains(&"item_relink"), "{features:?}");
        }
    }

    #[test]
    fn capability_features_lists_agent_jobs() {
        for company in [false, true] {
            assert!(super::capability_features(company).contains(&"agent_jobs"));
        }
    }

    #[test]
    fn capability_features_lists_preliminary_release() {
        for company in [false, true] {
            assert!(super::capability_features(company).contains(&"preliminary_release"));
        }
    }

    #[test]
    fn release_kind_defaults_to_production_and_refuses_other_text() {
        use pdm_core::revision::ReleaseKind;
        for text in [None, Some(""), Some("  "), Some("production")] {
            assert_eq!(super::release_kind(text).ok(), Some(ReleaseKind::Production));
        }
        for text in [Some("preliminary"), Some(" preliminary ")] {
            assert_eq!(super::release_kind(text).ok(), Some(ReleaseKind::Preliminary));
        }
        for text in [Some("Preliminary"), Some("draft")] {
            let err = super::release_kind(text).err();
            assert_eq!(err.as_ref().map(|e| e.0.status_code()), Some(400));
        }
    }

    #[test]
    fn capability_features_lists_property_delete() {
        for company in [false, true] {
            assert!(super::capability_features(company).contains(&"property_delete"));
        }
    }

    #[test]
    fn capability_features_lists_where_used_releases() {
        for company in [false, true] {
            assert!(super::capability_features(company).contains(&"where_used_releases"));
        }
    }

    #[test]
    fn capability_features_lists_history_tools() {
        for company in [false, true] {
            let features = super::capability_features(company);
            assert!(features.contains(&"restore_as_of_date"));
            assert!(features.contains(&"version_compare"));
            assert!(features.contains(&"version_retention"));
        }
    }

    #[test]
    fn capability_features_lists_sign_in_only_when_configured() {
        let without = super::capability_features(false);
        let with = super::capability_features(true);
        assert!(!without.contains(&"company_sign_in"));
        assert!(with.contains(&"company_sign_in"));
        assert!(without.contains(&"lease_holders"));
        for list in [&without, &with] {
            assert!(list.contains(&"events_stream"));
            let mut sorted = list.clone();
            sorted.sort_unstable();
            sorted.dedup();
            assert_eq!(&sorted, list, "sorted and unique");
        }
    }

    /// A client written against the original /version schema still decodes a
    /// response with the additive `latest` / `update_available` fields, and a
    /// new client decoding an old response (fields absent) gets serde defaults.
    #[test]
    fn version_json_is_additive() -> serde_json::Result<()> {
        #[derive(Deserialize)]
        struct OldClient {
            name: String,
            version: String,
            build: Option<String>,
            commit: Option<String>,
            built_at: Option<String>,
        }
        #[derive(Deserialize)]
        struct NewClient {
            #[allow(dead_code)]
            name: String,
            #[serde(default)]
            latest: Option<String>,
            #[serde(default)]
            update_available: bool,
        }
        let mut body = version_info();
        body["latest"] = serde_json::json!("V.01-35");
        body["update_available"] = serde_json::json!(true);
        let old: OldClient = serde_json::from_value(body.clone())?;
        assert_eq!(old.name, "solidcraft-pdm");
        assert!(!old.version.is_empty());
        assert_eq!(old.build, body["build"].as_str().map(str::to_owned));
        assert_eq!(old.commit, body["commit"].as_str().map(str::to_owned));
        assert_eq!(old.built_at, body["built_at"].as_str().map(str::to_owned));
        let new: NewClient = serde_json::from_value(body)?;
        assert_eq!(new.latest.as_deref(), Some("V.01-35"));
        assert!(new.update_available);
        // Old wire shape: the new fields must have defaults.
        let legacy: NewClient = serde_json::from_value(version_info())?;
        assert_eq!(legacy.latest, None);
        assert!(!legacy.update_available);
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod sso_admin_tests {
    use super::{SignInRefusal, hide_sso_link_fields, sign_in_move, sso_link_state};

    #[test]
    fn non_admins_do_not_see_the_company_link() {
        let full = serde_json::json!({
            "id": "x", "sign_in": "sso", "sso_link": "linked", "sso_link_email": "a@b.c",
            "sso_link_subject": "s", "sso_link_created_at": "2026-11-30T00:00:00Z"
        });
        let mut admin = full.clone();
        hide_sso_link_fields(&mut admin, true);
        assert_eq!(admin, full, "an admin sees every field");
        let mut viewer = full;
        hide_sso_link_fields(&mut viewer, false);
        assert_eq!(viewer, serde_json::json!({ "id": "x", "sign_in": "sso" }));
    }

    #[test]
    fn sign_in_move_follows_the_rules() {
        // Moving a staff user to the company sign-in, with SSO on.
        assert_eq!(sign_in_move("staff", "password", "sso", true), Ok(true));
        // Already there: nothing changes.
        assert_eq!(sign_in_move("staff", "sso", "sso", true), Ok(false));
        // Back to a password is pdm-cli's job, whatever else holds.
        assert_eq!(sign_in_move("staff", "sso", "password", true), Err(SignInRefusal::Password));
        assert_eq!(sign_in_move("staff", "sso", "password", false), Err(SignInRefusal::Password));
        // SSO off refuses a move to sso.
        assert_eq!(sign_in_move("staff", "password", "sso", false), Err(SignInRefusal::SsoOff));
        // Outside accounts always use a password.
        assert_eq!(sign_in_move("outside", "password", "sso", true), Err(SignInRefusal::Outside));
        // Any other value is refused.
        assert_eq!(sign_in_move("staff", "password", "saml", true), Err(SignInRefusal::Value));
        assert_eq!(sign_in_move("staff", "password", "", true), Err(SignInRefusal::Value));
    }

    #[test]
    fn sso_link_state_from_identity_rows() {
        assert_eq!(sso_link_state(&[]), "none");
        assert_eq!(sso_link_state(&[true]), "linked");
        assert_eq!(sso_link_state(&[false]), "pending");
        // A pending row among confirmed ones still shows as pending.
        assert_eq!(sso_link_state(&[true, false]), "pending");
        assert_eq!(sso_link_state(&[true, true]), "linked");
    }

    #[test]
    fn package_formats_are_validated_and_deduplicated() {
        let s = |v: &[&str]| -> Vec<String> { v.iter().map(|x| x.to_string()).collect() };
        // An empty or missing list means the native files.
        assert_eq!(super::package_formats(&s(&[])).unwrap(), vec!["native"]);
        // Known formats pass, in the order asked, duplicates dropped.
        assert_eq!(
            super::package_formats(&s(&["dxf", "native", "dxf", "step", "pdf"])).unwrap(),
            vec!["dxf", "native", "step", "pdf"]
        );
        // Case and surrounding space do not matter.
        assert_eq!(super::package_formats(&s(&[" STEP "])).unwrap(), vec!["step"]);
        // An unknown format is refused, naming it.
        let err = match super::package_formats(&s(&["stp"])) {
            Ok(_) => panic!("an unknown format must be refused"),
            Err(e) => e.0.to_string(),
        };
        assert!(err.contains("stp"), "the message names the format: {err}");
        assert!(super::package_formats(&s(&[""])).is_err());
    }

    #[test]
    fn package_rebuilt_texts_only_for_a_generated_flat_pattern_with_a_changed_body() {
        let both = serde_json::json!({
            "rebuilt_differently": ["Panel moved", "Sketch1 moved"],
            "rebuilt_bodies": ["Panel moved"]
        });
        assert_eq!(
            super::package_rebuilt_texts("generated", &both),
            Some((
                vec!["Panel moved".to_string(), "Sketch1 moved".to_string()],
                vec!["Panel moved".to_string()]
            ))
        );
        // A hand-attached DXF never carries the texts.
        assert_eq!(super::package_rebuilt_texts("uploaded", &both), None);
        // Texts about sketches only: no changed body.
        let sketch_only = serde_json::json!({
            "rebuilt_differently": ["Sketch1 moved"],
            "rebuilt_bodies": []
        });
        assert_eq!(
            super::package_rebuilt_texts("generated", &sketch_only),
            None
        );
        // No texts at all.
        assert_eq!(
            super::package_rebuilt_texts("generated", &serde_json::json!({})),
            None
        );
    }

    #[test]
    fn package_version_policy_reads_latest_and_released() {
        assert_eq!(super::package_released_only(None).unwrap(), false);
        assert_eq!(super::package_released_only(Some("")).unwrap(), false);
        assert_eq!(super::package_released_only(Some("latest")).unwrap(), false);
        assert_eq!(super::package_released_only(Some(" Released ")).unwrap(), true);
        assert!(super::package_released_only(Some("head")).is_err());
    }

    #[test]
    fn cam_pools_list_the_tools_of_the_runners_that_are_online() {
        let now = chrono::Utc::now();
        let report = |pool: &str, minutes: i64, tools: serde_json::Value| pdm_db::CamRunnerReport {
            pool: pool.into(),
            runner_id: format!("{pool}-{minutes}"),
            tools: (!tools.is_null()).then_some(tools),
            last_seen: now - chrono::Duration::minutes(minutes),
        };
        // Newest first, as the database gives them. The template of "cam" changed since the
        // agent's earlier start, and nobody has run "old" for two hours.
        let pools = super::cam_pools(
            &[
                report("cam", 1, serde_json::json!([{"name": "A", "diameter": 10.0}])),
                report("cam", 5, serde_json::json!([{"name": "A", "diameter": 6.0}, {"name": "B", "diameter": 4.0}])),
                report("cam", 60, serde_json::json!([{"name": "Gone", "diameter": 3.0}])),
                report("old", 120, serde_json::Value::Null),
                report("old", 130, serde_json::json!([{"name": "C", "diameter": 8.0}])),
                report("old", 140, serde_json::json!([{"name": "Gone", "diameter": 3.0}])),
            ],
            now,
        );
        assert_eq!(pools[0]["pool"], "cam");
        assert_eq!(pools[0]["online"], true);
        assert_eq!(
            pools[0]["tools"],
            serde_json::json!([{"name": "A", "diameter": 10.0}, {"name": "B", "diameter": 4.0}])
        );
        assert_eq!(pools[1]["online"], false);
        assert_eq!(pools[1]["tools"], serde_json::json!([{"name": "C", "diameter": 8.0}]));
    }

    #[test]
    fn package_safe_names_hold_the_path_together() {
        assert_eq!(super::package_safe_name("BRK-001", "item"), "BRK-001");
        // The characters a path cannot hold become underscores.
        assert_eq!(super::package_safe_name("a/b\\c:d", "item"), "a_b_c_d");
        // An empty or traversal name falls back.
        assert_eq!(super::package_safe_name("", "item"), "item");
        assert_eq!(super::package_safe_name("..", "item"), "item");
        assert_eq!(super::package_safe_name("  ", "item"), "item");
    }
}
