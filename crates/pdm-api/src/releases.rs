//! The release feed and the service accounts (issue #156, parts 1 and 4).
//!
//! An ERP sees releases only: work in progress never leaves the PDM. The feed is the record —
//! `GET /releases` lists the organization's releases in release order, each entry carrying the
//! item, the part number, the label, the version and its SHA-256, the release time, who
//! released and who approved it, the note, the snapshot the release froze (#155), the state
//! (current, superseded by a newer release of the same kind, or obsolete) and the link to the
//! released file. A consumer that misses a message reads the feed again from its last cursor
//! (`?since=`), so it loses no release: the list holds back releases newer than a short safety
//! window (`PDM_FEED_HOLD_BACK_SECS`), because a release row is stamped when it is inserted but
//! only becomes visible when its transaction commits, and a release that commits late would
//! otherwise sort before a cursor the consumer already holds and be skipped for good.
//! `GET /releases/{id}` gives one entry, and is never held back.
//!
//! Service accounts are the accounts outside systems sign in with. An org admin creates one,
//! issues it a token, and the token carries only the integration scopes (see [`crate::scopes`]):
//! it reads the feed and the released files and writes nothing. It cannot check out, check in
//! or release. The token value is shown once, at creation; only its hash is stored.
use crate::auth::Authed;
use crate::error::AppError;
use crate::routes::{require_admin, require_org};
use crate::state::AppState;
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
<<<<<<< HEAD
use axum::response::{IntoResponse, Response};
=======
use axum::response::Response;
>>>>>>> refs/remotes/pr/249
use axum::Json;
use base64::Engine;
use chrono::{DateTime, Utc};
use pdm_core::PdmError;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

/// The feed page size: the default and the cap. A consumer pages with `next_cursor`.
const FEED_DEFAULT_LIMIT: i64 = 200;
const FEED_MAX_LIMIT: i64 = 500;

// ── The feed ───────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct ReleasesQuery {
    /// The cursor of the last entry the consumer saw, as `next_cursor` answered it.
    pub since: Option<String>,
    pub limit: Option<i64>,
}

/// The cursor of a feed entry: base64url of "<release time>|<revision id>", the keyset of the
/// row. Opaque to the consumer: it passes it back as `since` and loses no release.
fn encode_cursor(released_at: DateTime<Utc>, id: Uuid) -> String {
    let text = format!(
        "{}|{}",
        released_at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
        id
    );
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text)
}

/// The cursor back to its keyset. `None` when it is not one of ours.
fn decode_cursor(cursor: &str) -> Option<(DateTime<Utc>, Uuid)> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor.as_bytes())
        .ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let (time, id) = text.split_once('|')?;
    let released_at = DateTime::parse_from_rfc3339(time).ok()?.with_timezone(&Utc);
    let id = Uuid::parse_str(id).ok()?;
    Some((released_at, id))
}

/// GET /releases?since=<cursor>&limit=<n> — the organization's releases in release order,
/// oldest first. `next_cursor` is the cursor to store and pass as `since` next time: the
/// cursor of the page's last entry, or the `since` it was given when the page is empty (null
/// only when the feed has no entry at all yet). `has_more` says whether another page follows
/// at once. Releases newer than the safety window are held
/// back (see the module docs). Reachable with the `releases.read` scope.
pub async fn list_releases(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Query(q): Query<ReleasesQuery>,
) -> Result<Json<Value>, AppError> {
    let org = require_org(&authed);
    let since = match q.since.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(cursor) => Some(
            decode_cursor(cursor.trim())
                .ok_or_else(|| AppError(PdmError::BadRequest("since is not a valid cursor".into())))?,
        ),
        None => None,
    };
    let limit = q.limit.unwrap_or(FEED_DEFAULT_LIMIT).clamp(1, FEED_MAX_LIMIT);
    let mut rows =
        pdm_db::list_release_feed(&state.pool, org, since, limit, state.feed_hold_back_secs)
            .await?;
    // One row more than the page was read: it tells whether another page follows.
    let has_more = (rows.len() as i64) > limit;
    rows.truncate(limit as usize);
    // A polling consumer always gets a cursor to resume from, the last page included: a null
    // there would make it read the whole feed again at every poll.
    let next_cursor = match rows.last() {
        Some(last) => Some(encode_cursor(last.released_at, last.revision_id)),
        None => since.map(|(at, id)| encode_cursor(at, id)),
    };
    let releases: Vec<Value> = rows.iter().map(pdm_db::feed_entry_json).collect();
    Ok(Json(json!({ "releases": releases, "next_cursor": next_cursor, "has_more": has_more })))
}

/// GET /releases/{revision_id} — one feed entry. 404 for another organization's release.
pub async fn get_release(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(revision_id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    let org = require_org(&authed);
    let row = pdm_db::get_release_feed(&state.pool, org, revision_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("release {revision_id}"))))?;
    Ok(Json(pdm_db::feed_entry_json(&row)))
}

// ── The BOM of a release (issue #220) ──────────────────────────────────────

/// The default and the cap of a BOM page.
const BOM_DEFAULT_LIMIT: i64 = 200;
const BOM_MAX_LIMIT: i64 = 500;

/// The `offset` and `limit` of a BOM read.
#[derive(Deserialize)]
pub struct BomPageQuery {
    pub offset: Option<i64>,
    pub limit: Option<i64>,
}

/// The `offset` and `limit` of a BOM page, checked. `limit` defaults to 200 and is at most 500.
pub fn bom_paging(query: &BomPageQuery) -> Result<(i64, i64), AppError> {
    let offset = query.offset.unwrap_or(0);
    let limit = query.limit.unwrap_or(BOM_DEFAULT_LIMIT);
    if offset < 0 {
        return Err(AppError(PdmError::BadRequest("offset must be 0 or more".into())));
    }
    if !(1..=BOM_MAX_LIMIT).contains(&limit) {
        return Err(AppError(PdmError::BadRequest("limit must be from 1 to 500".into())));
    }
    Ok((offset, limit))
}

/// A BOM read cut to its page. The counts and warnings cover every line, not only the page.
pub struct BomPage {
    pub counts: pdm_core::BomCounts,
    pub warnings: Vec<pdm_core::BomWarning>,
    pub lines: Vec<pdm_core::BomLine>,
    pub total: usize,
}

/// Cuts the lines of a BOM to one page.
pub fn bom_page(lines: Vec<pdm_core::BomLine>, offset: i64, limit: i64) -> BomPage {
    let counts = pdm_core::bom_counts(&lines);
    let warnings = pdm_core::bom_warnings(&lines);
    let total = lines.len();
    let lines = lines
        .into_iter()
        .skip(offset as usize)
        .take(limit as usize)
        .collect();
    BomPage { counts, warnings, lines, total }
}

/// The query of a release BOM read. `view` is `level` (the default) or `flat`. `parent` is a
/// version id, for `view=level` only. `format` is `json` (the default) or `csv`.
#[derive(Deserialize)]
pub struct ReleaseBomQuery {
    pub offset: Option<i64>,
    pub limit: Option<i64>,
    pub view: Option<String>,
    pub parent: Option<Uuid>,
    pub format: Option<String>,
}

/// The header row of the CSV of a release BOM.
const BOM_CSV_HEADER: [&str; 12] = [
    "level",
    "parent_part_number",
    "part_number",
    "description",
    "release_label",
    "release_kind",
    "version",
    "kind",
    "quantity",
    "item_id",
    "version_id",
    "name",
];

/// The file name of the CSV of a release BOM, as `<part number>-<label>-bom.csv`. The flat view
/// puts `flat-` before `bom`. Each character that is not an ASCII letter, a digit, `.`, `_` or `-`
/// becomes `_`.
fn bom_csv_name(part_number: &str, label: &str, flat: bool) -> String {
    let kind = if flat { "flat-bom" } else { "bom" };
    format!("{part_number}-{label}-{kind}.csv")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The CSV of the lines of a release BOM: the header row, then one row for each line. In the level
/// view, `level` and `parent_part_number` are the same on every row, and the quantity is the
/// occurrences. In the flat view each row has its own level and the quantity of the flat list, and
/// the parent column is empty. Every cell goes through `csv_cell`.
fn bom_csv(
    lines: &[pdm_core::BomLine],
    parent_part_number: &str,
    level: &str,
    flat: bool,
) -> String {
    let header: Vec<String> = BOM_CSV_HEADER.iter().map(|h| h.to_string()).collect();
    let mut out = pdm_core::csv_row(&header);
    for line in lines {
        let (level_cell, parent_cell, quantity) = if flat {
            (
                line.level.map(|l| l.to_string()).unwrap_or_default(),
                String::new(),
                line.quantity.map(|q| q.to_string()).unwrap_or_default(),
            )
        } else {
            (
                level.to_string(),
                parent_part_number.to_string(),
                line.occurrences.to_string(),
            )
        };
        let cells = [
            level_cell,
            parent_cell,
            line.part_number.clone(),
            line.description.clone(),
            line.release_label.clone().unwrap_or_default(),
            line.release_kind.clone().unwrap_or_default(),
            line.version.map(|v| v.to_string()).unwrap_or_default(),
            line.kind.clone(),
            quantity,
            line.child_item_id.map(|id| id.to_string()).unwrap_or_default(),
            line.child_version_id.map(|id| id.to_string()).unwrap_or_default(),
            line.name.clone().unwrap_or_default(),
        ];
        let escaped: Vec<String> = cells.iter().map(|c| pdm_core::csv_cell(c)).collect();
        out.push_str(&pdm_core::csv_row(&escaped));
    }
    out
}

/// GET /releases/{revision_id}/bom: the BOM that the release wrote, with one line for each
/// reference of its version, and each name that the PDM does not hold. `view=level` (the default)
/// gives those lines, and `parent=<version id>` gives the lines under that version, with the child
/// releases as they stood at the release. `view=flat` gives the flat list with a quantity and a
/// level for each line. `format=csv` gives all lines of the view as CSV, without paging. `bom` is
/// null for a release with no BOM recorded. 400 for a bad query or a flat list that is refused, and
/// 404 for an unknown release, an unknown parent and those of another organization.
pub async fn get_release_bom(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(revision_id): Path<Uuid>,
    Query(query): Query<ReleaseBomQuery>,
) -> Result<Response, AppError> {
    let org = require_org(&authed);
    let (offset, limit) = bom_paging(&BomPageQuery {
        offset: query.offset,
        limit: query.limit,
    })?;
    let flat = match query.view.as_deref() {
        None | Some("level") => false,
        Some("flat") => true,
        Some(_) => {
            return Err(AppError(PdmError::BadRequest(
                "view must be level or flat".into(),
            )));
        }
    };
    let csv = match query.format.as_deref() {
        None | Some("json") => false,
        Some("csv") => true,
        Some(_) => {
            return Err(AppError(PdmError::BadRequest(
                "format must be json or csv".into(),
            )));
        }
    };
    if flat && query.parent.is_some() {
        return Err(AppError(PdmError::BadRequest(
            "parent works with view=level only".into(),
        )));
    }
    let (header, lines) = if flat {
        let (header, result) = pdm_db::release_bom_flat(&state.pool, org, revision_id)
            .await?
            .ok_or_else(|| AppError(PdmError::NotFound(format!("release {revision_id}"))))?;
        match result {
            Ok(lines) => (header, lines),
            Err(error) => {
                return Err(AppError(PdmError::BadRequestBecause {
                    reason: error.reason(),
                    message: error.message(),
                }));
            }
        }
    } else if let Some(parent) = query.parent {
        pdm_db::release_bom_below(&state.pool, org, revision_id, parent)
            .await?
            .ok_or_else(|| {
                AppError(PdmError::NotFound(format!(
                    "release {revision_id} or version {parent}"
                )))
            })?
    } else {
        pdm_db::release_bom(&state.pool, org, revision_id)
            .await?
            .ok_or_else(|| AppError(PdmError::NotFound(format!("release {revision_id}"))))?
    };
    if csv {
        let parent_part_number = match query.parent {
            Some(parent) if !flat => pdm_db::version_part_number(&state.pool, org, parent)
                .await?
                .unwrap_or_default(),
            _ => header.part_number.clone(),
        };
        let level = if query.parent.is_some() && !flat { "2" } else { "1" };
        let body = bom_csv(&lines, &parent_part_number, level, flat);
        let label = header.label.clone().unwrap_or_default();
        let name = bom_csv_name(&header.part_number, &label, flat);
        let response = axum::http::Response::builder()
            .status(200)
            .header("content-type", "text/csv; charset=utf-8")
            .header("content-disposition", format!("attachment; filename=\"{name}\""))
            .body(axum::body::Body::from(body))
            .map_err(|e| AppError(PdmError::Internal(e.to_string())))?;
        return Ok(response);
    }
    let bom = header
        .bom_recorded_at
        .map(|at| json!({ "recorded_at": at, "source": header.bom_source }));
    let page = bom_page(lines, offset, limit);
    let mut answer = json!({
        "release": header,
        "bom": bom,
        "counts": page.counts,
        "warnings": page.warnings,
        "lines": page.lines,
        "total": page.total,
        "offset": offset,
        "limit": limit,
    });
    if let (Some(parent), false) = (query.parent, flat) {
        answer["parent"] = json!(parent);
    }
    Ok(Json(answer).into_response())
}

/// POST /releases/{revision_id}/drawings — an admin makes the missing drawing PDFs of one
/// release (issue #86, release PDFs). Releases made before the PDFs existed get them this way,
/// and a failed job is retried this way. It never replaces a PDF that exists. 404 for another
/// organization's release, 409 while a drawing PDF job of this release is queued or running.
pub async fn make_release_drawings(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(revision_id): Path<Uuid>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    let admin = require_admin(&authed)?;
    let org = require_org(&authed);
    if pdm_db::get_release_feed(&state.pool, org, revision_id)
        .await?
        .is_none()
    {
        return Err(AppError(PdmError::NotFound(format!("release {revision_id}"))));
    }
    if let Some(job_id) = pdm_db::active_release_drawings_job(&state.pool, org, revision_id).await? {
        return Err(AppError(PdmError::Conflict(format!(
            "a drawing PDF job of this release is already queued or running (job {job_id})"
        ))));
    }
    let job_id = {
        let mut conn = state.pool.acquire().await.map_err(PdmError::Db)?;
        pdm_db::enqueue_release_drawings(&mut conn, org, revision_id, true).await?
    };
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(admin.id),
        "",
        "release.drawings_requested",
        "revision",
        Some(revision_id),
        None,
    )
    .await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "job_id": job_id }))))
}

/// The drawing name of a release PDF: the drawing's name in the file, as the job recorded it.
fn release_drawing_name(out: &pdm_core::ItemOutput) -> &str {
    out.inputs
        .get("drawing")
        .and_then(|d| d.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// GET /releases/{revision_id}/drawings — the state of a release's PDFs and the PDFs it has.
/// `state` is `pending` while the job runs, `failed` after a failed job (with its error),
/// `ready` when the release has PDFs and `none` when it has none. 404 for another
/// organization's release.
pub async fn list_release_drawings(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(revision_id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    let org = require_org(&authed);
    if pdm_db::get_release_feed(&state.pool, org, revision_id)
        .await?
        .is_none()
    {
        return Err(AppError(PdmError::NotFound(format!("release {revision_id}"))));
    }
    let rows = pdm_db::list_release_drawings(&state.pool, org, revision_id).await?;
    let job = pdm_db::latest_release_drawings_job(&state.pool, org, revision_id).await?;
    let job_status = job.as_ref().map(|(_, status, _)| status.as_str());
    let drawings_state = pdm_core::release_drawings_state(job_status, rows.len() as i64);
    let error = match (&job, drawings_state) {
        (Some((_, _, last_error)), "failed") if !last_error.is_empty() => Some(last_error.clone()),
        _ => None,
    };
    let drawings: Vec<Value> = rows
        .iter()
        .map(|o| {
            json!({
                "output_id": o.id,
                "drawing": o.drawing,
                "name": release_drawing_name(o),
                "source_version_id": o.source_version_id,
                "sha256": o.sha256,
                "size_bytes": o.size_bytes,
                "created_at": o.created_at,
                "made_later": o.inputs.get("made_later").and_then(Value::as_bool).unwrap_or(false),
                "url": format!("/releases/{revision_id}/drawings/{}", o.id),
            })
        })
        .collect();
    Ok(Json(json!({
        "release_id": revision_id,
        "state": drawings_state,
        "error": error,
        "job_id": job.as_ref().map(|(id, _, _)| *id),
        "drawings": drawings,
    })))
}

/// GET /releases/{revision_id}/drawings/{output_id} — one release PDF. The bytes are verified
/// against the recorded SHA-256 (409 when they changed, 404 when the file is gone). 404 for
/// another organization's release, and for an output that is not a PDF of this release.
pub async fn download_release_drawing(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path((revision_id, output_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, AppError> {
    let org = require_org(&authed);
    let release = pdm_db::get_release_feed(&state.pool, org, revision_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("release {revision_id}"))))?;
    let out = pdm_db::get_item_output(&state.pool, org, output_id)
        .await?
        .filter(|o| o.revision_id == Some(revision_id))
        .ok_or_else(|| AppError(PdmError::NotFound(format!("drawing {output_id}"))))?;
    let data = crate::routes::read_verified_output(&state, &out).await?;
    let file_name = pdm_core::ItemOutput::release_download_name(
        &release.part_number,
        &release.label,
        release_drawing_name(&out),
    );
    axum::http::Response::builder()
        .status(200)
        .header("content-type", "application/pdf")
        .header("content-length", data.len().to_string())
        .header("content-digest", format!("sha-256={}", out.sha256))
        .header(
            "content-disposition",
            format!("attachment; filename=\"{file_name}\""),
        )
        .body(axum::body::Body::from(data))
        .map_err(|e| AppError(PdmError::Internal(format!("response build: {e}"))))
}

// ── Service accounts ───────────────────────────────────────────────────────

/// POST /service-accounts — an org admin creates the account an outside system signs in with.
#[derive(Deserialize)]
pub struct CreateServiceAccountReq {
    pub name: String,
}

fn service_account_json(a: &pdm_db::ServiceAccount) -> Value {
    json!({
        "id": a.id,
        "name": a.name,
        "created_at": a.created_at,
        "token_count": a.token_count,
    })
}

/// The longest name an account or a token may carry.
const MAX_NAME_LEN: usize = 100;

fn clean_name(name: &str, what: &str) -> Result<String, AppError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(AppError(PdmError::BadRequest(format!(
            "a {what} name is required"
        ))));
    }
    if name.chars().count() > MAX_NAME_LEN {
        return Err(AppError(PdmError::BadRequest(format!(
            "the {what} name is longer than {MAX_NAME_LEN} characters"
        ))));
    }
    Ok(name.to_string())
}

/// GET /service-accounts — the organization's service accounts. Org admin.
pub async fn list_service_accounts(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
) -> Result<Json<Value>, AppError> {
    let _admin = require_admin(&authed)?;
    let org = require_org(&authed);
    let accounts = pdm_db::list_service_accounts(&state.pool, org).await?;
    Ok(Json(json!({
        "service_accounts": accounts.iter().map(service_account_json).collect::<Vec<_>>(),
    })))
}

/// POST /service-accounts — create one. Org admin. Audited as `service_account.created`.
pub async fn create_service_account(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Json(body): Json<CreateServiceAccountReq>,
) -> Result<Json<Value>, AppError> {
    let admin = require_admin(&authed)?;
    let org = require_org(&authed);
    let name = clean_name(&body.name, "service account")?;
    let account = pdm_db::create_service_account(&state.pool, org, &name).await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(admin.id),
        "",
        "service_account.created",
        "service_account",
        Some(account.id),
        Some(json!({ "name": name })),
    )
    .await?;
    Ok(Json(json!({ "service_account": service_account_json(&account) })))
}

/// DELETE /service-accounts/{service_account_id} — delete one, and with it its tokens.
/// Org admin. Audited as `service_account.deleted`.
pub async fn delete_service_account(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(service_account_id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    let admin = require_admin(&authed)?;
    let org = require_org(&authed);
    let account = pdm_db::get_service_account(&state.pool, org, service_account_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("service account {service_account_id}"))))?;
    pdm_db::delete_service_account(&state.pool, org, service_account_id).await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(admin.id),
        "",
        "service_account.deleted",
        "service_account",
        Some(service_account_id),
        Some(json!({ "name": account.name })),
    )
    .await?;
    Ok(Json(json!({ "ok": true })))
}

// ── Service-account tokens ─────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct CreateServiceTokenReq {
    pub name: Option<String>,
    /// How many days from now the token expires. Absent: it does not expire on its own.
    pub expires_in_days: Option<i64>,
}

fn service_token_json(t: &pdm_db::ServiceToken) -> Value {
    json!({
        "id": t.id,
        "name": t.name,
        "scopes": t.scopes,
        "created_at": t.created_at,
        "last_used_at": t.last_used_at,
        "expires_at": t.expires_at,
    })
}

/// POST /service-accounts/{service_account_id}/tokens — issue a token. Org admin. The token
/// value is shown once, here; only its hash is stored. The token carries the integration
/// scopes (see [`crate::scopes::SERVICE_SCOPES`]) and no user. Audited as
/// `service_account.token_created`.
pub async fn create_service_token(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(service_account_id): Path<Uuid>,
    Json(body): Json<CreateServiceTokenReq>,
) -> Result<Json<Value>, AppError> {
    let admin = require_admin(&authed)?;
    let org = require_org(&authed);
    let account = pdm_db::get_service_account(&state.pool, org, service_account_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("service account {service_account_id}"))))?;
    let name = clean_name(
        body.name.as_deref().unwrap_or("integration-token"),
        "token",
    )?;
    let expires_at = match body.expires_in_days {
        Some(days) if (1..=3650).contains(&days) => Some(Utc::now() + chrono::Duration::days(days)),
        Some(_) => {
            return Err(AppError(PdmError::BadRequest(
                "expires_in_days must be between 1 and 3650".into(),
            )))
        }
        None => None,
    };
    let token_value = format!("pdm_{}", Uuid::new_v4());
    let hash = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(token_value.as_bytes());
        hex::encode(h.finalize())
    };
    let token = pdm_db::create_service_token(
        &state.pool,
        org,
        service_account_id,
        &name,
        &hash,
        crate::scopes::SERVICE_SCOPES,
        expires_at,
    )
    .await?;
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(admin.id),
        "",
        "service_account.token_created",
        "service_account",
        Some(service_account_id),
        Some(json!({ "name": account.name, "token_name": name, "token_id": token.id })),
    )
    .await?;
    Ok(Json(json!({
        "token": token_value,
        "account_token": service_token_json(&token),
    })))
}

/// GET /service-accounts/{service_account_id}/tokens — the account's tokens, without their
/// values. Org admin.
pub async fn list_service_tokens(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path(service_account_id): Path<Uuid>,
) -> Result<Json<Value>, AppError> {
    let _admin = require_admin(&authed)?;
    let org = require_org(&authed);
    pdm_db::get_service_account(&state.pool, org, service_account_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("service account {service_account_id}"))))?;
    let tokens = pdm_db::list_service_tokens(&state.pool, org, service_account_id).await?;
    Ok(Json(json!({
        "tokens": tokens.iter().map(service_token_json).collect::<Vec<_>>(),
    })))
}

/// DELETE /service-accounts/{service_account_id}/tokens/{token_id} — revoke one of the
/// account's tokens. Org admin. Audited as `service_account.token_deleted`.
pub async fn delete_service_token(
    State(state): State<AppState>,
    Extension(authed): Extension<Authed>,
    Path((service_account_id, token_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<Value>, AppError> {
    let admin = require_admin(&authed)?;
    let org = require_org(&authed);
    let account = pdm_db::get_service_account(&state.pool, org, service_account_id)
        .await?
        .ok_or_else(|| AppError(PdmError::NotFound(format!("service account {service_account_id}"))))?;
    let deleted =
        pdm_db::delete_service_token(&state.pool, org, service_account_id, token_id).await?;
    if !deleted {
        return Err(AppError(PdmError::NotFound(format!(
            "token {token_id} of service account {service_account_id}"
        ))));
    }
    pdm_db::record_audit(
        &state.pool,
        org,
        Some(admin.id),
        "",
        "service_account.token_deleted",
        "service_account",
        Some(service_account_id),
        Some(json!({ "name": account.name, "token_id": token_id })),
    )
    .await?;
    Ok(Json(json!({ "ok": true })))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn a_cursor_round_trips() {
        let id = Uuid::new_v4();
        let at = DateTime::from_timestamp(1_765_700_000, 123_456_000).expect("a time");
        let cursor = encode_cursor(at, id);
        assert_eq!(decode_cursor(&cursor), Some((at, id)));
        // The cursor is opaque base64url: no "+", "/" or "=" from the URL-safe alphabet.
        assert!(cursor
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    #[test]
    fn a_millisecond_precision_time_survives_the_round_trip() {
        let id = Uuid::new_v4();
        let at = DateTime::from_timestamp(1_765_700_000, 999_000).expect("a time");
        assert_eq!(decode_cursor(&encode_cursor(at, id)), Some((at, id)));
    }

    #[test]
    fn anything_else_is_not_a_cursor() {
        let bad_uuid =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("2025-01-01T00:00:00Z|not-a-uuid");
        let bad_time =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("not-a-time|1b4e28ba-2fa1-11d2-883f-0016d3cca427");
        for bad in ["", "not a cursor", "AAAA", bad_uuid.as_str(), bad_time.as_str()] {
            assert_eq!(decode_cursor(bad), None, "{bad} should not decode");
        }
    }
}